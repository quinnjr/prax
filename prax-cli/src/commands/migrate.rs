//! `prax migrate` commands - Database migration management.

use std::path::{Path, PathBuf};

use prax_migrate::timescale::comment_safe;

use crate::cli::MigrateArgs;
use crate::commands::seed::{
    SeedRunner, configured_database_url, find_seed_file, get_database_url,
};
use crate::config::{CONFIG_FILE_NAME, Config};
use crate::error::{CliError, CliResult};
use crate::output::{self, success, warn};

use time::macros::format_description;

/// Timestamp format for migration IDs: `YYYYMMDDHHMMSS` (14 digits).
const MIGRATION_ID_FORMAT: &[time::format_description::FormatItem<'_>] =
    format_description!("[year][month][day][hour][minute][second]");

/// Run the migrate command
pub async fn run(args: MigrateArgs) -> CliResult<()> {
    match args.command {
        crate::cli::MigrateSubcommand::Dev(dev_args) => run_dev(dev_args).await,
        crate::cli::MigrateSubcommand::Deploy(deploy_args) => run_deploy(deploy_args).await,
        crate::cli::MigrateSubcommand::Reset(reset_args) => run_reset(reset_args).await,
        crate::cli::MigrateSubcommand::Status => run_status().await,
        crate::cli::MigrateSubcommand::Resolve(resolve_args) => run_resolve(resolve_args).await,
        crate::cli::MigrateSubcommand::Diff(diff_args) => run_diff(diff_args).await,
        crate::cli::MigrateSubcommand::Rollback(rollback_args) => run_rollback(rollback_args).await,
        crate::cli::MigrateSubcommand::History(history_args) => run_history(history_args).await,
        crate::cli::MigrateSubcommand::Snapshot => run_snapshot().await,
    }
}

/// Run `prax migrate dev` - development migration workflow
async fn run_dev(args: crate::cli::MigrateDevArgs) -> CliResult<()> {
    output::header("Migrate Dev");

    let cwd = std::env::current_dir()?;
    let config = load_config(&cwd)?;

    let migrations_dir = migrations_dir(&cwd, &config);

    let schema_path = crate::schema_loader::resolve_schema_path(args.schema.as_deref())?;
    output::kv("Schema", &schema_path.display().to_string());
    output::kv("Migrations", &migrations_dir.display().to_string());
    output::newline();

    // Determine total steps (5 or 6 depending on seed)
    let total_steps = if args.skip_seed { 5 } else { 6 };

    // 1. Parse and validate schema
    output::step(1, total_steps, "Parsing schema...");
    let loaded = crate::schema_loader::load_schema(Some(&schema_path))?;
    let schema = loaded.schema;
    for relation in unbacked_list_relations(&schema) {
        warn(&unbacked_relation_warning(&relation));
    }

    // 2. Apply pending migrations first, so the diff below is taken against
    //    a database that has them and the new migration does not repeat
    //    their DDL.
    output::step(2, total_steps, "Checking migration status...");
    if is_postgres_provider(&config.database.provider) {
        apply_pending_before_dev(&cwd, &config, args.create_only).await?;
    }

    // 3. Diff schema against database
    output::step(3, total_steps, "Comparing schema to database...");
    // The directory is `<timestamp>_<name>`: an unnamed migration is
    // just `migration`, without repeating the timestamp.
    let migration_name = args.name.unwrap_or_else(|| "migration".to_string());

    // Resolve the current database structure as the diff source (introspected),
    // or None when no database is reachable (greenfield → full-creation DDL).
    let source = with_migrated_extensions(
        resolve_source_schema(&config, &schema).await?,
        &config,
        &migrations_dir,
    )
    .await?;
    let generated = generate_migration_sql(&schema, source, &config, args.allow_destructive)?;

    // 4. Generate migration
    output::step(4, total_steps, "Generating migration...");
    let Some(migration_sql) = generated.statements_sql() else {
        output::newline();
        if generated.skipped.is_empty() {
            report_no_statements(&generated, "No migration created.");
            return Ok(());
        }
        // Only changes that need --allow-destructive remain: the database
        // still does not match the schema, which is a migration error.
        print_notes(&generated);
        return Err(CliError::Migration(dev_skipped_error(
            generated.skipped.len(),
        )));
    };
    print_notes(&generated);
    // A new migration never takes an id the event log already records (a
    // migration `dev` generated and removed after it failed, or one applied
    // elsewhere), whose events would then be read as its own.
    let reserved = logged_migration_ids(&config).await?;
    let written = write_generated_migrations(
        &migrations_dir,
        &migration_name,
        &generated,
        migration_sql,
        &reserved,
    )?;
    if written.len() > 1 {
        output::list_item(&format!(
            "The enum values it adds are a migration of their own ({}), committed before the \
             rest ({}), which uses them",
            display_dir_name(&written[0].0),
            display_dir_name(&written[1].0),
        ));
    }

    // 5. Apply migration (if not --create-only)
    if !args.create_only {
        output::step(5, total_steps, "Applying migration...");
        if is_postgres_provider(&config.database.provider) {
            require_postgres("dev", &config)?;
            let url = get_database_url(&config)?;
            let migrator = pg::build(&cwd, &config, &url, false).await?;
            match migrator.deploy().await {
                Ok(result) => report_deploy(&result, false),
                Err(e) => {
                    return Err(discard_failed_dev_migrations(&migrator, &written, e).await);
                }
            }
        } else {
            for (path, _) in &written {
                apply_migration(path, &config).await?;
            }
        }
    } else {
        output::step(5, total_steps, "Skipping apply (--create-only)...");
    }

    // 6. Run seed (if not --skip-seed)
    if !args.skip_seed && !args.create_only {
        output::step(6, total_steps, "Running seed...");

        if let Some(seed_path) = find_seed_file(&cwd, &config) {
            let database_url = get_database_url(&config)?;
            let runner = SeedRunner::new(
                seed_path,
                database_url,
                config.database.provider.clone(),
                cwd.clone(),
            )?;

            match runner.run().await {
                Ok(result) => {
                    output::list_item(&format!(
                        "Seeded {}",
                        output::count(result.records_affected as usize, "record", "records")
                    ));
                }
                Err(e) => {
                    output::warn(&format!("Seed failed: {}. Continuing...", e));
                }
            }
        } else {
            output::list_item("No seed file found, skipping");
        }
    }

    output::newline();
    success(&format!("Migration '{}' created", migration_name));

    output::newline();
    output::section("Next steps");
    output::list_item("Review the generated migration SQL");
    output::list_item("Run `prax generate` to update your client");

    Ok(())
}

/// `migrate dev` failed to apply the migrations it generated in this run
/// (`written`: each directory with its SQL, in apply order). Each one the
/// event log shows applied is kept (an enum values migration applied before
/// the rest failed); each one partly applied (a non-transactional step
/// committed before the failure) is kept too, with how to recover it; each
/// one never applied is removed, so the next `dev` generates it afresh
/// rather than finding a broken migration pending. The error says what
/// happened to each directory and shows the SQL of those removed. The
/// failure the event log records for a migration never applied does not
/// make its id "applied but missing on disk".
async fn discard_failed_dev_migrations(
    migrator: &pg::PgMigrator,
    written: &[(PathBuf, String)],
    error: prax_migrate::MigrationError,
) -> CliError {
    let failure = cli_migrate_error(error);
    let mut what = Vec::new();
    let mut removed_sql = Vec::new();
    let mut removed_any = false;
    for (path, sql) in written {
        let dir_name = display_dir_name(path);
        let id = prax_migrate::normalize_migration_id(&dir_name);
        let (applied, partly_applied) = match migrator.history_of(&id).await {
            Ok(events) => {
                let state = prax_migrate::MigrationState::from_events(events);
                let applied = state.is_applied(&id);
                (applied, !applied && !state.completed_steps(&id).is_empty())
            }
            // Unknown: keep the directory.
            Err(_) => (false, true),
        };
        if applied {
            let rollback = if path.join("down.sql").is_file() {
                "roll it back with `prax migrate rollback` if you no longer want it"
            } else {
                "it has no down.sql, so it cannot be rolled back"
            };
            what.push(format!(
                "The migration `dev` generated ({}) was applied and kept; {rollback}.",
                path.display()
            ));
        } else if partly_applied {
            what.push(format!(
                "The migration `dev` generated ({}) was kept: part of it may have been applied \
                 (see `prax migrate history`). {}",
                path.display(),
                partly_applied_recovery(&dir_name)
            ));
        } else {
            match std::fs::remove_dir_all(path) {
                Ok(()) => {
                    removed_any = true;
                    what.push(format!(
                        "The migration `dev` generated was not applied and was removed ({}).",
                        path.display()
                    ));
                }
                Err(e) => what.push(format!(
                    "The migration `dev` generated was not applied; removing it ({}) failed: \
                     {e}. Delete it before running `prax migrate dev` again.",
                    path.display()
                )),
            }
            removed_sql.push(format!("SQL of {dir_name}:\n\n{}", sql.trim_end()));
        }
    }
    if removed_any {
        what.push(
            "Fix the schema (or the data) and run `prax migrate dev` again; it generates only \
             what is not applied."
                .to_string(),
        );
    }
    let mut message = format!("{}\n\n{}", failure_message(failure), what.join("\n"));
    for sql in removed_sql {
        message.push_str("\n\n");
        message.push_str(&sql);
    }
    CliError::Migration(message)
}

/// The name of directory `path` (its last component).
fn display_dir_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The ids the event log records (any event), so a new migration avoids
/// them; empty when no database URL is configured, the database cannot be
/// reached (`dev` then treats it as new), or it has no event log.
async fn logged_migration_ids(config: &Config) -> CliResult<Vec<String>> {
    if !is_postgres_provider(&config.database.provider) {
        return Ok(Vec::new());
    }
    let Some(url) = configured_database_url(config)? else {
        return Ok(Vec::new());
    };
    match pg::logged_ids(config, &url).await {
        Ok(ids) => Ok(ids),
        Err(prax_migrate::MigrationError::ConnectionFailed(_)) => Ok(Vec::new()),
        Err(e) => Err(cli_migrate_error(e)),
    }
}

/// The message of a CLI error, without its variant's prefix.
fn failure_message(error: CliError) -> String {
    match error {
        CliError::Migration(message) => message,
        other => other.to_string(),
    }
}

/// `migrate dev` step 2: when migrations are pending, apply them (and report
/// which) before the new migration is diffed. With `--create-only` nothing
/// may be applied, so pending migrations are an error instead.
///
/// Runs before anything is written. The status may go unread only when
/// - no database URL is configured (no `[database] url` and no
///   `DATABASE_URL`; a `url` referencing an unset variable is an error), or
/// - the database cannot be reached ([`MigrationError::ConnectionFailed`])
///   and the migrations directory holds no migrations,
///
/// and the diff then falls back as usual (a new database). Any other error
/// (an invalid migration, a refused adoption, an ambiguous `Rename`, a build
/// without the `postgres` feature, a server that refuses the connection, or
/// an unreachable database while migrations exist, whose DDL the new
/// migration would repeat) stops `dev`, as does an applied migration whose
/// file changed (the checksum mismatch deploy reports) and a missing
/// migrations directory while the database has applied migrations.
///
/// [`MigrationError::ConnectionFailed`]: prax_migrate::MigrationError::ConnectionFailed
async fn apply_pending_before_dev(cwd: &Path, config: &Config, create_only: bool) -> CliResult<()> {
    // A `[database] url` referencing an unset variable is an error here,
    // before anything is written; only a project with no URL at all skips
    // the check.
    let Some(url) = configured_database_url(config)? else {
        output::info("No database URL configured; not checking for pending migrations.");
        return Ok(());
    };
    let dir = migrations_dir(cwd, config);
    if !dir.is_dir() {
        return check_no_applied_without_dir(config, &url, &dir).await;
    }
    let migrator = pg::build(cwd, config, &url, false).await?;
    let status = match migrator.status().await {
        Ok(status) => status,
        Err(prax_migrate::MigrationError::ConnectionFailed(msg)) => {
            let dir = migrations_dir(cwd, config);
            let files = prax_migrate::MigrationFileManager::new(&dir)
                .list_migrations()
                .await
                .map_err(cli_migrate_error)?;
            if !files.is_empty() {
                return Err(CliError::Unreachable(format!(
                    "{msg}. {} holds {} that cannot be checked against the database, so a \
                     new migration could repeat their DDL; nothing was written. Make the \
                     database reachable (or fix DATABASE_URL) and run `prax migrate dev` \
                     again",
                    dir.display(),
                    output::count(files.len(), "migration", "migrations")
                )));
            }
            output::info(&format!(
                "Could not connect to the database ({msg}); no migrations yet, so none can be pending."
            ));
            return Ok(());
        }
        Err(e) => return Err(cli_migrate_error(e)),
    };
    // As deploy would: an applied migration that changed stops `dev` before
    // anything is generated.
    if let Some(m) = status.modified.first() {
        return Err(cli_migrate_error(
            prax_migrate::MigrationError::ChecksumMismatch {
                id: m.directory.clone(),
                expected: m.expected.clone(),
                actual: m.actual.clone(),
            },
        ));
    }
    // A migration a failed run applied part of, whose directory is gone:
    // deploy cannot finish it, so `dev` stops here, before anything is
    // generated (not after writing a migration deploy then refuses).
    if let Some(message) = partly_applied_without_directory_dev_error(&status) {
        return Err(CliError::Migration(message));
    }
    let pending = status.pending;
    if pending.is_empty() {
        // As status and deploy do (deploy, when it runs below, warns
        // itself): an applied migration without its directory.
        if !status.missing.is_empty() {
            warn(&missing_status_warning(&status.missing, &dir));
        }
        return Ok(());
    }
    output::list(&pending_header(pending.len()));
    for id in &pending {
        output::list_item(id);
    }
    output::newline();
    if create_only {
        return Err(CliError::Command(create_only_pending_error(&pending)));
    }
    output::info("Applying pending migrations before diffing...");
    // As deploy reports it: a migration that failed part-way is partly
    // applied, with how to recover it.
    let result = migrator
        .deploy()
        .await
        .map_err(|e| deploy_failure(with_directory_names(e, &dir), &dir))?;
    for id in &result.baselined_migrations {
        output::list_item(&format!("Baselined {id}"));
    }
    for id in &result.applied_migrations {
        output::list_item(&format!("Applied {id}"));
    }
    for w in &result.warnings {
        warn(w);
    }
    output::newline();
    Ok(())
}

/// The `migrate dev` error for the partly applied migrations of `status`
/// whose directory is missing (`None` when there are none): each named,
/// with its failed step and how to recover it.
fn partly_applied_without_directory_dev_error(
    status: &prax_migrate::MigrationStatus,
) -> Option<String> {
    let lines: Vec<String> = status
        .partly_applied
        .iter()
        .filter(|p| !status.pending.contains(&p.id))
        .map(|p| {
            format!(
                "Migration {id} is partly applied ({} failed), but its migration directory is \
                 missing; nothing was written. Restore its directory and run `prax migrate \
                 deploy` to finish it, or revert the steps it applied by hand and run `prax \
                 migrate resolve {id} --rolled-back`; then run `prax migrate dev` again.",
                p.failed_step_label(),
                id = status.display_name(&p.id),
            )
        })
        .collect();
    if lines.is_empty() {
        None
    } else {
        Some(lines.join(" "))
    }
}

/// `migrate dev` with no migrations directory: fine for a database with no
/// migration history (the first migration creates the directory), an error
/// when migrations are applied, as `status` and `deploy` report it: their
/// files are gone, so a new migration could not be diffed against them.
async fn check_no_applied_without_dir(config: &Config, url: &str, dir: &Path) -> CliResult<()> {
    require_postgres("dev", config)?;
    let applied = match pg::applied_ids(config, url).await {
        Ok(applied) => applied,
        Err(prax_migrate::MigrationError::ConnectionFailed(msg)) => {
            output::info(&format!(
                "Could not connect to the database ({msg}); no migrations yet, so none can be pending."
            ));
            return Ok(());
        }
        Err(e) => return Err(cli_migrate_error(e)),
    };
    let Some(first) = applied.first() else {
        return Ok(());
    };
    Err(CliError::Migration(format!(
        "migrations directory '{}' does not exist, but the database has {} (first: \
         {first}); nothing was written. Restore the directory, or point \
         [migrations].directory at the directory holding your migrations",
        dir.display(),
        output::count(applied.len(), "applied migration", "applied migrations"),
    )))
}

/// Run `prax migrate deploy` - production deployment
async fn run_deploy(args: crate::cli::MigrateDeployArgs) -> CliResult<()> {
    output::header("Migrate Deploy");

    let cwd = std::env::current_dir()?;
    let config = load_config(&cwd)?;
    require_postgres("deploy", &config)?;
    let url = get_database_url(&config)?;
    let migrator = pg::build(&cwd, &config, &url, args.dry_run).await?;

    output::kv(
        "Migrations",
        &migrations_dir(&cwd, &config).display().to_string(),
    );
    output::kv("Schema", &migrate_schema(&config));
    output::newline();

    output::step(1, 2, "Applying migrations...");
    let dir = migrations_dir(&cwd, &config);
    let result = migrator
        .deploy()
        .await
        .map_err(|e| deploy_failure(with_directory_names(e, &dir), &dir))?;

    output::step(2, 2, "Done");
    report_deploy(&result, args.dry_run);
    Ok(())
}

/// A failed deploy's error: when a step after a migration's first failed,
/// its earlier steps stay committed, so the error says the migration is
/// partly applied and how to recover (never a rollback, which is refused
/// until it is finished or resolved).
fn deploy_failure(error: prax_migrate::MigrationError, dir: &Path) -> CliError {
    let hint = match &error {
        prax_migrate::MigrationError::StepFailed {
            migration_id,
            step_index,
            ..
        } if *step_index > 0 => Some(partly_applied_recovery(
            &directory_name_of(dir, migration_id).unwrap_or_else(|| migration_id.clone()),
        )),
        _ => None,
    };
    match (cli_migrate_error(error), hint) {
        (CliError::Migration(message), Some(hint)) => {
            CliError::Migration(format!("{message}\n\n{hint}"))
        }
        (other, _) => other,
    }
}

/// How to recover migration `name` (a directory name) a failed run applied
/// part of.
fn partly_applied_recovery(name: &str) -> String {
    format!(
        "Migration {name} is partly applied: the steps before the failed one stay \
         committed. Fix the failing step and run `prax migrate deploy` to finish it (deploy \
         resumes at that step), or revert the steps it applied by hand and run `prax migrate \
         resolve {name} --rolled-back`. `prax migrate rollback` refuses to run until then."
    )
}

/// Print the outcome of a deploy.
fn report_deploy(result: &prax_migrate::MigrationResult, dry_run: bool) {
    output::newline();
    for id in &result.baselined_migrations {
        let verb = if dry_run { "Would adopt" } else { "Adopted" };
        output::list_item(&format!("{verb} {id} (already applied by the legacy tool)"));
    }
    for id in &result.applied_migrations {
        let verb = if dry_run { "Would apply" } else { "Applied" };
        output::list_item(&format!("{verb} {id}"));
    }
    // A dry run's warnings only restate the lists above.
    if !dry_run {
        for w in &result.warnings {
            warn(w);
        }
    }
    output::newline();
    if result.applied_migrations.is_empty() && result.baselined_migrations.is_empty() {
        success("No pending migrations to apply.");
    } else if dry_run {
        output::info("Dry run: no changes were made.");
    } else {
        success(&deploy_success_message(
            result.applied_count,
            result.baselined_migrations.len(),
        ));
    }
}

/// The success line of a deploy that applied `applied` migrations and
/// adopted `adopted` legacy ones.
fn deploy_success_message(applied: usize, adopted: usize) -> String {
    let adopted_text = output::count(adopted, "legacy migration", "legacy migrations");
    match (applied, adopted) {
        (_, 0) => format!(
            "Applied {} successfully!",
            output::count(applied, "migration", "migrations")
        ),
        (0, _) => format!("Adopted {adopted_text} successfully!"),
        _ => format!(
            "Applied {} and adopted {adopted_text} successfully!",
            output::count(applied, "migration", "migrations")
        ),
    }
}

/// The header above the pending migrations `dev` applies first.
fn pending_header(n: usize) -> String {
    format!(
        "{} found:",
        output::count(n, "pending migration", "pending migrations")
    )
}

/// The `dev --create-only` refusal while migrations are pending.
fn create_only_pending_error(pending: &[String]) -> String {
    let verb = if pending.len() == 1 { "is" } else { "are" };
    format!(
        "{} ({}) {verb} not applied yet; apply pending migrations first (`prax migrate \
         deploy`), so the new migration is diffed against a database that has them, or \
         run `prax migrate dev` without --create-only to apply them and create the \
         migration in one go",
        output::count(pending.len(), "pending migration", "pending migrations"),
        pending.join(", ")
    )
}

/// Run `prax migrate reset` - drop and recreate the configured schema, then deploy
async fn run_reset(args: crate::cli::MigrateResetArgs) -> CliResult<()> {
    output::header("Migrate Reset");

    let cwd = std::env::current_dir()?;
    let config = load_config(&cwd)?;
    let url = get_database_url(&config)?;
    reset_preflight(&config, &url, args.force_remote)?;
    let schema = migrate_schema(&config);

    if !args.force {
        warn(&reset_warning(&schema));
        output::newline();
        if !output::confirm("Are you sure you want to reset the database?") {
            output::newline();
            output::info("Reset cancelled.");
            return Ok(());
        }
    }

    output::newline();
    // Drop, recreate and redeploy under the migration advisory lock, so a
    // concurrent deploy cannot interleave.
    let migrator = pg::build(&cwd, &config, &url, false).await?;
    if args.skip_migrations {
        migrator.reset_schema().await.map_err(cli_migrate_error)?;
        output::list_item(&format!("Recreated schema \"{schema}\""));
        output::newline();
        success("Schema reset.");
        return Ok(());
    }
    let result = migrator.reset().await.map_err(cli_migrate_error)?;
    output::list_item(&format!("Recreated schema \"{schema}\""));
    report_deploy(&result, false);

    if args.seed {
        if let Some(seed_path) = find_seed_file(&cwd, &config) {
            let runner = SeedRunner::new(
                seed_path,
                url,
                config.database.provider.clone(),
                cwd.clone(),
            )?;
            let seeded = runner.run().await?;
            output::list_item(&format!(
                "Seeded {}",
                output::count(seeded.records_affected as usize, "record", "records")
            ));
        } else {
            output::list_item("No seed file found, skipping");
        }
    }
    Ok(())
}

/// What `reset` is about to destroy, for the confirmation prompt.
fn reset_warning(schema: &str) -> String {
    format!(
        "This will drop schema \"{schema}\" with CASCADE. It is the schema holding the \
         `_prax_migrations` event log (`[migrate].schema`): every table, view, function \
         and other object in it, with their data, extensions and grants, will be deleted! \
         Objects your migrations created in other schemas (migration SQL runs under the \
         connection's search_path) are not dropped."
    )
}

/// Checks before `reset` touches anything: PostgreSQL provider first, then
/// the host.
fn reset_preflight(config: &Config, url: &str, force_remote: bool) -> CliResult<()> {
    require_postgres("reset", config)?;
    ensure_reset_allowed(url, force_remote)
}

/// `reset` drops a schema: refuse unless the database is local or the
/// caller passed `--force-remote`.
fn ensure_reset_allowed(url: &str, force_remote: bool) -> CliResult<()> {
    if force_remote || is_local_database_url(url) {
        return Ok(());
    }
    Err(CliError::Command(
        "migrate reset refuses to reset a database that is not on localhost, 127.0.0.1, ::1 \
         or a unix socket; pass --force-remote to reset it anyway"
            .to_string(),
    ))
}

/// Whether every host the URL can connect to is local. An empty host means
/// the default unix socket; a URL that does not parse is not local.
fn is_local_database_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    let mut hosts: Vec<String> = Vec::new();
    match parsed.host() {
        Some(url::Host::Domain(d)) => {
            // A percent-encoded absolute path is a unix socket directory.
            if d.to_ascii_lowercase().starts_with("%2f") {
                hosts.push("/".to_string());
            } else if !d.is_empty() {
                hosts.push(d.to_string());
            }
        }
        Some(url::Host::Ipv4(ip)) => hosts.push(ip.to_string()),
        Some(url::Host::Ipv6(ip)) => hosts.push(ip.to_string()),
        None => {}
    }
    for (key, value) in parsed.query_pairs() {
        if key == "host" || key == "hostaddr" {
            hosts.extend(value.split(',').map(str::to_string));
        }
    }
    hosts
        .iter()
        .all(|h| matches!(h.as_str(), "localhost" | "127.0.0.1" | "::1") || h.starts_with('/'))
}

/// Run `prax migrate status` - show migration status
async fn run_status() -> CliResult<()> {
    let cwd = std::env::current_dir()?;
    run_status_in(&cwd).await
}

/// `migrate status` for the project in `cwd`.
async fn run_status_in(cwd: &Path) -> CliResult<()> {
    output::header("Migration Status");

    let cwd = cwd.to_path_buf();
    let config = load_config(&cwd)?;
    if is_postgres_provider(&config.database.provider) {
        // Never fall back to marker files for PostgreSQL: a build without
        // the `postgres` feature says so instead.
        require_postgres("status", &config)?;
        return run_status_pg(&cwd, &config).await;
    }
    let migrations_dir = migrations_dir(&cwd, &config);

    // List all migrations
    let mut migrations = Vec::new();
    if migrations_dir.exists() {
        for entry in std::fs::read_dir(&migrations_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                migrations.push(path);
            }
        }
    }
    migrations.sort();

    if migrations.is_empty() {
        output::info("No migrations found.");
        output::newline();
        output::section("Getting started");
        output::list_item("Run `prax migrate dev` to create your first migration");
        return Ok(());
    }

    output::section("Migrations");

    for (i, migration) in migrations.iter().enumerate() {
        let name = migration.file_name().unwrap().to_string_lossy();
        let applied = is_migration_applied(migration)?;

        let status = if applied {
            output::style_success("✓ Applied")
        } else {
            output::style_pending("○ Pending")
        };

        output::numbered_item(i + 1, &format!("{} - {}", name, status));
    }

    output::newline();

    let applied_count = migrations
        .iter()
        .filter(|m| is_migration_applied(m).unwrap_or(false))
        .count();
    let pending_count = migrations.len() - applied_count;

    output::kv("Total", &migrations.len().to_string());
    output::kv("Applied", &applied_count.to_string());
    output::kv("Pending", &pending_count.to_string());

    Ok(())
}

/// `migrate status` for PostgreSQL: applied and pending migrations, read
/// from the event log.
async fn run_status_pg(cwd: &Path, config: &Config) -> CliResult<()> {
    let url = get_database_url(config)?;
    let migrator = pg::build(cwd, config, &url, false).await?;
    let status = migrator.status().await.map_err(cli_migrate_error)?;

    if status.applied.is_empty() && status.pending.is_empty() && status.partly_applied.is_empty() {
        output::info("No migrations found.");
        output::newline();
        output::section("Getting started");
        output::list_item("Run `prax migrate dev` to create your first migration");
        return Ok(());
    }

    output::section("Migrations");
    for (n, (name, state)) in status_rows(&status).into_iter().enumerate() {
        output::numbered_item(n + 1, &format!("{name} - {state}"));
    }
    output::newline();
    let counts = StatusCounts::of(&status);
    output::kv("Total", &counts.total.to_string());
    output::kv("Applied", &counts.applied.to_string());
    if counts.adopting > 0 {
        output::kv("Adopt pending", &counts.adopting.to_string());
    }
    output::kv("Pending", &counts.pending.to_string());
    if counts.partly_applied > 0 {
        output::kv("Partly applied", &counts.partly_applied.to_string());
    }
    if !status.modified.is_empty() {
        output::kv("Modified", &status.modified.len().to_string());
    }
    if !status.missing.is_empty() {
        output::kv("Missing", &status.missing.len().to_string());
        output::newline();
        warn(&missing_status_warning(
            &status.missing,
            &migrations_dir(cwd, config),
        ));
    }
    // Non-zero exit, so scripts checking status see it: deploy refuses to
    // run until each modified migration is reverted or accepted, and an
    // applied migration without its directory cannot be rolled back
    // (usually the wrong checkout or migrations directory).
    let mut problems = Vec::new();
    if !status.partly_applied.is_empty() {
        problems.push(partly_applied_status_error(&status));
    }
    if !status.modified.is_empty() {
        problems.push(modified_status_error(&status.modified));
    }
    if !status.missing.is_empty() {
        problems.push(missing_status_error(&status.missing));
    }
    if !problems.is_empty() {
        return Err(CliError::Migration(problems.join("; ")));
    }
    Ok(())
}

/// The counts `migrate status` prints: each migration counted once, a
/// partly applied one as partly applied (not also pending), whether or not
/// its directory is still there.
#[derive(Debug, PartialEq, Eq)]
struct StatusCounts {
    total: usize,
    applied: usize,
    adopting: usize,
    pending: usize,
    partly_applied: usize,
}

impl StatusCounts {
    fn of(status: &prax_migrate::MigrationStatus) -> Self {
        let adopting = usize::from(status.pending_adoption.is_some());
        let partly_pending = status
            .partly_applied
            .iter()
            .filter(|p| status.pending.contains(&p.id))
            .count();
        let partly_applied = status.partly_applied.len();
        let applied = status.total_applied - adopting;
        let pending = status.total_pending - partly_pending;
        Self {
            total: applied + adopting + pending + partly_applied,
            applied,
            adopting,
            pending,
            partly_applied,
        }
    }
}

/// The `migrate status` warning for applied migrations with no directory in
/// `dir`, worded as deploy's warning.
fn missing_status_warning(missing: &[String], dir: &Path) -> String {
    let n = missing.len();
    let what = if n == 1 {
        "applied migration has"
    } else {
        "applied migrations have"
    };
    format!(
        "{n} {what} no migration directory in '{}': {}. If that is on purpose (squashed \
         into a baseline), acknowledge it with `prax migrate resolve <id> --removed`",
        dir.display(),
        missing.join(", ")
    )
}

/// The `migrate status` error for applied migrations with no directory.
fn missing_status_error(missing: &[String]) -> String {
    let n = missing.len();
    let (what, pronoun) = if n == 1 {
        ("applied migration has", "it")
    } else {
        ("applied migrations have", "they")
    };
    format!(
        "{n} {what} no migration directory ({}), so {pronoun} cannot be rolled back; \
         restore the directory, point [migrations].directory at the directory holding \
         your migrations, or, if it was removed on purpose (squashed into a baseline), \
         acknowledge it with `prax migrate resolve <id> --removed`",
        missing.join(", ")
    )
}

/// The `migrate status` error for migrations a failed deploy applied part
/// of: rollback is refused until each is finished or resolved.
fn partly_applied_status_error(status: &prax_migrate::MigrationStatus) -> String {
    let name = |p: &prax_migrate::PartlyApplied| {
        format!(
            "{} ({} failed)",
            status.display_name(&p.id),
            p.failed_step_label()
        )
    };
    let (on_disk, missing): (Vec<_>, Vec<_>) = status
        .partly_applied
        .iter()
        .partition(|p| status.pending.contains(&p.id));
    let mut parts = Vec::new();
    if !on_disk.is_empty() {
        let named: Vec<String> = on_disk.iter().map(|p| name(p)).collect();
        let (what, it) = if named.len() == 1 {
            ("migration is", "it")
        } else {
            ("migrations are", "each")
        };
        parts.push(format!(
            "{} {what} partly applied: {}. Fix the failing step and run `prax migrate deploy` \
             to finish {it}, or revert the steps {it} applied by hand and run `prax migrate \
             resolve <migration> --rolled-back`",
            named.len(),
            named.join(", ")
        ));
    }
    if !missing.is_empty() {
        let named: Vec<String> = missing.iter().map(|p| name(p)).collect();
        let (what, it, its) = if named.len() == 1 {
            ("migration is", "it", "its")
        } else {
            ("migrations are", "each", "their")
        };
        parts.push(format!(
            "{} {what} partly applied, but {its} migration directory is missing: {}. \
             Restore the directory, then fix the failing step and run `prax migrate deploy` \
             to finish {it}; or revert the steps {it} applied by hand and run `prax migrate \
             resolve <migration> --rolled-back`",
            named.len(),
            named.join(", ")
        ));
    }
    format!(
        "{}; `prax migrate rollback` refuses to run until then",
        parts.join("; ")
    )
}

/// The `migrate status` error for applied migrations whose file changed.
fn modified_status_error(modified: &[prax_migrate::ModifiedMigration]) -> String {
    let n = modified.len();
    let (verb, pronoun) = if n == 1 {
        ("migration changed since it was", "it")
    } else {
        ("migrations changed since they were", "each")
    };
    let dirs: Vec<&str> = modified.iter().map(|m| m.directory.as_str()).collect();
    format!(
        "{n} applied {verb} applied ({}); deploy refuses to run until {pronoun} is \
         reverted, or accepted with `prax migrate resolve --checksum <directory>`",
        dirs.join(", ")
    )
}

/// The rows of `migrate status`: every applied and pending migration,
/// sorted by id, named by its directory (the id alone when it has none on
/// disk), with its styled state. An applied migration whose file changed
/// since it was applied says so and how to accept the change; one whose
/// directory is missing says that, as does a partly applied one (listed
/// among the pending, or on a row of its own when its directory is gone).
fn status_rows(status: &prax_migrate::MigrationStatus) -> Vec<(String, String)> {
    let mut rows: Vec<(&str, String, String)> = status
        .applied
        .iter()
        .map(|record| {
            let state = match status.modified.iter().find(|m| m.id == record.id) {
                Some(m) => output::style_error(&format!(
                    "✗ Modified since applied — run `prax migrate resolve --checksum {}`",
                    m.directory
                )),
                None if status.missing.contains(&record.id) => {
                    output::style_error("✗ Applied, but its migration directory is missing")
                }
                // Deploy records it as applied without running it.
                None if status.pending_adoption.as_ref() == Some(&record.id) => {
                    output::style_pending("◐ Adopt pending (baseline)")
                }
                None => output::style_success("✓ Applied"),
            };
            (
                record.id.as_str(),
                status.display_name(&record.id).to_string(),
                state,
            )
        })
        .chain(status.pending.iter().map(|id| {
            let state = match status.partly_applied.iter().find(|p| &p.id == id) {
                Some(p) => output::style_error(&format!(
                    "◐ Partly applied ({} failed)",
                    p.failed_step_label()
                )),
                None => output::style_pending("○ Pending"),
            };
            (id.as_str(), status.display_name(id).to_string(), state)
        }))
        // A partly applied migration is pending, unless its directory is
        // gone: it gets a row of its own.
        .chain(
            status
                .partly_applied
                .iter()
                .filter(|p| !status.pending.contains(&p.id))
                .map(|p| {
                    (
                        p.id.as_str(),
                        status.display_name(&p.id).to_string(),
                        output::style_error(&format!(
                            "◐ Partly applied ({} failed), but its migration directory is \
                             missing",
                            p.failed_step_label()
                        )),
                    )
                }),
        )
        .collect();
    rows.sort_by(|a, b| a.0.cmp(b.0));
    rows.into_iter()
        .map(|(_, name, state)| (name, state))
        .collect()
}

/// Run `prax migrate resolve` - resolve migration issues
async fn run_resolve(args: crate::cli::MigrateResolveArgs) -> CliResult<()> {
    output::header("Migrate Resolve");

    let chosen = [args.applied, args.rolled_back, args.checksum, args.removed]
        .into_iter()
        .filter(|flag| *flag)
        .count();
    if chosen != 1 {
        return Err(CliError::Command(
            "Must specify exactly one of --applied, --rolled-back, --checksum or --removed"
                .to_string(),
        ));
    }

    let cwd = std::env::current_dir()?;
    let config = load_config(&cwd)?;
    require_postgres("resolve", &config)?;
    let url = get_database_url(&config)?;
    let migrator = pg::build(&cwd, &config, &url, false).await?;
    let reason = args
        .reason
        .as_deref()
        .unwrap_or("resolved with `prax migrate resolve`");

    if args.removed {
        let dir = migrations_dir(&cwd, &config);
        let id = acknowledge_removed(&migrator, &dir, &args.migration, reason).await?;
        output::newline();
        success(&format!(
            "Recorded in {} that migration '{id}' was removed on purpose.",
            dir.join(RESOLUTIONS_FILE).display()
        ));
        return Ok(());
    }

    let outcome = if args.checksum {
        migrator
            .accept_checksum(&args.migration, reason)
            .await
            .map(|()| "Accepted the current checksum of")
    } else {
        migrator
            .resolve(&args.migration, args.applied, reason)
            .await
            .map(|()| {
                if args.applied {
                    "Marked as applied:"
                } else {
                    "Marked as rolled back:"
                }
            })
    };
    let done = outcome.map_err(cli_migrate_error)?;

    output::newline();
    success(&format!("{done} migration '{}'.", args.migration));
    Ok(())
}

/// The resolutions file in the migrations directory.
const RESOLUTIONS_FILE: &str = "resolutions.toml";

/// Add a `removed` entry for applied migration `migration` (an id or
/// directory name) to `dir`'s resolutions.toml, and return its id. Refused
/// unless status reports it applied with no directory.
async fn acknowledge_removed(
    migrator: &pg::PgMigrator,
    dir: &Path,
    migration: &str,
    reason: &str,
) -> CliResult<String> {
    let id = prax_migrate::normalize_migration_id(migration);
    let status = migrator.status().await.map_err(cli_migrate_error)?;
    if !status.missing.contains(&id) {
        let why = if status.applied.iter().any(|r| r.id == id) {
            "its directory is still there"
        } else {
            "it is not an applied migration"
        };
        return Err(CliError::Migration(format!(
            "cannot mark migration '{id}' as removed: {why}. `--removed` acknowledges an \
             applied migration whose directory was deleted on purpose"
        )));
    }
    let path = dir.join(RESOLUTIONS_FILE);
    let mut resolutions = prax_migrate::ResolutionConfig::load(&path)
        .await
        .map_err(cli_migrate_error)?;
    resolutions
        .add(prax_migrate::Resolution::removed(id.clone(), reason))
        .map_err(cli_migrate_error)?;
    resolutions.save(&path).await.map_err(cli_migrate_error)?;
    Ok(id)
}

/// Run `prax migrate diff` - generate schema DDL without applying
async fn run_diff(args: crate::cli::MigrateDiffArgs) -> CliResult<()> {
    output::header("Migrate Diff");

    let cwd = std::env::current_dir()?;
    let config = load_config(&cwd)?;

    // Diffing against a stored migration requires a migration snapshot store,
    // which is not wired into the CLI. The live-database source is supported
    // (that is the whole point of this command); a *specific past migration*
    // as the source is not.
    if let Some(from_migration) = &args.from_migration {
        return Err(CliError::Migration(format!(
            "--from-migration '{}' is not supported: diffing against a specific \
             migration requires a migration snapshot store, which is not yet \
             wired into the CLI. Omit --from-migration to diff against the live \
             database, or pass --from-empty for the schema's full DDL.",
            from_migration
        )));
    }

    // Parse the desired (target) schema.
    output::step(1, 2, "Parsing schema...");
    let loaded = crate::schema_loader::load_schema(args.schema.as_deref())?;
    let schema = loaded.schema;

    // Resolve the current database structure as the diff source (introspected),
    // or None when no database is reachable (greenfield → full-creation DDL).
    // `--from-empty` compares against an empty database without connecting.
    let source = if args.from_empty {
        output::step(2, 2, "Comparing schema to an empty database...");
        None
    } else {
        output::step(2, 2, "Comparing schema to database...");
        with_migrated_extensions(
            resolve_source_schema(&config, &schema).await?,
            &config,
            &migrations_dir(&cwd, &config),
        )
        .await?
    };
    let generated = generate_migration_sql(&schema, source, &config, args.allow_destructive)?;
    let ddl_sql = generated.statements_sql().unwrap_or_default();

    output::newline();
    if !generated.has_statements {
        report_no_statements(&generated, "No DDL generated.");
    }

    let scripts = diff_scripts(&generated, ddl_sql);
    for (title, sql) in &scripts {
        output::newline();
        output::section(title);
        output::code(sql, "sql");
    }

    if let Some(output_path) = args.output {
        std::fs::write(&output_path, diff_file_text(&scripts))?;
        output::newline();
        success(&format!("DDL written to {}", output_path.display()));
    }

    Ok(())
}

/// The scripts `migrate diff` prints, titled: the DDL (`ddl_sql`), or, when
/// the enum values it adds are a migration of their own (as `dev` writes
/// them), those values first and the rest second, each to run and commit
/// on its own.
fn diff_scripts(generated: &GeneratedMigration, ddl_sql: &str) -> Vec<(String, String)> {
    match &generated.enum_values_first {
        Some(values) => vec![
            (
                "Generated DDL, 1 of 2: enum values (commit before running 2 of 2)".to_string(),
                values.sql.clone(),
            ),
            (
                "Generated DDL, 2 of 2 (run after 1 of 2 is committed)".to_string(),
                ddl_sql.to_string(),
            ),
        ],
        None => vec![("Generated DDL".to_string(), ddl_sql.to_string())],
    }
}

/// The text `migrate diff --output` writes: the scripts in order, each after
/// the first marked as needing the ones before it committed.
fn diff_file_text(scripts: &[(String, String)]) -> String {
    let mut text = String::new();
    for (n, (_, sql)) in scripts.iter().enumerate() {
        if n > 0 {
            text.push_str(&format!(
                "\n-- ---- Part {} of {}: run in a transaction of its own, after part {n} is \
                 committed ----\n\n",
                n + 1,
                scripts.len()
            ));
        }
        text.push_str(sql);
    }
    text
}

/// Run `prax migrate rollback` - rollback the last applied migration, or
/// every migration newer than `--to`
async fn run_rollback(args: crate::cli::MigrateRollbackArgs) -> CliResult<()> {
    output::header("Migrate Rollback");

    let cwd = std::env::current_dir()?;
    let config = load_config(&cwd)?;
    require_postgres("rollback", &config)?;
    let url = get_database_url(&config)?;
    let migrator = pg::build(&cwd, &config, &url, false).await?;

    output::newline();
    match &args.to {
        Some(to) => output::info(&format!("Rolling back to migration: {to}")),
        None => output::info("Rolling back last applied migration..."),
    }
    if let Some(reason) = &args.reason {
        output::kv("Reason", reason);
    }
    if let Some(user) = &args.user {
        output::kv("User", user);
    }
    output::newline();

    let options = pg::RollbackOptions {
        reason: args.reason.clone(),
        user: args.user.clone(),
    };
    let (rolled_back, error) = pg::rollback(&migrator, args.to.as_deref(), options).await;
    if rolled_back.is_empty() && error.is_none() {
        output::info("Nothing to roll back.");
    }
    // Each rollback commits on its own: report the ones that went through
    // before the error that stopped the rest, by directory name as
    // `status` lists them.
    let dir = migrations_dir(&cwd, &config);
    for id in &rolled_back {
        let name = directory_name_of(&dir, id).unwrap_or_else(|| id.clone());
        success(&format!("Rolled back {name}"));
    }
    match error {
        Some(e) => Err(rollback_failure(e, &dir)),
        None => Ok(()),
    }
}

/// The error that stopped a rollback. A migration adding enum values (the
/// `<name>_enum_values` one `dev` writes) has no down.sql because there is
/// none to write: the error says so, and what to do instead.
fn rollback_failure(error: prax_migrate::MigrationError, dir: &Path) -> CliError {
    if let prax_migrate::MigrationError::NoDownMigration(id) = &error {
        let name = directory_name_of(dir, id).unwrap_or_else(|| id.clone());
        if name.ends_with("_enum_values") {
            return CliError::Migration(format!(
                "{name} adds enum values and cannot be rolled back: PostgreSQL cannot drop a \
                 value from an enum, so it has no down.sql, and the rollback stopped there. \
                 Leave it applied (a value no row uses is harmless; removing it from the \
                 schema later recreates the type), or, on a local database, start over with \
                 `prax migrate reset`, which drops the schema and applies every migration \
                 again"
            ));
        }
    }
    cli_migrate_error(error)
}

/// Run `prax migrate snapshot` - write what the baseline builds
async fn run_snapshot() -> CliResult<()> {
    output::header("Migrate Snapshot");

    let cwd = std::env::current_dir()?;
    let config = load_config(&cwd)?;
    require_postgres("snapshot", &config)?;
    let url = match &config.database.shadow_url {
        Some(url) => url.clone(),
        None => get_database_url(&config)?,
    };
    let files = prax_migrate::MigrationFileManager::new(migrations_dir(&cwd, &config));
    let files = files.list_migrations().await.map_err(cli_migrate_error)?;
    let named = config.migrate.adopt.as_ref().map(|a| &a.baseline);
    let named = named.map(|name| prax_migrate::normalize_migration_id(name));
    let baseline = files.iter().find(|f| match &named {
        Some(id) => f.id == *id,
        None => f.baseline,
    });
    let Some(baseline) = baseline else {
        return Err(CliError::Command(match named {
            Some(id) => format!("baseline migration '{id}' not found in the migrations directory"),
            None => "no migration is a baseline: name it in `[migrate.adopt]`, or write \
                     `baseline = true` in its migration.toml"
                .to_string(),
        }));
    };
    let path = pg::snapshot(baseline, &url, &migrate_schema(&config)).await?;
    let shown = path.strip_prefix(&cwd).unwrap_or(&path);
    success(&format!("Wrote {}", shown.display()));
    Ok(())
}

/// Run `prax migrate history` - view migration history
async fn run_history(args: crate::cli::MigrateHistoryArgs) -> CliResult<()> {
    output::header("Migration History");

    let cwd = std::env::current_dir()?;
    let config = load_config(&cwd)?;
    require_postgres("history", &config)?;
    let url = get_database_url(&config)?;
    let migrator = pg::build(&cwd, &config, &url, false).await?;

    output::newline();
    if let Some(migration) = &args.migration {
        output::section(&format!("History for migration: {}", migration));
    } else {
        output::section("All migrations");
    }
    output::newline();

    // A full directory name names that directory; a bare id the migration
    // recorded under it (refused when ambiguous in a rename chain).
    let events = match &args.migration {
        Some(id) => migrator.history_of(id).await,
        None => migrator.history().await,
    }
    .map_err(cli_migrate_error)?;
    let mut shown = 0;
    for event in &events {
        shown += 1;
        output::list_item(&format!(
            "{} {:?} {}{}",
            event
                .created_at
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default(),
            event.event_type,
            event.migration_id,
            describe_event(&event.event_data)
        ));
    }
    if shown == 0 {
        output::info("No migration events recorded.");
    }
    Ok(())
}

/// A short suffix with the event-specific detail worth showing.
fn describe_event(data: &prax_migrate::EventData) -> String {
    use prax_migrate::EventData;
    match data {
        EventData::Applied { duration_ms, .. } => format!(" ({duration_ms} ms)"),
        EventData::RolledBack {
            duration_ms,
            reason,
            ..
        } => match reason {
            Some(r) => format!(" ({duration_ms} ms): {r}"),
            None => format!(" ({duration_ms} ms)"),
        },
        EventData::Failed { error, .. } => format!(": {error}"),
        EventData::Resolved {
            resolution_type,
            reason,
            ..
        } => format!(" ({resolution_type}): {reason}"),
        EventData::StepApplied {
            step_index,
            step_name,
            ..
        } => format!(" step {} '{step_name}'", step_index + 1),
    }
}

/// Convert a library error for the CLI: a database that could not be
/// reached, or refused the connection, before anything ran is a connection
/// error (exit code 4); everything else, a connection lost part-way
/// included, is a migration error (exit code 5).
fn cli_migrate_error(err: prax_migrate::MigrationError) -> CliError {
    use prax_migrate::MigrationError;
    match err {
        // The library's message names its own remedies (`PgMigrator`,
        // resolutions.toml entries); the CLI user's is `resolve`.
        MigrationError::ChecksumMismatch {
            id,
            expected,
            actual,
        } => CliError::Migration(format!(
            "Checksum mismatch for migration '{id}': recorded {expected}, file now {actual}. \
             If the change is intended, accept it with `prax migrate resolve --checksum {id}`; \
             otherwise restore the file as it was applied"
        )),
        #[cfg(feature = "postgres")]
        MigrationError::InvalidMigration(msg)
            if msg.contains(prax_migrate::postgres::CONFIGURE_ADOPTION_HINT) =>
        {
            CliError::Migration(format!(
                "Invalid migration: {}",
                msg.replace(
                    prax_migrate::postgres::CONFIGURE_ADOPTION_HINT,
                    "Configure `[migrate.adopt]` in prax.toml to take it over",
                )
            ))
        }
        // `Other`'s own text is "Migration error: ..." too: shown once.
        #[cfg(feature = "postgres")]
        MigrationError::Other(msg) => {
            CliError::Migration(msg.replace(prax_migrate::postgres::RESOLVE_API_REFERENCE, ""))
        }
        #[cfg(not(feature = "postgres"))]
        MigrationError::Other(msg) => CliError::Migration(msg),
        MigrationError::ConnectionFailed(msg) => CliError::Unreachable(msg),
        MigrationError::ConnectionRefused { message, .. } => CliError::ConnectionRefused(message),
        MigrationError::InvalidDatabaseUrl(message) => {
            CliError::Config(format!("invalid database URL: {message}"))
        }
        other => CliError::Migration(other.to_string()),
    }
}

/// `err` with a migration id it names replaced by the migration's directory
/// name in `dir` (`20240101000000` → `20240101000000_init`), the name
/// `prax migrate resolve` and the listings use.
fn with_directory_names(
    err: prax_migrate::MigrationError,
    dir: &Path,
) -> prax_migrate::MigrationError {
    match err {
        prax_migrate::MigrationError::ChecksumMismatch {
            id,
            expected,
            actual,
        } => prax_migrate::MigrationError::ChecksumMismatch {
            id: directory_name_of(dir, &id).unwrap_or(id),
            expected,
            actual,
        },
        other => other,
    }
}

/// The name of the one directory in `dir` holding migration `id`.
fn directory_name_of(dir: &Path, id: &str) -> Option<String> {
    let mut names = std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| prax_migrate::normalize_migration_id(name) == id);
    let name = names.next()?;
    if names.next().is_some() {
        return None;
    }
    Some(name)
}

/// The schema the migrations run in: `[migrate].schema`, else
/// `[migrations].schema`, else `public`.
fn migrate_schema(config: &Config) -> String {
    config
        .migrate
        .schema
        .clone()
        .or_else(|| config.migrations.schema.clone())
        .unwrap_or_else(|| "public".to_string())
}

/// Whether `provider` names PostgreSQL, which `PgMigrator` serves.
fn is_postgres_provider(provider: &str) -> bool {
    matches!(
        provider.to_lowercase().as_str(),
        "postgresql" | "postgres" | "pg"
    )
}

/// Fail unless the configured provider is PostgreSQL, the only one the
/// migration runtime serves, and this build has PostgreSQL support. A
/// PostgreSQL project on a build without the `postgres` feature is told to
/// rebuild, not that its provider is unsupported.
fn require_postgres(command: &str, config: &Config) -> CliResult<()> {
    if !is_postgres_provider(&config.database.provider) {
        return Err(CliError::Command(format!(
            "only PostgreSQL is supported by `prax migrate {command}` (provider is '{}')",
            config.database.provider
        )));
    }
    if !cfg!(feature = "postgres") {
        return Err(no_postgres_support());
    }
    Ok(())
}

/// The error for a build without the `postgres` feature.
fn no_postgres_support() -> CliError {
    CliError::Command(
        "this prax build has no PostgreSQL support; rebuild with `--features postgres`".to_string(),
    )
}

fn migrations_dir(cwd: &Path, config: &Config) -> PathBuf {
    cwd.join(&config.migrations.directory)
}

/// PostgreSQL wiring: build a `PgMigrator` from the CLI configuration.
#[cfg(feature = "postgres")]
mod pg {
    use super::*;
    use prax_migrate::AdoptionConfig;
    pub use prax_migrate::postgres::PgMigrator;
    pub use prax_migrate::postgres::RollbackOptions;

    /// Every id the configured schema's event log records an event for,
    /// sorted (empty when there is no log).
    pub async fn logged_ids(
        config: &Config,
        url: &str,
    ) -> prax_migrate::MigrateResult<Vec<String>> {
        use prax_migrate::MigrationEventStore;
        let store = event_store(config, url).await?;
        if !store.event_log_exists().await? {
            return Ok(Vec::new());
        }
        let ids: std::collections::BTreeSet<String> = store
            .get_all_events()
            .await?
            .into_iter()
            .map(|e| e.migration_id)
            .collect();
        Ok(ids.into_iter().collect())
    }

    /// The ids applied in the configured schema's event log, sorted, read
    /// without the migrations directory (empty when there is no log).
    pub async fn applied_ids(
        config: &Config,
        url: &str,
    ) -> prax_migrate::MigrateResult<Vec<String>> {
        use prax_migrate::MigrationHistoryRepository;
        let store = event_store(config, url).await?;
        if !store.event_log_exists().await? {
            return Ok(Vec::new());
        }
        let mut ids: Vec<String> = store
            .get_applied()
            .await?
            .into_iter()
            .map(|r| r.id)
            .collect();
        ids.sort();
        Ok(ids)
    }

    /// The configured schema's event log, on a pool of its own whose
    /// statements follow the configured lock policy.
    async fn event_store(
        config: &Config,
        url: &str,
    ) -> prax_migrate::MigrateResult<prax_migrate::postgres::PgMigrationStore> {
        use prax_migrate::postgres::PgMigrationStore;
        let pg_config = prax_postgres::PgConfig::from_url(url).map_err(|e| {
            prax_migrate::MigrationError::Database(format!("invalid database url: {e}"))
        })?;
        let policy = config
            .migrate
            .lock_retry_policy()
            .map_err(|e| prax_migrate::MigrationError::other(e.to_string()))?;
        let pool = prax_postgres::PgPoolBuilder::new()
            .config(prax_migrate::postgres::with_lock_timeout_option(
                pg_config, &policy,
            ))
            .build()
            .await
            .map_err(|e| prax_migrate::MigrationError::Database(format!("connect: {e}")))?;
        let store = PgMigrationStore::new(prax_postgres::PgEngine::new(pool))
            .with_schema(migrate_schema(config))
            .with_lock_retry(policy);
        Ok(store)
    }

    /// Roll back (see `PgMigrator::rollback_last_with` and `rollback_to`).
    /// Returns the ids rolled back, newest first, and the error that
    /// stopped the rollback, if any.
    pub async fn rollback(
        migrator: &PgMigrator,
        to: Option<&str>,
        options: RollbackOptions,
    ) -> (Vec<String>, Option<prax_migrate::MigrationError>) {
        match to {
            Some(target) => match migrator.rollback_to(target, options).await {
                Ok(ids) => (ids, None),
                Err(e) => (e.completed, Some(e.source)),
            },
            None => match migrator.rollback_last_with(options).await {
                Ok(id) => (id.into_iter().collect(), None),
                Err(e) => (Vec::new(), Some(e)),
            },
        }
    }

    /// Write the snapshot of what `baseline` builds beside it; its path.
    pub async fn snapshot(
        baseline: &prax_migrate::MigrationFile,
        url: &str,
        schema: &str,
    ) -> CliResult<PathBuf> {
        use prax_migrate::postgres::{CATALOG_FILE, Catalog};
        let shadow = prax_migrate::ShadowConfig::new(url);
        let catalog = Catalog::of_baseline(baseline, shadow, Some(schema)).await;
        let catalog = catalog.map_err(cli_migrate_error)?;
        let path = baseline.path.join(CATALOG_FILE);
        std::fs::write(&path, catalog.to_string())?;
        Ok(path)
    }

    pub(super) fn adoption(cwd: &Path, config: &Config) -> CliResult<Option<AdoptionConfig>> {
        let Some(adopt) = &config.migrate.adopt else {
            return Ok(None);
        };
        let entries_path = cwd.join(&adopt.expected_entries_file);
        let expected = AdoptionConfig::expected_entries_from_file(&entries_path)
            .map_err(|e| CliError::Config(e.to_string()))?;
        let mut cfg = AdoptionConfig::new(
            adopt.legacy_table.clone(),
            adopt.key_column.clone(),
            expected,
            adopt.baseline.clone(),
        );
        if let Some(rename_to) = &adopt.rename_to {
            cfg.rename_to = rename_to.clone();
        }
        cfg.verify_catalog = adopt.verify_catalog;
        cfg.legacy_objects = adopt
            .legacy_objects
            .iter()
            .map(|o| o.to_legacy_object())
            .collect::<CliResult<_>>()?;
        Ok(Some(cfg))
    }

    pub async fn build(
        cwd: &Path,
        config: &Config,
        url: &str,
        dry_run: bool,
    ) -> CliResult<PgMigrator> {
        let mut builder = PgMigrator::builder()
            .url(url)
            .migrations_dir(migrations_dir(cwd, config))
            .schema(migrate_schema(config))
            .lock_retry(config.migrate.lock_retry_policy()?)
            .dry_run(dry_run);
        if let Some(key) = config.migrate.lock_key {
            builder = builder.lock_key(key);
        }
        if let Some(cfg) = adoption(cwd, config)? {
            builder = builder.adoption(cfg);
        }
        builder.build().await.map_err(cli_migrate_error)
    }
}

#[cfg(not(feature = "postgres"))]
#[allow(dead_code)]
mod pg {
    use super::*;

    pub struct Unsupported;

    pub async fn snapshot(_: &prax_migrate::MigrationFile, _: &str, _: &str) -> CliResult<PathBuf> {
        unreachable!("require_postgres refuses a build without the `postgres` feature")
    }

    pub type PgMigrator = Unsupported;

    pub async fn applied_ids(_: &Config, _: &str) -> prax_migrate::MigrateResult<Vec<String>> {
        unreachable!("require_postgres refuses a build without the `postgres` feature")
    }

    /// Without PostgreSQL support there is no event log to read; `dev`
    /// stops before writing anything when a URL is configured.
    pub async fn logged_ids(_: &Config, _: &str) -> prax_migrate::MigrateResult<Vec<String>> {
        Ok(Vec::new())
    }

    impl Unsupported {
        pub async fn status(&self) -> prax_migrate::MigrateResult<prax_migrate::MigrationStatus> {
            unreachable!("Unsupported is never constructed")
        }
        pub async fn deploy(&self) -> prax_migrate::MigrateResult<prax_migrate::MigrationResult> {
            unreachable!("Unsupported is never constructed")
        }

        pub async fn resolve(&self, _: &str, _: bool, _: &str) -> prax_migrate::MigrateResult<()> {
            unreachable!("Unsupported is never constructed")
        }

        pub async fn accept_checksum(&self, _: &str, _: &str) -> prax_migrate::MigrateResult<()> {
            unreachable!("Unsupported is never constructed")
        }

        pub async fn reset(&self) -> prax_migrate::MigrateResult<prax_migrate::MigrationResult> {
            unreachable!("Unsupported is never constructed")
        }

        pub async fn reset_schema(&self) -> prax_migrate::MigrateResult<()> {
            unreachable!("Unsupported is never constructed")
        }

        pub async fn history(
            &self,
        ) -> prax_migrate::MigrateResult<Vec<prax_migrate::MigrationEvent>> {
            unreachable!("Unsupported is never constructed")
        }

        pub async fn history_of(
            &self,
            _: &str,
        ) -> prax_migrate::MigrateResult<Vec<prax_migrate::MigrationEvent>> {
            unreachable!("Unsupported is never constructed")
        }
    }

    #[derive(Default)]
    pub struct RollbackOptions {
        pub reason: Option<String>,
        pub user: Option<String>,
    }

    pub async fn rollback(
        _: &Unsupported,
        _: Option<&str>,
        _: RollbackOptions,
    ) -> (Vec<String>, Option<prax_migrate::MigrationError>) {
        unreachable!("Unsupported is never constructed")
    }

    pub async fn build(_: &Path, _: &Config, _: &str, _: bool) -> CliResult<Unsupported> {
        Err(no_postgres_support())
    }
}

// =============================================================================
// Helper Functions
// =============================================================================

fn load_config(cwd: &Path) -> CliResult<Config> {
    let config_path = cwd.join(CONFIG_FILE_NAME);
    if config_path.exists() {
        Config::load(&config_path)
    } else {
        Ok(Config::default())
    }
}

fn is_migration_applied(migration_path: &Path) -> CliResult<bool> {
    // Check for a marker file indicating the migration has been applied
    // In production, this would check the migration history table
    let marker = migration_path.join(".applied");
    Ok(marker.exists())
}

fn create_migration(
    migrations_dir: &Path,
    name: &str,
    sql: &str,
    down_sql: Option<&str>,
    reserved: &[String],
) -> CliResult<PathBuf> {
    create_migration_at(
        migrations_dir,
        name,
        sql,
        down_sql,
        time::OffsetDateTime::now_utc(),
        reserved,
    )
}

/// Write `generated` (whose text is `sql`) as new migrations in
/// `migrations_dir`, avoiding the ids in `reserved`: when its enum values
/// are a migration of their own, `<name>_enum_values` first (the next
/// migration may use them, so they are committed before it), then the rest
/// as `name`. Returns each directory with its SQL, in apply order.
fn write_generated_migrations(
    migrations_dir: &Path,
    name: &str,
    generated: &GeneratedMigration,
    sql: &str,
    reserved: &[String],
) -> CliResult<Vec<(PathBuf, String)>> {
    let mut written = Vec::new();
    if let Some(values) = &generated.enum_values_first {
        let path = create_migration(
            migrations_dir,
            &format!("{name}_enum_values"),
            &values.sql,
            None,
            reserved,
        )?;
        written.push((path, values.sql.clone()));
    }
    match create_migration(
        migrations_dir,
        name,
        sql,
        generated.down_sql.as_deref(),
        reserved,
    ) {
        Ok(path) => written.push((path, sql.to_string())),
        Err(e) => {
            // Never leave the enum values migration without the rest.
            for (path, _) in &written {
                let _ = std::fs::remove_dir_all(path);
            }
            return Err(e);
        }
    }
    Ok(written)
}

/// Write migration `name` as `<timestamp>_<name>/up.sql` (and `down.sql`),
/// the timestamp being `now`, or the first later second that no existing
/// directory's id and no id in `reserved` (the ids the event log records)
/// uses, so two runs in one second never share an id, and a new migration
/// never inherits a removed one's events. An existing directory is never
/// overwritten.
fn create_migration_at(
    migrations_dir: &Path,
    name: &str,
    sql: &str,
    down_sql: Option<&str>,
    now: time::OffsetDateTime,
    reserved: &[String],
) -> CliResult<PathBuf> {
    std::fs::create_dir_all(migrations_dir)?;
    let mut taken: std::collections::HashSet<String> = reserved.iter().cloned().collect();
    for entry in std::fs::read_dir(migrations_dir)? {
        let entry = entry?;
        if entry.path().is_dir() {
            let dir_name = entry.file_name().to_string_lossy().into_owned();
            taken.insert(prax_migrate::normalize_migration_id(&dir_name));
        }
    }
    let mut at = now;
    let mut id = format_migration_id(at)?;
    while taken.contains(&id) {
        at += time::Duration::SECOND;
        id = format_migration_id(at)?;
    }
    let migration_path = migrations_dir.join(format!("{id}_{name}"));

    // `create_dir` (not `_all`) fails on an existing directory, so a
    // concurrent run cannot be overwritten either.
    std::fs::create_dir(&migration_path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            CliError::Migration(format!(
                "migration directory {} already exists; refusing to overwrite it",
                migration_path.display()
            ))
        } else {
            CliError::Io(e)
        }
    })?;

    // The prax-migrate runtime format: `up.sql`, plus `down.sql` when a down
    // migration exists.
    std::fs::write(migration_path.join("up.sql"), sql)?;
    if let Some(down) = down_sql {
        std::fs::write(migration_path.join("down.sql"), down)?;
    }

    Ok(migration_path)
}

/// `at` as a migration id (`YYYYMMDDHHMMSS`).
fn format_migration_id(at: time::OffsetDateTime) -> CliResult<String> {
    at.format(MIGRATION_ID_FORMAT)
        .map_err(|e| CliError::Migration(format!("cannot format the migration timestamp: {e}")))
}

/// Resolve the current database structure as a diff *source* schema.
///
/// Resolution order per the incremental-migrations design:
/// 1. Introspect the database (default when a `DATABASE_URL` resolves and the
///    provider is supported) and map the result to a `prax_schema::Schema`.
/// 2. When no database URL is configured, or the database is unreachable, or
///    the provider does not support introspection yet, return `None` — the
///    differ then emits full-creation DDL, preserving the greenfield
///    `init` → first `migrate dev` flow.
///
/// The database itself (via introspection) — not the `_prax_migrations`
/// history — is the source of truth for structure, so a database migrated by
/// a foreign runner (empty/absent prax history) still diffs off its real
/// structure.
///
/// The TimescaleDB catalog is read only when `target` opts in
/// ([`prax_migrate::timescale::opts_into_timescale`]).
async fn resolve_source_schema(
    config: &Config,
    target: &prax_schema::ast::Schema,
) -> CliResult<Option<DiffSource>> {
    // No URL configured at all → greenfield source. A `[database] url`
    // referencing an unset variable is a configuration error instead.
    let Some(database_url) = configured_database_url(config)? else {
        output::list_item("No database URL configured; treating as a new database.");
        return Ok(None);
    };

    let declared: std::collections::HashSet<String> = target
        .models
        .values()
        .map(|m| m.table_name().to_string())
        .collect();
    let Some(mut source) = introspect_source_schema(
        config,
        &database_url,
        prax_migrate::timescale::opts_into_timescale(target),
        &declared,
    )
    .await?
    else {
        return Ok(None);
    };

    // Compare the schema's SQL expressions in PostgreSQL's form: rendered
    // through the database in one round trip (rolled back). Offline, or if
    // that fails, they are compared as written.
    // Views read the tables as the migration leaves them (the columns it
    // adds), so a `SELECT *` expands as it will.
    let requests = prax_migrate::canonical_requests(&source.schema, target);
    if !requests.is_empty() {
        let changes = prax_migrate::table_changes(&source.schema, target);
        match crate::commands::introspect::canonicalize_postgres_with(
            &config.database.provider,
            &database_url,
            &migrate_schema(config),
            &requests,
            &changes,
        )
        .await
        {
            Ok(forms) => source.canonical = forms,
            // Said only when the comparison could change the diff (not
            // for views no change could reach, as without the TEMP
            // privilege the batch fails on every run).
            Err(e)
                if prax_migrate::canonical_comparison_needed(
                    &source.schema,
                    &requests,
                    &changes,
                    source.view_dependencies.as_deref(),
                ) =>
            {
                output::warn(&format!(
                    "Could not read PostgreSQL's form of the schema's SQL expressions ({e}); \
                     comparing them as written."
                ));
            }
            Err(_) => {}
        }
    }
    Ok(Some(source))
}

/// `source` with the extensions the migration files in `dir` create
/// ([`prax_migrate::extensions_created_by`] over every SQL step), for
/// PostgreSQL: the files, not the database, decide which declared
/// extensions a new migration creates, so a database built from them alone
/// (a fresh one, or one `migrate reset` emptied) has every extension.
async fn with_migrated_extensions(
    source: Option<DiffSource>,
    config: &Config,
    dir: &Path,
) -> CliResult<Option<DiffSource>> {
    let Some(mut source) = source else {
        return Ok(None);
    };
    if is_postgres_provider(&config.database.provider) {
        source.migrated_extensions = Some(migrated_extensions(dir).await?);
    }
    Ok(Some(source))
}

/// The extensions the SQL steps of the migrations in `dir` create.
async fn migrated_extensions(dir: &Path) -> CliResult<Vec<String>> {
    let files = prax_migrate::MigrationFileManager::new(dir)
        .list_migrations()
        .await
        .map_err(cli_migrate_error)?;
    let mut names = Vec::new();
    for file in &files {
        for step in &file.steps {
            if let prax_migrate::MigrationStep::Sql { sql, .. } = step {
                names.extend(prax_migrate::extensions_created_by(sql));
            }
        }
    }
    Ok(names)
}

/// The introspected diff source: the database structure plus, for Postgres,
/// the installed extensions and (when the target opts in) the TimescaleDB
/// catalog.
///
/// Public only so the live integration suite can drive
/// [`generate_migration_sql`]; not a stable API.
#[doc(hidden)]
pub struct DiffSource {
    /// Database structure mapped to a Prax schema.
    pub schema: prax_schema::ast::Schema,
    /// Postgres extension and TimescaleDB state (`None` for other providers).
    pub catalog: Option<crate::commands::introspect::PostgresCatalog>,
    /// PostgreSQL's form of the target's SQL expressions (`None` when not
    /// read: they are compared as written).
    pub canonical: Option<prax_migrate::CanonicalForms>,
    /// The extensions the project's migration files create (`None` when
    /// not read: the installed ones count instead). When read, every
    /// declared extension none of them creates is written into the new
    /// migration, installed or not.
    pub migrated_extensions: Option<Vec<String>>,
    /// What the database's views read (PostgreSQL; `None` when not read):
    /// a change reaching a view recreates it (see
    /// [`prax_migrate::SchemaDiffer::with_view_dependencies`]).
    pub view_dependencies: Option<Vec<prax_migrate::ViewDependency>>,
    /// The database's definitions of its views (PostgreSQL; `None` when not
    /// read): a view's drift is decided on them (see
    /// [`prax_migrate::SchemaDiffer::with_view_definitions`]).
    pub view_definitions: Option<Vec<prax_migrate::ViewDefinition>>,
}

impl From<prax_schema::ast::Schema> for DiffSource {
    fn from(schema: prax_schema::ast::Schema) -> Self {
        Self {
            schema,
            catalog: None,
            canonical: None,
            migrated_extensions: None,
            view_dependencies: None,
            view_definitions: None,
        }
    }
}

/// Introspect `database_url` and map the result to a diff-source schema.
///
/// Dispatches to the backend matching the configured provider (PostgreSQL,
/// MySQL, SQLite, MSSQL), each behind its cargo feature. For Postgres the
/// installed extensions are always read, the TimescaleDB catalog only when
/// `with_timescale` is set.
///
/// Error handling splits two cases so `migrate dev` is both safe and honest:
/// - **Unreachable database** ([`CliError::Unreachable`]) or a provider whose
///   introspection feature was not compiled in → treated as "no source"
///   (greenfield, with a warning), so first-time creation still works offline.
/// - **Reachable but the introspection query/permission failed**
///   ([`CliError::Database`] and anything else) → propagated as a hard error,
///   rather than silently emitting full-creation DDL against a populated
///   database.
async fn introspect_source_schema(
    config: &Config,
    database_url: &str,
    with_timescale: bool,
    declared: &std::collections::HashSet<String>,
) -> CliResult<Option<DiffSource>> {
    use crate::commands::introspect::introspect_database_with_catalog;
    use crate::commands::schema_from_db::{postgres_schema_declaring, schema_from_database};

    let mut options = dev_introspection_options(config, database_url);
    options.declared_tables = declared.clone();

    match introspect_database_with_catalog(
        &config.database.provider,
        database_url,
        &options,
        with_timescale,
    )
    .await
    {
        Ok((db_schema, catalog)) => {
            let introspection = dev_introspection_config(config);
            let mut result = if is_postgres_provider(&config.database.provider) {
                postgres_schema_declaring(&db_schema, introspection, declared)?
            } else {
                schema_from_database(&db_schema, introspection)?
            };
            let (view_dependencies, view_definitions) =
                if is_postgres_provider(&config.database.provider) {
                    add_database_views(&mut result.schema, &db_schema)?;
                    (
                        Some(database_view_dependencies(&db_schema.views)),
                        Some(database_view_definitions(&db_schema.views)),
                    )
                } else {
                    (None, None)
                };
            for warning in &result.warnings {
                output::warn(warning);
            }
            Ok(Some(DiffSource {
                schema: result.schema,
                catalog,
                canonical: None,
                migrated_extensions: None,
                view_dependencies,
                view_definitions,
            }))
        }
        // Only "no database reachable", or a backend whose introspection
        // feature is not compiled in, falls back to greenfield. A reachable
        // database whose query/permission failed is a real error.
        Err(CliError::Unreachable(msg)) => {
            output::warn(&format!(
                "Could not connect to the database ({msg}); treating as a new database. \
                 Generated SQL will be full-creation DDL."
            ));
            Ok(None)
        }
        Err(CliError::FeatureUnavailable(msg)) => {
            output::list_item(&format!("{msg} Using an empty source (full-creation DDL)."));
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// What `migrate dev` introspects as its diff source.
///
/// The schema or database is scoped where the provider needs it:
/// - PostgreSQL: `[migrate].schema` (see [`migrate_schema`]; `public` by
///   default), the schema deploy keeps its event log in.
/// - MySQL: `information_schema` spans every database on the server, so
///   without a `table_schema` filter the diff source would pull in unrelated
///   schemas; the database name comes from the connection URL.
fn dev_introspection_options(
    config: &Config,
    database_url: &str,
) -> crate::commands::introspect::IntrospectionOptions {
    let mut options = crate::commands::introspect::IntrospectionOptions::default();
    if is_mysql(&config.database.provider) {
        options.schema = mysql_database_from_url(database_url);
    } else if is_postgres_provider(&config.database.provider) {
        options.schema = Some(migrate_schema(config));
        // The views, so a view the schema no longer declares is dropped
        // and one it declares unchanged is left alone.
        options.include_views = true;
        options.include_materialized_views = true;
    }
    options
}

/// Add the database's views to `schema` (the diff source), by their
/// database name, with their definition as `@@sql`: what prax recorded
/// when it created the view (its SQL as written), else PostgreSQL's; and a
/// materialized view's indexes as `@@index`/`@@unique`.
fn add_database_views(
    schema: &mut prax_schema::ast::Schema,
    db: &prax_query::introspection::DatabaseSchema,
) -> CliResult<()> {
    for info in &db.views {
        schema.add_view(crate::commands::schema_from_db::view_from_database(
            db, info, &info.name, false,
        )?);
    }
    Ok(())
}

/// The database's definitions of its `views`, as the differ takes them.
fn database_view_definitions(
    views: &[prax_query::introspection::ViewInfo],
) -> Vec<prax_migrate::ViewDefinition> {
    views
        .iter()
        .filter_map(|view| {
            Some(prax_migrate::ViewDefinition {
                view: view.name.clone(),
                viewdef: view.viewdef.clone()?,
            })
        })
        .collect()
}

/// What the database's `views` read, as the differ takes it.
fn database_view_dependencies(
    views: &[prax_query::introspection::ViewInfo],
) -> Vec<prax_migrate::ViewDependency> {
    views
        .iter()
        .flat_map(|view| {
            view.dependencies
                .iter()
                .map(|dep| prax_migrate::ViewDependency {
                    view: view.name.clone(),
                    relation: dep.relation.clone(),
                    column: dep.column.clone(),
                })
        })
        .collect()
}

/// Which introspected tables `migrate dev` diffs against: everything but
/// migration tracking tables, including the table `[migrate.adopt]` renames
/// a legacy tracking table to (`rename_to`) and the backup the V1 upgrade
/// renames a V1 table to (`<table>_v1_backup`, for the event log's table and
/// a configured `legacy_table`), so `dev` never proposes to drop them.
pub(crate) fn dev_introspection_config(config: &Config) -> prax_migrate::IntrospectionConfig {
    let mut introspection =
        prax_migrate::IntrospectionConfig::default().database_schema(migrate_schema(config));
    if let Some(adopt) = config.migrate.adopt.as_ref() {
        if let Some(rename_to) = adopt.rename_to.as_ref() {
            introspection = introspection.exclude_table(rename_to.clone());
        }
        introspection =
            introspection.exclude_table(prax_migrate::v1_backup_table(&adopt.legacy_table));
    }
    introspection
}

/// Whether the provider string denotes MySQL/MariaDB.
fn is_mysql(provider: &str) -> bool {
    matches!(provider.to_lowercase().as_str(), "mysql" | "mariadb")
}

/// Extract the database name from a MySQL connection URL
/// (`mysql://user:pass@host:port/DBNAME?params`). Returns `None` when no
/// path segment is present.
///
/// Credentials are stripped first (split at the last `@`) so a userinfo
/// component containing a `/` does not get mistaken for the path separator.
fn mysql_database_from_url(url: &str) -> Option<String> {
    let after_scheme = url.split("://").nth(1)?;
    // Drop the `user:pass@` userinfo so its characters can't be read as the
    // path. The host/port/path remainder is everything after the last `@`.
    let host_and_path = match after_scheme.rsplit_once('@') {
        Some((_userinfo, rest)) => rest,
        None => after_scheme,
    };
    let after_authority = host_and_path.split_once('/')?.1;
    let db = after_authority
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_matches('/');
    if db.is_empty() {
        None
    } else {
        Some(db.to_string())
    }
}

/// Map a datasource provider string to a migration `SqlBackend`.
///
/// The provider table is kept in sync with
/// [`crate::commands::introspect::get_database_type`]: every provider that can
/// be a diff *source* (introspected) must also render *target* SQL here.
/// DuckDB is intentionally absent from both — it has no introspector yet — so
/// `migrate dev` against DuckDB fails cleanly rather than diffing against an
/// empty source.
pub(crate) fn sql_backend_for_provider(provider: &str) -> CliResult<prax_migrate::SqlBackend> {
    use prax_migrate::SqlBackend;
    match provider.to_lowercase().as_str() {
        "postgresql" | "postgres" | "pg" => Ok(SqlBackend::Postgres),
        "mysql" | "mariadb" => Ok(SqlBackend::MySql),
        "sqlite" | "sqlite3" => Ok(SqlBackend::Sqlite),
        "mssql" | "sqlserver" | "sql_server" => Ok(SqlBackend::Mssql),
        other => Err(CliError::Config(format!(
            "Unsupported database provider for migration generation: '{}'",
            other
        ))),
    }
}

/// The outcome of [`generate_migration_sql`].
///
/// Public only so the live integration suite can drive
/// [`generate_migration_sql`]; not a stable API.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct GeneratedMigration {
    /// Header, `-- WARNING:` lines, `-- SKIPPED` lines, then the `up` SQL.
    pub sql: String,
    /// Whether `up` contains any statement.
    pub has_statements: bool,
    /// The `down` SQL (with a header), or `None` when there is none: no
    /// statements, or [`irreversible`](Self::irreversible) is not empty.
    pub down_sql: Option<String>,
    /// The `up` statements with no safe inverse; when any is listed no
    /// `down.sql` is written and `migrate rollback` refuses the migration.
    pub irreversible: Vec<String>,
    /// Notes for changes skipped for lacking `--allow-destructive`.
    pub skipped: Vec<String>,
    /// Warnings raised while generating the migration.
    pub warnings: Vec<String>,
    /// PostgreSQL: when the migration adds enum values and does more, the
    /// `ADD VALUE`s as a migration of their own, applied and committed
    /// before this one, since PostgreSQL refuses a value used in the
    /// transaction that added it (55P04). [`sql`](Self::sql),
    /// [`down_sql`](Self::down_sql) and [`irreversible`](Self::irreversible)
    /// then describe the rest. `None` when one migration will do.
    pub enum_values_first: Option<EnumValuesMigration>,
}

/// The enum values a migration adds, as a migration of their own, applied
/// (and committed) before the statements that may use them (a default, an
/// index predicate).
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct EnumValuesMigration {
    /// Its text: a header, then the `ALTER TYPE ... ADD VALUE` statements.
    pub sql: String,
    /// Its statements with no inverse: every `ADD VALUE` (PostgreSQL
    /// cannot drop an enum label), so it has no `down.sql`.
    pub irreversible: Vec<String>,
}

/// The header of an [`EnumValuesMigration`].
const ENUM_VALUES_HEADER: &str = "-- Migration generated by Prax: enum values added.\n\
-- Commit this before the next migration, which may use them: PostgreSQL refuses a new enum\n\
-- value in the transaction that added it (55P04). Run it as a transaction of its own.\n";

impl GeneratedMigration {
    /// The migration text to write or print, or `None` when `up` holds no
    /// statement (the text would only be comments).
    #[must_use]
    pub fn statements_sql(&self) -> Option<&str> {
        self.has_statements.then_some(self.sql.as_str())
    }
}

/// Print every warning and skipped change, then, when changes were skipped,
/// how many and how to include them. The notes were made one-line-safe when the
/// migration was generated.
fn print_notes(generated: &GeneratedMigration) {
    for warning in &generated.warnings {
        output::warn(warning);
    }
    for note in &generated.skipped {
        output::warn(note);
    }
    if !generated.skipped.is_empty() {
        output::warn(&skipped_summary(generated.skipped.len()));
    }
    if let Some(warning) = irreversible_warning(&generated.irreversible) {
        output::warn(&warning);
    }
}

/// A list relation field no column or table backs.
#[derive(Debug, PartialEq, Eq)]
enum UnbackedRelation {
    /// `a` and `b` (`Model.field`) are lists of each other: an implicit
    /// many-to-many relation, which needs a join table.
    ManyToMany { a: String, b: String },
    /// `field` lists `target`, which has no field pointing back.
    NoBackPointer { field: String, target: String },
}

/// List relation fields with no foreign key behind them: implicit
/// many-to-many relations (`Post.tags Tag[]` / `Tag.posts Post[]`) and lists
/// whose target has no field pointing back. prax does not support these yet:
/// the migration generator creates no join table for them and the generated
/// client cannot load or write them.
fn unbacked_list_relations(schema: &prax_schema::Schema) -> Vec<UnbackedRelation> {
    use prax_schema::ast::FieldType;

    let relation_name =
        |field: &prax_schema::ast::Field| field.extract_attributes().relation.and_then(|r| r.name);
    // The fields of `target` of type `owner` matching `field`'s relation
    // name (any, when it has none): (field name, is a list).
    let pointers_back = |field: &prax_schema::ast::Field, owner: &str, target: &str| {
        let name = relation_name(field);
        let mut found = Vec::new();
        if let Some(model) = schema.models.get(target) {
            for other in model.fields.values() {
                let FieldType::Model(ref t) = other.field_type else {
                    continue;
                };
                if t.as_str() != owner || std::ptr::eq(other, field) {
                    continue;
                }
                if name.is_some() && relation_name(other) != name {
                    continue;
                }
                found.push((other.name().to_string(), other.is_list()));
            }
        }
        found
    };

    let mut result = Vec::new();
    for model in schema.models.values() {
        for field in model.fields.values() {
            let FieldType::Model(ref target) = field.field_type else {
                continue;
            };
            if !field.is_list() || !schema.models.contains_key(target.as_str()) {
                continue;
            }
            let back = pointers_back(field, model.name(), target.as_str());
            if back.iter().any(|(_, is_list)| !is_list) {
                continue;
            }
            let here = format!("{}.{}", model.name(), field.name());
            match back.first() {
                Some((other, _)) => {
                    let there = format!("{target}.{other}");
                    // Report each pair once, from its first side.
                    if here < there {
                        result.push(UnbackedRelation::ManyToMany { a: here, b: there });
                    }
                }
                None => {
                    result.push(UnbackedRelation::NoBackPointer {
                        field: here,
                        target: target.to_string(),
                    });
                }
            }
        }
    }
    result
}

/// The `migrate dev` warning for an [`UnbackedRelation`].
fn unbacked_relation_warning(relation: &UnbackedRelation) -> String {
    match relation {
        UnbackedRelation::ManyToMany { a, b } => {
            let model_a = a.split('.').next().unwrap_or(a);
            let model_b = b.split('.').next().unwrap_or(b);
            let key_a = format!("{}Id", lower_first(model_a));
            let key_b = format!("{}Id", lower_first(model_b));
            format!(
                "{a} and {b} form an implicit many-to-many relation, which prax does not \
                 support yet: no join table is created for it and the generated client cannot \
                 load or write it. Model it with an explicit join model instead, e.g.\n\n\
                 model {model_a}{model_b} {{\n    \
                 {pa} {model_a} @relation(fields: [{key_a}], references: [id])\n    \
                 {key_a} Int\n    \
                 {pb} {model_b} @relation(fields: [{key_b}], references: [id])\n    \
                 {key_b} Int\n\n    \
                 @@id([{key_a}, {key_b}])\n}}\n\n\
                 with {a} and {b} listing {model_a}{model_b}[] (adjust the key types to match).",
                pa = lower_first(model_a),
                pb = lower_first(model_b),
            )
        }
        UnbackedRelation::NoBackPointer { field, target } => format!(
            "{field} lists {target}, but {target} has no field pointing back with a foreign \
             key (@relation(fields: [...], references: [...])), so no column backs the \
             relation and the generated client cannot load it. Add the back-pointer to {target}."
        ),
    }
}

/// `s` with its first character lower-cased.
fn lower_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The `migrate dev` error when every change it found needs
/// `--allow-destructive`, so it created nothing.
fn dev_skipped_error(skipped: usize) -> String {
    let verb = if skipped == 1 { "needs" } else { "need" };
    format!(
        "the database does not match the schema: {} {verb} --allow-destructive, so no \
         migration was created",
        output::count(skipped, "change", "changes")
    )
}

/// How many changes were skipped for lacking `--allow-destructive`.
fn skipped_summary(n: usize) -> String {
    let pronoun = if n == 1 { "it" } else { "them" };
    format!(
        "{} skipped — re-run with --allow-destructive to include {pronoun}.",
        output::count(n, "change", "changes")
    )
}

/// The warning for a migration with no down migration because some of its
/// statements cannot be undone, naming them; `None` when all can be.
fn irreversible_warning(irreversible: &[String]) -> Option<String> {
    if irreversible.is_empty() {
        return None;
    }
    Some(format!(
        "No down.sql written: {} cannot be undone, so `prax migrate rollback` will refuse \
         this migration: {}",
        if irreversible.len() == 1 {
            "this statement".to_string()
        } else {
            format!("these {} statements", irreversible.len())
        },
        irreversible.join("; ")
    ))
}

/// Explain an empty migration: print any warnings and skipped changes, then
/// either the "No changes" message or the "does not match" message.
fn report_no_statements(generated: &GeneratedMigration, tail: &str) {
    print_notes(generated);
    if generated.skipped.is_empty() {
        success(&format!(
            "No changes: the database already matches the schema. {tail}"
        ));
    } else {
        output::warn(&format!("The database does not match the schema. {tail}"));
    }
}

/// Append one `-- {prefix}{line}` comment per entry of `lines`. Entries must
/// already be one-line-safe ([`comment_safe`]): a raw newline would otherwise
/// end the comment and turn the rest of a database-sourced name into
/// executable SQL.
fn push_comment_lines(out: &mut String, prefix: &str, lines: &[String]) {
    for line in lines {
        out.push_str("-- ");
        out.push_str(prefix);
        out.push_str(line);
        out.push('\n');
    }
}

/// Make each note safe to embed in a single-line `--` comment (and to print),
/// since database-sourced names in it can contain newlines.
fn one_line_safe(notes: Vec<String>) -> Vec<String> {
    notes.iter().map(|note| comment_safe(note)).collect()
}

/// Diff the desired `schema` (target) against an optional introspected
/// `source`, render the resulting `SchemaDiff` through the provider's dialect
/// generator, and return a [`GeneratedMigration`]: the migration text (header,
/// warnings, skipped notes, then the `up` SQL), whether it has statements, and
/// the skipped notes and warnings for reporting.
///
/// When `allow_destructive` is false (the default), drops (tables, columns,
/// enums, enum-value removals; not indexes or foreign keys, which hold no
/// data) and gated TimescaleDB
/// changes are stripped from the diff before generation so a stale schema
/// never silently destroys data. The source's TimescaleDB catalog is handed to
/// the differ, which ignores it unless `schema` opts in.
///
/// Public only so the live integration suite can drive the real CLI path;
/// not a stable API.
///
/// # Errors
///
/// Returns [`CliError::Config`] for a provider with no SQL backend,
/// [`CliError::Validation`] when two index names clash or a relation
/// references no unique key, and [`CliError::Migration`] when `schema` opts into TimescaleDB but the
/// installed extension is older than
/// [`prax_migrate::timescale::TIMESCALE_MIN_VERSION`], or when the diff fails.
#[doc(hidden)]
pub fn generate_migration_sql(
    schema: &prax_schema::ast::Schema,
    source: Option<DiffSource>,
    config: &Config,
    allow_destructive: bool,
) -> CliResult<GeneratedMigration> {
    use prax_migrate::{SchemaDiffer, SqlDialect};

    let backend = sql_backend_for_provider(&config.database.provider)?;

    // Problems with the schema itself (clashing names, a relation
    // referencing no unique key) are schema errors, as `prax validate`
    // reports them, not migration errors.
    let mut problems = prax_migrate::name_conflicts(schema, Some(backend));
    problems.extend(prax_migrate::relation_reference_problems(schema));
    problems.extend(prax_migrate::identifier_length_problems(schema));
    if !problems.is_empty() {
        return Err(CliError::Validation(problems.join("; ")));
    }

    // The differ owns the TimescaleDB opt-in and minimum-version policy, so
    // pass it whatever the source carries.
    let mut differ = SchemaDiffer::new(schema.clone()).with_backend(backend);
    // Kept to hold back what depends on a drop `strip_destructive` holds
    // back.
    let source_schema = source.as_ref().map(|src| src.schema.clone());
    if let Some(src) = source {
        differ = differ.with_source(src.schema);
        if let Some(forms) = src.canonical {
            differ = differ.with_canonical_forms(forms);
        }
        if let Some(names) = src.migrated_extensions {
            differ = differ.with_migrated_extensions(names);
        }
        if let Some(dependencies) = src.view_dependencies {
            differ = differ.with_view_dependencies(dependencies);
        }
        if let Some(definitions) = src.view_definitions {
            differ = differ.with_view_definitions(definitions);
        }
        if let Some(catalog) = src.catalog {
            differ = differ.with_installed_extensions(catalog.extensions);
            if let Some(ts) = catalog.timescale {
                differ = differ.with_timescale_catalog(ts);
            }
        }
    }

    let mut diff = differ
        .diff()
        .map_err(|e| CliError::Migration(format!("Failed to diff schema against database: {e}")))?;

    // Database-sourced names reach the notes; make them one-line-safe once.
    let skipped = if allow_destructive {
        Vec::new()
    } else {
        one_line_safe(strip_destructive(
            &mut diff,
            source_schema.as_ref(),
            Some(schema),
        ))
    };

    if backend == prax_migrate::SqlBackend::Sqlite {
        prax_migrate::check_sqlite_column_drops(&diff)
            .map_err(|e| CliError::Migration(e.to_string()))?;
    }

    let migration = SqlDialect::for_backend(backend).generate_migration(&diff);

    let mut out = String::from("-- Migration generated by Prax\n");
    if !skipped.is_empty() {
        let (count, verb) = match skipped.len() {
            1 => ("1 destructive statement".to_string(), "was"),
            n => (format!("{n} destructive statements"), "were"),
        };
        out.push_str(&format!(
            "-- Additive-only: {count} {verb} omitted (listed as SKIPPED below). Re-run \
             with --allow-destructive to include them.\n"
        ));
    }
    let mut warnings = prax_migrate::sequence_name_warnings(schema, Some(backend));
    warnings.extend(super::mysql_references::non_unique_reference_warnings(
        schema,
        Some(&config.database.provider),
    ));
    warnings.extend(prax_migrate::lost_index_order_warnings(&diff, schema));
    warnings.extend(prax_migrate::checks::dropped_check_warnings(&diff, schema));
    if backend == prax_migrate::SqlBackend::Mssql {
        warnings.extend(prax_migrate::mssql_key_column_warnings(&diff, schema));
    }
    warnings.extend(migration.warnings.iter().cloned());
    let warnings = one_line_safe(warnings);
    let irreversible = one_line_safe(migration.irreversible.clone());
    push_comment_lines(&mut out, "WARNING: ", &warnings);
    push_comment_lines(&mut out, "SKIPPED (needs --allow-destructive): ", &skipped);
    // Enum values added and used: the values are a migration of their own,
    // and this one is the rest.
    let (migration, irreversible, enum_values_first) = match split_enum_values(backend, &diff) {
        Some((values, rest)) => {
            let rest_irreversible = one_line_safe(rest.irreversible.clone());
            let values = EnumValuesMigration {
                sql: format!("{ENUM_VALUES_HEADER}\n{}\n", values.up.trim_end()),
                irreversible: one_line_safe(values.irreversible),
            };
            (rest, rest_irreversible, Some(values))
        }
        None => (migration, irreversible, None),
    };
    push_comment_lines(&mut out, "IRREVERSIBLE (no down.sql): ", &irreversible);
    out.push('\n');
    let up = migration.up.trim_end();
    out.push_str(up);
    if !up.is_empty() {
        out.push('\n');
    }

    // The generator leaves `down` empty when anything is irreversible; check
    // both so a partial down can never be written.
    let down = migration.down.trim_end();
    let down_sql = (!down.is_empty() && irreversible.is_empty())
        .then(|| format!("-- Down migration generated by Prax\n\n{down}\n"));

    Ok(GeneratedMigration {
        sql: out,
        has_statements: !up.is_empty(),
        down_sql,
        irreversible,
        skipped,
        warnings,
        enum_values_first,
    })
}

/// A PostgreSQL migration that adds enum values and does more, as two
/// migrations: the `ADD VALUE`s, then the rest (with its own down). `None`
/// otherwise. PostgreSQL refuses a new enum value used in the transaction
/// that added it (55P04), and every migration commits on its own, so the
/// values are committed before anything uses them.
fn split_enum_values(
    backend: prax_migrate::SqlBackend,
    diff: &prax_migrate::SchemaDiff,
) -> Option<(prax_migrate::MigrationSql, prax_migrate::MigrationSql)> {
    use prax_migrate::{EnumAlterDiff, SchemaDiff, SqlBackend, SqlDialect};

    if backend != SqlBackend::Postgres {
        return None;
    }
    let added: Vec<EnumAlterDiff> = diff
        .alter_enums
        .iter()
        .filter(|a| !a.add_values.is_empty())
        .map(|a| EnumAlterDiff {
            name: a.name.clone(),
            add_values: a.add_values.clone(),
            ..Default::default()
        })
        .collect();
    if added.is_empty() {
        return None;
    }
    let mut rest = diff.clone();
    for alter in &mut rest.alter_enums {
        alter.add_values.clear();
    }
    rest.alter_enums
        .retain(|a| !a.rename_values.is_empty() || !a.remove_values.is_empty());
    let dialect = SqlDialect::for_backend(backend);
    let rest = dialect.generate_migration(&rest);
    if rest.up.trim().is_empty() {
        return None;
    }
    let values = dialect.generate_migration(&SchemaDiff {
        alter_enums: added,
        ..Default::default()
    });
    Some((values, rest))
}

/// Remove every destructive operation from a `SchemaDiff` in place, leaving
/// only additive/altering changes. Column *type/nullability/default* alters
/// are kept (they are not drops); dropped columns, tables, enums, enum values,
/// extensions, procedures, and triggers are removed, followed by gated
/// TimescaleDB changes. Returns one note per removed item.
///
/// Index (and UNIQUE constraint) and foreign key drops are **kept**: they
/// hold no data of their own, and the down migration recreates them from
/// the database's definition.
///
/// Whatever depends on something held back is held back with it, so the
/// migration never fails on a dependency it leaves in place: a table kept
/// keeps its foreign keys (read from `source`, the database's schema), so a
/// unique index one of them references is not dropped either, nor a
/// primary key one of them references changed. A view kept (not dropped)
/// keeps what it reads (by the database's view dependencies): a view
/// recreated that it reads is not, nor does a column it reads change type.
///
/// `alter_views` is intentionally **kept**: a view alter recreates the view
/// (drop + create), but views hold no data, so recreation is non-destructive
/// and safe under the additive-only default.
///
/// A note on an index says how `target`, the schema, declares it.
fn strip_destructive(
    diff: &mut prax_migrate::SchemaDiff,
    source: Option<&prax_schema::ast::Schema>,
    target: Option<&prax_schema::ast::Schema>,
) -> Vec<String> {
    let mut notes = Vec::new();

    let kept_tables = std::mem::take(&mut diff.drop_models);
    for name in &kept_tables {
        notes.push(format!("Drop table \"{name}\""));
    }
    // The foreign keys of the tables kept: (referenced table, sorted
    // referenced columns) -> (foreign key, its table).
    let mut kept_foreign_keys: Vec<(String, Vec<String>, String, String)> = Vec::new();
    if let Some(source) = source {
        for model in source.models.values() {
            if !kept_tables.iter().any(|t| t == model.table_name()) {
                continue;
            }
            for fk in prax_migrate::foreign_keys_of(model, source) {
                let mut columns = fk.referenced_columns.clone();
                columns.sort();
                kept_foreign_keys.push((
                    fk.referenced_table,
                    columns,
                    fk.constraint_name,
                    model.table_name().to_string(),
                ));
            }
        }
    }
    let referenced_by_kept = |index: &prax_migrate::IndexDiff| {
        if !index.unique || index.predicate.is_some() {
            return None;
        }
        let mut columns = index.columns.clone();
        columns.sort();
        kept_foreign_keys
            .iter()
            .find(|(table, referenced, _, _)| *table == index.table_name && *referenced == columns)
            .map(|(_, _, fk, table)| (fk.clone(), table.clone()))
    };
    let hold_back = |indexes: &mut Vec<prax_migrate::IndexDiff>, notes: &mut Vec<String>| {
        indexes.retain(|index| match referenced_by_kept(index) {
            None => true,
            Some((fk, table)) => {
                notes.push(format!(
                    "Drop unique index \"{}\" on table \"{}\" (foreign key \"{fk}\" of table \
                     \"{table}\", which is kept, references it)",
                    index.name, index.table_name
                ));
                false
            }
        });
    };
    hold_back(&mut diff.drop_indexes, &mut notes);
    for alter in &mut diff.alter_models {
        hold_back(&mut alter.drop_indexes, &mut notes);
    }
    // Nor can a primary key one of them references change. The new key's
    // columns this migration adds are held back with it (and the indexes
    // and foreign keys on them), so no half of the change is applied.
    let mut held_columns: Vec<(String, String)> = Vec::new();
    for alter in &mut diff.alter_models {
        let Some(change) = alter.primary_key.as_ref().filter(|c| !c.is_rename()) else {
            continue;
        };
        let Some(old) = change.old.as_ref() else {
            continue;
        };
        let mut columns = old.columns.clone();
        columns.sort();
        let Some((_, _, fk, table)) = kept_foreign_keys
            .iter()
            .find(|(t, referenced, _, _)| *t == alter.table_name && *referenced == columns)
        else {
            continue;
        };
        notes.push(format!(
            "Change the primary key of table \"{}\" (foreign key \"{fk}\" of table \
             \"{table}\", which is kept, references it)",
            alter.table_name
        ));
        let new_columns: Vec<String> = change
            .new
            .as_ref()
            .map(|k| {
                k.columns
                    .iter()
                    .filter(|c| !old.columns.contains(c))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        alter.primary_key = None;
        let table_name = alter.table_name.clone();
        alter.add_fields.retain(|field| {
            if !new_columns.contains(&field.column_name) {
                return true;
            }
            notes.push(format!(
                "Add column \"{}\" to table \"{table_name}\" (a column of the primary key \
                 change held back)",
                field.column_name
            ));
            held_columns.push((table_name.clone(), field.column_name.clone()));
            false
        });
        alter
            .comments
            .retain(|c| c.column.as_ref().is_none_or(|c| !new_columns.contains(c)));
    }
    let held = |table: &str, columns: &[String]| {
        columns
            .iter()
            .any(|c| held_columns.iter().any(|(t, h)| t == table && h == c))
    };
    if !held_columns.is_empty() {
        for alter in &mut diff.alter_models {
            let table = alter.table_name.clone();
            alter.add_indexes.retain(|index| {
                if !held(&table, &index.columns) {
                    return true;
                }
                notes.push(format!(
                    "Create index \"{}\" on table \"{table}\" (on a column held back)",
                    index.name
                ));
                false
            });
            alter.add_foreign_keys.retain(|fk| {
                if !held(&table, &fk.columns) && !held(&fk.referenced_table, &fk.referenced_columns)
                {
                    return true;
                }
                notes.push(format!(
                    "Add foreign key \"{}\" to table \"{table}\" (on a column held back)",
                    fk.constraint_name
                ));
                false
            });
        }
        for model in &mut diff.create_models {
            let table = model.table_name.clone();
            model.foreign_keys.retain(|fk| {
                if !held(&fk.referenced_table, &fk.referenced_columns) {
                    return true;
                }
                notes.push(format!(
                    "Add foreign key \"{}\" to table \"{table}\" (it references a column \
                     held back)",
                    fk.constraint_name
                ));
                false
            });
        }
    }
    for name in std::mem::take(&mut diff.drop_enums) {
        notes.push(format!("Drop enum \"{name}\""));
    }
    for name in std::mem::take(&mut diff.drop_sequences) {
        notes.push(format!("Drop sequence \"{name}\""));
    }
    let mut kept_views = std::mem::take(&mut diff.drop_views);
    for name in &kept_views {
        notes.push(format!("Drop view \"{name}\""));
    }
    // A materialized view recreated loses the indexes the schema does not
    // declare: kept as it is.
    let (recreated, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut diff.alter_views)
        .into_iter()
        .partition(|view| view.lost_indexes.is_empty());
    diff.alter_views = recreated;
    for view in kept {
        let names: Vec<String> = view
            .lost_indexes
            .iter()
            .map(|i| format!("\"{i}\""))
            .collect();
        notes.push(format!(
            "Recreate materialized view \"{}\" (it would lose {} {}, which the schema does \
             not declare)",
            view.view_name,
            if names.len() == 1 { "index" } else { "indexes" },
            names.join(", ")
        ));
        kept_views.push(view.view_name.clone());
        view.keep(diff);
    }
    hold_back_under_kept_views(diff, kept_views, &mut notes);
    // A materialized view's index the schema does not declare (made by
    // hand, or no longer declared) is kept, as a table is; one it declares
    // changed is created again, so it goes ahead.
    let created = diff.create_indexes.clone();
    diff.drop_view_indexes.retain(|index| {
        if created
            .iter()
            .any(|c| c.name == index.name && c.table_name == index.table_name)
        {
            return true;
        }
        let keep = target
            .and_then(|target| prax_migrate::view_index_declaration(index, target))
            .map(|keep| format!("; to keep it, {keep}"))
            .unwrap_or_default();
        notes.push(format!(
            "Drop index \"{}\" of materialized view \"{}\" (the schema does not declare it{keep})",
            index.name, index.table_name
        ));
        false
    });
    for name in std::mem::take(&mut diff.drop_extensions) {
        notes.push(format!("Drop extension \"{name}\""));
    }

    for alter in &mut diff.alter_models {
        // A column kept keeps its own UNIQUE constraint.
        let kept = &alter.drop_fields;
        alter.drop_indexes.retain(|index| {
            !(index.constraint
                && matches!(index.columns.as_slice(), [column] if kept.contains(column)))
        });
        alter.recreate_fields.retain(|field| {
            if field.old.generated.is_some() {
                return true;
            }
            notes.push(format!(
                "Replace column \"{}\" of table \"{}\" with a generated one (its values are lost)",
                field.old.column_name, alter.table_name
            ));
            false
        });
        for column in std::mem::take(&mut alter.drop_fields) {
            notes.push(format!(
                "Drop column \"{column}\" from table \"{}\"",
                alter.table_name
            ));
        }
    }
    // Nor can what a generated column reads change type while it is there:
    // one dropped or rebuilt with it, and held back above.
    for alter in &mut diff.alter_models {
        let mut models = source.iter().flat_map(|s| s.models.values());
        let Some(model) = models.find(|m| m.table_name() == alter.table_name) else {
            continue;
        };
        let column_of = |field: &prax_schema::ast::Field| {
            let map = field.get_attribute("map").and_then(|a| a.first_arg());
            let map = map.and_then(|v| v.as_string());
            map.unwrap_or_else(|| field.name()).to_string()
        };
        let kept: Vec<(String, String)> = (model.fields.values())
            .filter_map(|f| Some((column_of(f), model.generated(f)?.expression)))
            .filter(|(column, _)| {
                !alter.drop_expressions.contains(column)
                    && !(alter.recreate_fields.iter()).any(|f| f.old.column_name == *column)
            })
            .collect();
        let table = alter.table_name.clone();
        alter.alter_fields.retain(|field| {
            let column = std::collections::HashSet::from([field.column_name.as_str()]);
            let reader = kept
                .iter()
                .find(|(_, sql)| field.new_type.is_some() && prax_migrate::mentions(sql, &column));
            let Some((reader, _)) = reader else {
                return true;
            };
            notes.push(format!(
                "Change the type of column \"{}\" of table \"{table}\" (generated column \
                 \"{reader}\", which is kept, reads it)",
                field.column_name
            ));
            false
        });
        // Nor is there a reason to rebuild what only that change would.
        let retyped = alter.alter_fields.iter().filter(|f| f.new_type.is_some());
        let retyped: Vec<String> = retyped.map(|f| f.column_name.clone()).collect();
        alter
            .recreate_fields
            .retain(|f| f.only_for.is_empty() || f.only_for.iter().any(|c| retyped.contains(c)));
    }
    // An alter that now carries no changes would still be harmless (the
    // generator emits nothing for it), but drop the empties for a clean diff.
    diff.alter_models.retain(|a| !a.is_empty());

    for alter in &mut diff.alter_enums {
        for value in std::mem::take(&mut alter.remove_values) {
            notes.push(format!(
                "Remove value \"{value}\" from enum \"{}\"",
                alter.name
            ));
        }
    }
    diff.alter_enums
        .retain(|a| !a.add_values.is_empty() || !a.rename_values.is_empty());

    // Procedure and trigger drops are destructive too. The differ carries them
    // on `SchemaDiff::procedures`; clear both channels and drop the whole
    // procedure diff if nothing additive/altering remains.
    if let Some(procs) = diff.procedures.as_mut() {
        for name in std::mem::take(&mut procs.drop) {
            notes.push(format!("Drop procedure \"{name}\""));
        }
        for name in std::mem::take(&mut procs.drop_triggers) {
            notes.push(format!("Drop trigger \"{name}\""));
        }
        if procs.is_empty() {
            diff.procedures = None;
        }
    }

    notes.extend(diff.strip_timescale_gated());
    hold_back_views_no_change_reaches(diff, &mut notes);
    notes
}

/// Hold back every view recreated only because changes reach it
/// ([`prax_migrate::ViewDiff::reached_by`]) when none of them is still
/// made (all held back): its definition is unchanged, so recreating it
/// would only rewrite it (and what was granted on it) on every `dev`. A
/// view reached through one held back follows it. One note each.
fn hold_back_views_no_change_reaches(diff: &mut prax_migrate::SchemaDiff, notes: &mut Vec<String>) {
    while let Some(i) = diff.alter_views.iter().position(|view| {
        !view.reached_by.is_empty() && !view.reached_by.iter().any(|r| r.is_made_by(diff))
    }) {
        let view = diff.alter_views.remove(i);
        notes.push(format!(
            "Recreate view \"{}\" (only changes held back reach it)",
            view.view_name
        ));
        view.keep(diff);
    }
}

/// Hold back what the views `kept` (not dropped) stand in the way of, by
/// what the database records them reading (`diff.view_dependencies`): a
/// view recreated that one of them reads (directly or through another view
/// held back) cannot be dropped under it, nor can a column it reads change
/// type. One note each.
fn hold_back_under_kept_views(
    diff: &mut prax_migrate::SchemaDiff,
    kept: Vec<String>,
    notes: &mut Vec<String>,
) {
    if kept.is_empty() || diff.view_dependencies.is_empty() {
        return;
    }
    let dependencies = diff.view_dependencies.clone();
    let mut kept: std::collections::HashSet<String> = kept.into_iter().collect();
    let reader_of = |kept: &std::collections::HashSet<String>, relation: &str| {
        dependencies
            .iter()
            .find(|d| kept.contains(&d.view) && d.relation == relation)
            .map(|d| d.view.clone())
    };
    while let Some((i, reader)) = diff
        .alter_views
        .iter()
        .enumerate()
        .find_map(|(i, v)| reader_of(&kept, &v.view_name).map(|r| (i, r)))
    {
        let view = diff.alter_views.remove(i);
        notes.push(format!(
            "Recreate view \"{}\" (view \"{reader}\", which is kept, reads it)",
            view.view_name
        ));
        kept.insert(view.view_name.clone());
        view.keep(diff);
    }
    for alter in &mut diff.alter_models {
        let table = alter.table_name.clone();
        // A view reading the table's whole row (no column recorded) reads
        // every column of it.
        let reader_of = |column: &str| {
            dependencies.iter().find(|d| {
                kept.contains(&d.view)
                    && d.relation == table
                    && d.column.as_deref().is_none_or(|c| c == column)
            })
        };
        alter.recreate_fields.retain(|field| {
            let Some(reader) = reader_of(&field.new.column_name) else {
                return true;
            };
            notes.push(format!(
                "Rebuild generated column \"{}\" of table \"{table}\" (view \"{}\", which is \
                 kept, reads it)",
                field.new.column_name, reader.view
            ));
            false
        });
        alter.alter_fields.retain(|field| {
            if field.new_type.is_none() {
                return true;
            }
            let Some(reader) = reader_of(&field.column_name) else {
                return true;
            };
            notes.push(format!(
                "Change the type of column \"{}\" of table \"{table}\" (view \"{}\", which \
                 is kept, reads it)",
                field.column_name, reader.view
            ));
            false
        });
    }
}

/// Apply a migration for a provider `PgMigrator` does not serve (MySQL,
/// SQLite, SQL Server). No executor is wired in for those, so this fails
/// honestly instead of reporting success for work that was not performed.
async fn apply_migration(migration_path: &Path, _config: &Config) -> CliResult<()> {
    let sql_path = migration_path.join("up.sql");

    if !sql_path.exists() {
        return Err(CliError::Migration(format!(
            "Migration file not found: {}",
            sql_path.display()
        )));
    }

    Err(CliError::Migration(format!(
        "Applying migration '{}' is not yet implemented for this database provider: \
         only PostgreSQL migrations can be applied by the CLI. The migration SQL is at \
         {}; apply it with an external tool for now.",
        migration_path.display(),
        sql_path.display()
    )))
}

#[cfg(test)]
mod tests {
    /// A partly applied migration with no directory on disk (so not
    /// pending) gets a row of its own, in id order.
    #[test]
    fn a_partly_applied_migration_without_a_directory_has_a_row() {
        let status = prax_migrate::MigrationStatus {
            applied: Vec::new(),
            pending: vec!["20260103000000".to_string()],
            total_applied: 0,
            total_pending: 1,
            modified: Vec::new(),
            missing: Vec::new(),
            directories: [(
                "20260103000000".to_string(),
                "20260103000000_three".to_string(),
            )]
            .into_iter()
            .collect(),
            pending_adoption: None,
            partly_applied: vec![prax_migrate::PartlyApplied {
                id: "20260102000000".to_string(),
                steps_applied: vec![0],
                total_steps: None,
            }],
        };
        let rows = super::status_rows(&status);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[0].0, "20260102000000");
        assert!(
            rows[0].1.contains(
                "◐ Partly applied (step 2 failed), but its migration directory is missing"
            ),
            "{rows:?}"
        );
        assert_eq!(rows[1].0, "20260103000000_three");
        // `dev` stops on it before generating anything.
        let message = super::partly_applied_without_directory_dev_error(&status).unwrap();
        assert!(
            message.contains(
                "Migration 20260102000000 is partly applied (step 2 failed), but its migration \
                 directory is missing; nothing was written"
            ) && !message.contains("20260103000000"),
            "{message}"
        );
        // One partly applied with its directory (pending) is deploy's to
        // finish.
        let on_disk = prax_migrate::MigrationStatus {
            pending: vec!["20260102000000".to_string()],
            ..status
        };
        assert_eq!(
            super::partly_applied_without_directory_dev_error(&on_disk),
            None
        );
    }

    /// Each migration is counted once: a partly applied one as partly
    /// applied (not also pending), with or without its directory; the
    /// recovery for one without a directory starts by restoring it.
    #[test]
    fn a_partly_applied_migration_is_counted_once() {
        let partly = |id: &str| prax_migrate::PartlyApplied {
            id: id.to_string(),
            steps_applied: vec![0],
            total_steps: None,
        };
        let status = prax_migrate::MigrationStatus {
            applied: Vec::new(),
            pending: vec!["20260102000000".to_string(), "20260103000000".to_string()],
            total_applied: 1,
            total_pending: 2,
            modified: Vec::new(),
            missing: Vec::new(),
            directories: Default::default(),
            pending_adoption: None,
            partly_applied: vec![partly("20260101000000"), partly("20260102000000")],
        };
        assert_eq!(
            super::StatusCounts::of(&status),
            super::StatusCounts {
                total: 4,
                applied: 1,
                adopting: 0,
                pending: 1,
                partly_applied: 2,
            }
        );
        let msg = super::partly_applied_status_error(&status);
        assert!(
            msg.contains(
                "1 migration is partly applied: 20260102000000 (step 2 failed). Fix the failing \
                 step and run `prax migrate deploy` to finish it"
            ),
            "{msg}"
        );
        assert!(
            msg.contains(
                "1 migration is partly applied, but its migration directory is missing: \
                 20260101000000 (step 2 failed). Restore the directory, then fix the failing \
                 step"
            ),
            "{msg}"
        );
        assert!(msg.ends_with("`prax migrate rollback` refuses to run until then"));
    }

    /// A rollback stopped by an `_enum_values` migration says why it has
    /// no down.sql and what to do; any other migration without one keeps
    /// the library's error.
    #[test]
    fn a_rollback_stopped_by_enum_values_explains_why() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("20260102000000_role_enum_values")).unwrap();
        let msg = super::rollback_failure(
            prax_migrate::MigrationError::NoDownMigration("20260102000000".into()),
            dir.path(),
        )
        .to_string();
        assert!(
            msg.contains("20260102000000_role_enum_values adds enum values")
                && msg.contains("PostgreSQL cannot drop a value from an enum")
                && msg.contains("prax migrate reset"),
            "{msg}"
        );
        let other = super::rollback_failure(
            prax_migrate::MigrationError::NoDownMigration("20260101000000".into()),
            dir.path(),
        )
        .to_string();
        assert!(!other.contains("enum"), "{other}");
    }

    /// A library `Other` error is not prefixed twice ("Migration error:
    /// Migration error: ..."), and the library's `PgMigrator::resolve`
    /// reference is dropped: the CLI's remedy is `prax migrate resolve`.
    #[test]
    fn other_errors_are_prefixed_once_without_the_library_api() {
        let err = super::cli_migrate_error(prax_migrate::MigrationError::Other("x".into()));
        assert_eq!(err.to_string(), "Migration error: x");
        #[cfg(feature = "postgres")]
        {
            let err = super::cli_migrate_error(prax_migrate::MigrationError::Other(format!(
                "mark it rolled back with `prax migrate resolve a --rolled-back`{}; then roll back",
                prax_migrate::postgres::RESOLVE_API_REFERENCE
            )));
            assert_eq!(
                err.to_string(),
                "Migration error: mark it rolled back with `prax migrate resolve a \
                 --rolled-back`; then roll back"
            );
        }
    }

    use super::*;

    // -- relations with no table behind them -------------------------------

    fn validated(src: &str) -> prax_schema::Schema {
        prax_schema::validate_schema(src).unwrap()
    }

    #[test]
    fn implicit_many_to_many_relations_are_found() {
        let schema = validated(
            "model Post {\n  id Int @id\n  tags Tag[]\n  author User @relation(fields: \
             [authorId], references: [id])\n  authorId Int\n}\n\
             model Tag {\n  id Int @id\n  posts Post[]\n}\n\
             model User {\n  id Int @id\n  posts Post[]\n}\n",
        );
        // User.posts is backed by Post.authorId; Post.tags/Tag.posts by nothing.
        assert_eq!(
            unbacked_list_relations(&schema),
            vec![UnbackedRelation::ManyToMany {
                a: "Post.tags".to_string(),
                b: "Tag.posts".to_string(),
            }]
        );
        let warning = unbacked_relation_warning(&unbacked_list_relations(&schema)[0]);
        assert!(warning.contains("Post.tags"), "{warning}");
        assert!(warning.contains("implicit many-to-many"), "{warning}");
        assert!(warning.contains("no join table"), "{warning}");
        assert!(warning.contains("@@id([postId, tagId])"), "{warning}");
    }

    #[test]
    fn a_list_relation_without_a_back_pointer_is_found() {
        let schema = validated(
            "model Post {\n  id Int @id\n  tags Tag[]\n}\nmodel Tag {\n  id Int @id\n}\n",
        );
        assert_eq!(
            unbacked_list_relations(&schema),
            vec![UnbackedRelation::NoBackPointer {
                field: "Post.tags".to_string(),
                target: "Tag".to_string(),
            }]
        );
    }

    #[test]
    fn one_to_many_and_self_relations_are_backed() {
        let schema = validated(
            "model User {\n  id Int @id\n  posts Post[]\n  manager User? \
             @relation(\"mgr\", fields: [managerId], references: [id])\n  managerId Int?\n  \
             reports User[] @relation(\"mgr\")\n}\n\
             model Post {\n  id Int @id\n  author User @relation(fields: [authorId], \
             references: [id])\n  authorId Int\n}\n",
        );
        assert_eq!(unbacked_list_relations(&schema), vec![]);
    }

    // -- counted output ----------------------------------------------------

    #[test]
    fn counted_output_is_pluralised() {
        assert_eq!(
            deploy_success_message(1, 0),
            "Applied 1 migration successfully!"
        );
        assert_eq!(
            deploy_success_message(2, 0),
            "Applied 2 migrations successfully!"
        );
        assert_eq!(
            deploy_success_message(0, 1),
            "Adopted 1 legacy migration successfully!"
        );
        assert_eq!(
            deploy_success_message(3, 1),
            "Applied 3 migrations and adopted 1 legacy migration successfully!"
        );
        assert_eq!(pending_header(1), "1 pending migration found:");
        assert_eq!(pending_header(2), "2 pending migrations found:");
        assert!(
            create_only_pending_error(&["a".to_string()])
                .starts_with("1 pending migration (a) is not applied yet;")
        );
        assert!(
            create_only_pending_error(&["a".to_string(), "b".to_string()])
                .starts_with("2 pending migrations (a, b) are not applied yet;")
        );
        assert_eq!(
            skipped_summary(1),
            "1 change skipped — re-run with --allow-destructive to include it."
        );
        assert_eq!(
            skipped_summary(2),
            "2 changes skipped — re-run with --allow-destructive to include them."
        );
        assert_eq!(crate::output::count(1, "record", "records"), "1 record");
        assert_eq!(crate::output::count(0, "record", "records"), "0 records");
    }

    // -- provider -> SqlBackend --------------------------------------------

    #[test]
    fn test_sql_backend_for_provider() {
        use prax_migrate::SqlBackend;
        assert_eq!(
            sql_backend_for_provider("postgresql").unwrap(),
            SqlBackend::Postgres
        );
        assert_eq!(
            sql_backend_for_provider("postgres").unwrap(),
            SqlBackend::Postgres
        );
        assert_eq!(
            sql_backend_for_provider("mysql").unwrap(),
            SqlBackend::MySql
        );
        assert_eq!(
            sql_backend_for_provider("sqlite").unwrap(),
            SqlBackend::Sqlite
        );
        assert!(sql_backend_for_provider("nonsense").is_err());
        // DuckDB is intentionally not a supported migrate backend (no
        // introspector) and must be rejected here, matching get_database_type.
        assert!(sql_backend_for_provider("duckdb").is_err());
    }

    /// The names the CLI takes from `prax.toml` are those a schema's
    /// datasource takes, but for the databases migrations do not support.
    #[test]
    fn the_cli_and_the_schema_take_the_same_provider_names() {
        use prax_migrate::SqlBackend;
        use prax_schema::ast::DatabaseProvider;
        for provider in DatabaseProvider::ALL {
            let backend = match provider {
                DatabaseProvider::PostgreSQL => Some(SqlBackend::Postgres),
                DatabaseProvider::MySQL | DatabaseProvider::MariaDB => Some(SqlBackend::MySql),
                DatabaseProvider::SQLite => Some(SqlBackend::Sqlite),
                DatabaseProvider::SqlServer => Some(SqlBackend::Mssql),
                DatabaseProvider::DuckDB | DatabaseProvider::MongoDB => None,
            };
            for name in std::iter::once(&provider.as_str()).chain(provider.aliases()) {
                assert_eq!(sql_backend_for_provider(name).ok(), backend, "{name}");
                assert_eq!(
                    crate::commands::introspect::get_database_type(name).is_ok(),
                    backend.is_some(),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn test_mysql_database_from_url() {
        assert_eq!(
            mysql_database_from_url("mysql://u:p@host:3306/mydb"),
            Some("mydb".to_string())
        );
        assert_eq!(
            mysql_database_from_url("mysql://u:p@host:3306/mydb?ssl=true"),
            Some("mydb".to_string())
        );
        // No database path segment → None (falls back to unscoped/default).
        assert_eq!(mysql_database_from_url("mysql://u:p@host:3306"), None);
        assert_eq!(mysql_database_from_url("mysql://u:p@host:3306/"), None);
        // A `/` inside the credentials must not be mistaken for the path.
        assert_eq!(
            mysql_database_from_url("mysql://u:p/w@host:3306/mydb"),
            Some("mydb".to_string())
        );
    }

    #[tokio::test]
    async fn test_introspect_database_unsupported_provider_errors() {
        use crate::commands::introspect::{IntrospectionOptions, introspect_database};
        // A provider that has no SQL introspector (mongodb) must return a
        // Config error, not silently succeed.
        let opts = IntrospectionOptions::default();
        match introspect_database("mongodb", "mongodb://x/y", &opts).await {
            Err(CliError::Config(msg)) => {
                assert!(
                    msg.contains("Unsupported database provider"),
                    "unexpected message: {msg}"
                );
            }
            other => panic!("expected CliError::Config, got {other:?}"),
        }
    }

    // -- generate_migration_sql: greenfield (no source) --------------------

    fn pg_config() -> Config {
        Config::default()
    }

    fn parse(schema: &str) -> prax_schema::ast::Schema {
        prax_schema::parse_schema(schema).expect("schema parses")
    }

    /// The SQL with `--` comment lines (header, warnings, skipped notes) removed.
    fn statements_only(sql: &str) -> String {
        sql.lines()
            .filter(|l| !l.trim_start().starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    const USERS_V1: &str = r#"
        model User {
            id    Int    @id @auto
            email String @unique

            @@map("users")
        }
    "#;

    #[test]
    fn greenfield_generates_full_create_table() {
        // No source (None) => differ emits full creation DDL.
        let schema = parse(USERS_V1);
        let sql = generate_migration_sql(&schema, None, &pg_config(), false)
            .unwrap()
            .sql;
        assert!(sql.contains("CREATE TABLE \"users\""), "sql: {sql}");
        assert!(sql.contains("SERIAL"), "auto id -> SERIAL: {sql}");
        // Incremental generator never uses IF NOT EXISTS (the old bug).
        assert!(!sql.contains("IF NOT EXISTS"), "sql: {sql}");
    }

    /// The additive-only header appears only when something was omitted,
    /// and says how many statements; each is listed as SKIPPED.
    #[test]
    fn additive_only_header_only_when_something_was_omitted() {
        let schema = parse(USERS_V1);
        let sql = generate_migration_sql(&schema, None, &pg_config(), false)
            .unwrap()
            .sql;
        assert!(!sql.contains("Additive-only"), "sql: {sql}");
        assert!(!sql.contains("omitted"), "sql: {sql}");

        let source = parse(
            r#"
            model User {
                id    Int    @id @auto
                email String @unique
                old   String?

                @@map("users")
            }
            model Legacy {
                id Int @id
                @@map("legacy")
            }
            "#,
        );
        let sql = generate_migration_sql(&schema, Some(source.into()), &pg_config(), false)
            .unwrap()
            .sql;
        assert!(
            sql.contains(
                "-- Additive-only: 2 destructive statements were omitted (listed as SKIPPED \
                 below). Re-run with --allow-destructive to include them."
            ),
            "sql: {sql}"
        );
        assert!(sql.contains("-- SKIPPED (needs --allow-destructive): Drop table \"legacy\""));
    }

    #[test]
    fn empty_diff_against_identical_source_yields_no_sql() {
        // Source == target => empty diff => empty SQL (no spurious churn).
        let schema = parse(USERS_V1);
        let source = parse(USERS_V1);
        let generated =
            generate_migration_sql(&schema, Some(source.into()), &pg_config(), false).unwrap();
        assert!(
            !generated.has_statements,
            "expected no changes, got: {}",
            generated.sql
        );
    }

    #[test]
    fn incremental_diff_emits_only_the_delta() {
        // v2 adds a nullable column and a whole new table with an FK +
        // composite PK. The migration must ALTER the existing table and
        // CREATE the new one — and touch nothing that already exists.
        let source = parse(USERS_V1);
        let target = parse(
            r#"
            model User {
                id       Int     @id @auto
                email    String  @unique
                nickname String?

                @@map("users")
            }

            model Membership {
                userId Int  @map("user_id")
                teamId Int  @map("team_id")
                user   User @relation(fields: [userId], references: [id])

                @@id([userId, teamId])
                @@map("memberships")
            }
            "#,
        );

        let sql = generate_migration_sql(&target, Some(source.into()), &pg_config(), false)
            .unwrap()
            .sql;

        // Added column on the existing table.
        assert!(
            sql.contains("ALTER TABLE \"users\" ADD COLUMN \"nickname\""),
            "sql: {sql}"
        );
        // New table created with a composite primary key.
        assert!(sql.contains("CREATE TABLE \"memberships\""), "sql: {sql}");
        assert!(
            sql.contains("PRIMARY KEY (\"user_id\", \"team_id\")"),
            "composite PK: {sql}"
        );
        // FK constraint present.
        assert!(sql.contains("FOREIGN KEY"), "fk: {sql}");
        // Nothing recreates the pre-existing users table.
        assert!(!sql.contains("CREATE TABLE \"users\""), "sql: {sql}");
    }

    #[test]
    fn additive_only_strips_drops_by_default() {
        // Source has an extra table + extra column the target no longer
        // declares. Default (additive-only) must NOT emit any DROP.
        let source = parse(
            r#"
            model User {
                id       Int     @id @auto
                email    String  @unique
                obsolete String?

                @@map("users")
            }
            model Legacy {
                id Int @id @auto

                @@map("legacy")
            }
            "#,
        );
        let target = parse(USERS_V1);

        let sql = generate_migration_sql(&target, Some(source.clone().into()), &pg_config(), false)
            .unwrap()
            .sql;
        assert!(
            !statements_only(&sql).to_uppercase().contains("DROP"),
            "additive-only must not drop: {sql}"
        );

        // With --allow-destructive the drops appear.
        let sql_destructive =
            generate_migration_sql(&target, Some(source.into()), &pg_config(), true)
                .unwrap()
                .sql;
        assert!(
            sql_destructive.contains("DROP TABLE") && sql_destructive.contains("DROP COLUMN"),
            "destructive should drop: {sql_destructive}"
        );
    }

    #[test]
    fn fk_and_index_drops_are_not_destructive() {
        // Source declares an FK and a named index that the target drops.
        // Neither holds data: additive-only keeps both drops, and the down
        // adds them back (the foreign key last, as it was dropped first).
        let source = parse(
            r#"
            model User {
                id Int @id @auto
                @@map("users")
            }
            model Post {
                id       Int @id @auto
                authorId Int @map("author_id")
                title    String
                author   User @relation(fields: [authorId], references: [id], map: "post_author_fk")
                @@index([title], map: "post_title_idx")
                @@map("posts")
            }
            "#,
        );
        // Target keeps the tables but drops the relation (FK) and the index.
        let target = parse(
            r#"
            model User {
                id Int @id @auto
                @@map("users")
            }
            model Post {
                id       Int @id @auto
                authorId Int @map("author_id")
                title    String
                @@map("posts")
            }
            "#,
        );

        let additive =
            generate_migration_sql(&target, Some(source.clone().into()), &pg_config(), false)
                .unwrap();
        let up = statements_only(&additive.sql);
        assert_eq!(
            up.trim(),
            "ALTER TABLE \"posts\" DROP CONSTRAINT IF EXISTS \"post_author_fk\";\n\n\
             DROP INDEX IF EXISTS \"post_title_idx\";"
        );
        assert!(additive.skipped.is_empty(), "{:?}", additive.skipped);
        assert_eq!(
            additive.down_sql.as_deref(),
            Some(
                "-- Down migration generated by Prax\n\n\
                 CREATE INDEX \"post_title_idx\" ON \"posts\"(\"title\");\n\n\
                 ALTER TABLE \"posts\" ADD CONSTRAINT \"post_author_fk\" FOREIGN KEY \
                 (\"author_id\") REFERENCES \"users\" (\"id\");\n"
            )
        );

        let destructive = generate_migration_sql(&target, Some(source.into()), &pg_config(), true)
            .unwrap()
            .sql;
        assert!(
            destructive.contains("DROP CONSTRAINT") && destructive.contains("post_author_fk"),
            "destructive should drop the FK constraint: {destructive}"
        );
        assert!(
            destructive.contains("DROP INDEX") && destructive.contains("post_title_idx"),
            "destructive should drop the index: {destructive}"
        );
    }

    /// A materialized view whose recreation would lose an index the schema
    /// does not declare is kept as it is (with what it reads) until
    /// `--allow-destructive`.
    #[test]
    fn a_materialized_view_losing_an_index_is_held_back() {
        let mut diff = prax_migrate::SchemaDiff::default();
        diff.alter_views.push(prax_migrate::ViewDiff {
            name: "Stats".to_string(),
            view_name: "stats".to_string(),
            sql_query: "SELECT 1".to_string(),
            is_materialized: true,
            lost_indexes: vec!["stats_hand".to_string()],
            ..Default::default()
        });
        diff.alter_models.push(prax_migrate::ModelAlterDiff {
            name: "Person".to_string(),
            table_name: "people".to_string(),
            alter_fields: vec![prax_migrate::FieldAlterDiff {
                name: "age".to_string(),
                column_name: "age".to_string(),
                old_type: Some("INTEGER".to_string()),
                new_type: Some("BIGINT".to_string()),
                old_nullable: None,
                new_nullable: None,
                old_default: None,
                new_default: None,
            }],
            ..Default::default()
        });
        diff.view_dependencies = vec![prax_migrate::ViewDependency {
            view: "stats".to_string(),
            relation: "people".to_string(),
            column: Some("age".to_string()),
        }];
        let notes = strip_destructive(&mut diff, None, None);
        assert_eq!(
            notes,
            [
                "Recreate materialized view \"stats\" (it would lose index \"stats_hand\", which \
                 the schema does not declare)",
                "Change the type of column \"age\" of table \"people\" (view \"stats\", which is \
                 kept, reads it)",
            ]
        );
        assert!(diff.alter_views.is_empty() && diff.alter_models.is_empty());
    }

    /// A view not dropped (it needs `--allow-destructive`) keeps what it
    /// reads: the view it reads is not recreated under it, nor does a
    /// column it reads (directly, or through that view) change type; what
    /// it does not read goes ahead.
    #[test]
    fn a_view_kept_holds_back_what_it_reads() {
        let mut diff = prax_migrate::SchemaDiff::default();
        diff.drop_views.push("hand".to_string());
        for name in ["adults", "other"] {
            diff.alter_views.push(prax_migrate::ViewDiff {
                name: name.to_string(),
                view_name: name.to_string(),
                sql_query: "SELECT 1".to_string(),
                ..Default::default()
            });
        }
        let retype = |column: &str| prax_migrate::FieldAlterDiff {
            name: column.to_string(),
            column_name: column.to_string(),
            old_type: Some("INTEGER".to_string()),
            new_type: Some("BIGINT".to_string()),
            old_nullable: None,
            new_nullable: None,
            old_default: None,
            new_default: None,
        };
        diff.alter_models.push(prax_migrate::ModelAlterDiff {
            name: "Person".to_string(),
            table_name: "people".to_string(),
            alter_fields: vec![retype("age"), retype("score"), retype("size")],
            ..Default::default()
        });
        let dep = |view: &str, relation: &str, column: &str| prax_migrate::ViewDependency {
            view: view.to_string(),
            relation: relation.to_string(),
            column: Some(column.to_string()),
        };
        diff.view_dependencies = vec![
            dep("hand", "adults", "id"),
            dep("hand", "people", "score"),
            dep("adults", "people", "age"),
            dep("other", "people", "size"),
        ];
        let notes = strip_destructive(&mut diff, None, None);
        assert_eq!(
            notes,
            [
                "Drop view \"hand\"",
                "Recreate view \"adults\" (view \"hand\", which is kept, reads it)",
                "Change the type of column \"age\" of table \"people\" (view \"adults\", \
                 which is kept, reads it)",
                "Change the type of column \"score\" of table \"people\" (view \"hand\", \
                 which is kept, reads it)",
            ]
        );
        let altered: Vec<&str> = diff
            .alter_views
            .iter()
            .map(|v| v.view_name.as_str())
            .collect();
        assert_eq!(altered, ["other"]);
        let retyped: Vec<&str> = diff.alter_models[0]
            .alter_fields
            .iter()
            .map(|f| f.column_name.as_str())
            .collect();
        assert_eq!(retyped, ["size"]);
    }

    /// A view kept that reads a table's whole row (no column recorded)
    /// reads every column of it: each column type change of the table is
    /// held back with it.
    #[test]
    fn a_whole_row_view_kept_holds_back_every_retype_of_its_table() {
        let mut diff = prax_migrate::SchemaDiff::default();
        diff.drop_views.push("hand".to_string());
        let retype = |column: &str| prax_migrate::FieldAlterDiff {
            name: column.to_string(),
            column_name: column.to_string(),
            old_type: Some("INTEGER".to_string()),
            new_type: Some("BIGINT".to_string()),
            old_nullable: None,
            new_nullable: None,
            old_default: None,
            new_default: None,
        };
        diff.alter_models.push(prax_migrate::ModelAlterDiff {
            name: "Person".to_string(),
            table_name: "people".to_string(),
            alter_fields: vec![retype("age"), retype("score")],
            ..Default::default()
        });
        diff.view_dependencies = vec![prax_migrate::ViewDependency {
            view: "hand".to_string(),
            relation: "people".to_string(),
            column: None,
        }];
        let notes = strip_destructive(&mut diff, None, None);
        assert_eq!(notes.len(), 3, "{notes:?}");
        assert!(diff.alter_models.is_empty(), "{:?}", diff.alter_models);
    }

    /// A view recreated only because a change reaches it (a column it
    /// reads retyped, or a view it reads recreated) is held back with that
    /// change: dropping and creating it again for nothing would write a
    /// migration on every `dev` (losing what was granted on it). A view
    /// recreated for its own change (its SQL) goes ahead, as does one a
    /// change still made reaches.
    #[test]
    fn a_view_reached_only_by_changes_held_back_is_held_back() {
        use prax_migrate::ViewReach;
        let mut diff = prax_migrate::SchemaDiff::default();
        diff.drop_views.push("hand".to_string());
        let view = |name: &str, reached_by: Vec<ViewReach>| prax_migrate::ViewDiff {
            name: name.to_string(),
            view_name: name.to_string(),
            sql_query: "SELECT 1".to_string(),
            reached_by,
            ..Default::default()
        };
        let column = |column: &str| ViewReach::Column {
            table: "things".to_string(),
            column: column.to_string(),
        };
        diff.alter_views = vec![
            view("thing_qty", vec![column("qty")]),
            view("on_top", vec![ViewReach::View("thing_qty".to_string())]),
            view("own", Vec::new()),
            view("both", vec![column("qty"), column("size")]),
        ];
        let retype = |column: &str| prax_migrate::FieldAlterDiff {
            name: column.to_string(),
            column_name: column.to_string(),
            old_type: Some("INTEGER".to_string()),
            new_type: Some("BIGINT".to_string()),
            old_nullable: None,
            new_nullable: None,
            old_default: None,
            new_default: None,
        };
        diff.alter_models.push(prax_migrate::ModelAlterDiff {
            name: "Thing".to_string(),
            table_name: "things".to_string(),
            alter_fields: vec![retype("qty"), retype("size")],
            ..Default::default()
        });
        let dep = |view: &str, relation: &str, column: &str| prax_migrate::ViewDependency {
            view: view.to_string(),
            relation: relation.to_string(),
            column: Some(column.to_string()),
        };
        diff.view_dependencies = vec![
            dep("hand", "things", "qty"),
            dep("thing_qty", "things", "qty"),
            dep("on_top", "thing_qty", "qty"),
            dep("both", "things", "qty"),
            dep("both", "things", "size"),
        ];
        let notes = strip_destructive(&mut diff, None, None);
        assert_eq!(
            notes,
            [
                "Drop view \"hand\"",
                "Change the type of column \"qty\" of table \"things\" (view \"hand\", which \
                 is kept, reads it)",
                "Recreate view \"thing_qty\" (only changes held back reach it)",
                "Recreate view \"on_top\" (only changes held back reach it)",
            ]
        );
        let altered: Vec<&str> = diff
            .alter_views
            .iter()
            .map(|v| v.view_name.as_str())
            .collect();
        assert_eq!(altered, ["own", "both"]);
        let retyped: Vec<&str> = diff.alter_models[0]
            .alter_fields
            .iter()
            .map(|f| f.column_name.as_str())
            .collect();
        assert_eq!(retyped, ["size"]);
    }

    /// Dropping a materialized view's index the schema does not declare
    /// (one made by hand for `REFRESH ... CONCURRENTLY`, or one the schema
    /// stopped declaring) is destructive, as a table drop is: held back
    /// without `--allow-destructive`. One whose definition changes (the
    /// schema still declares it, so it is created again) goes ahead.
    #[test]
    fn dropping_an_undeclared_materialized_view_index_is_held_back() {
        let mut diff = prax_migrate::SchemaDiff::default();
        let index =
            |name: &str| prax_migrate::IndexDiff::new(name, "stats", vec!["id".to_string()]);
        diff.drop_view_indexes = vec![index("stats_hand"), index("stats_id")];
        diff.create_indexes = vec![index("stats_id")];
        let notes = strip_destructive(&mut diff, None, None);
        assert_eq!(
            notes,
            [
                "Drop index \"stats_hand\" of materialized view \"stats\" (the schema does not \
              declare it)"
            ]
        );
        let dropped: Vec<&str> = diff
            .drop_view_indexes
            .iter()
            .map(|i| i.name.as_str())
            .collect();
        assert_eq!(dropped, ["stats_id"]);
        assert_eq!(diff.create_indexes.len(), 1);
    }

    #[test]
    fn strip_destructive_clears_procedure_and_trigger_drops() {
        use prax_migrate::{ProcedureDiff, SchemaDiff};
        let mut diff = SchemaDiff {
            procedures: Some(ProcedureDiff {
                drop: vec!["old_proc".into()],
                drop_triggers: vec!["old_trigger".into()],
                ..Default::default()
            }),
            ..Default::default()
        };
        strip_destructive(&mut diff, None, None);
        // With only drops, the procedure diff is emptied and cleared entirely.
        assert!(
            diff.procedures.is_none(),
            "procedure drops must be stripped and the empty diff removed"
        );
    }

    #[test]
    fn diff_and_dev_share_identical_sql_for_same_inputs() {
        // `migrate diff` and `migrate dev --create-only` both route through
        // generate_migration_sql, so parity reduces to this helper being
        // deterministic for identical (target, source, config, flag) inputs.
        let source = parse(USERS_V1);
        let target = parse(
            r#"
            model User {
                id       Int     @id @auto
                email    String  @unique
                nickname String?

                @@map("users")
            }
            "#,
        );

        let a = generate_migration_sql(&target, Some(source.clone().into()), &pg_config(), false)
            .unwrap()
            .sql;
        let b = generate_migration_sql(&target, Some(source.into()), &pg_config(), false)
            .unwrap()
            .sql;
        assert_eq!(a, b, "same inputs must yield identical SQL");
        assert!(a.contains("ADD COLUMN \"nickname\""), "sql: {a}");
    }

    const TS_TARGET: &str = r#"
        datasource db {
            provider = "postgresql"
            url = "postgres://x"
            extensions = [timescaledb]
        }
        model Metric {
            time DateTime
            @@id([time])
            @@timescale.hypertable(time)
        }
    "#;

    fn ts_catalog(version: &str) -> crate::commands::introspect::PostgresCatalog {
        crate::commands::introspect::PostgresCatalog {
            extensions: vec!["timescaledb".to_string()],
            used_extensions: Vec::new(),
            timescale: prax_migrate::TimescaleCatalog::from_rows(prax_migrate::CatalogRows {
                extensions: vec![prax_migrate::timescale::catalog::ExtensionRow {
                    name: "timescaledb".to_string(),
                    version: version.to_string(),
                }],
                ..Default::default()
            })
            .unwrap(),
        }
    }

    #[test]
    fn test_generate_rejects_old_timescale() {
        let target = parse(TS_TARGET);
        let source = DiffSource {
            schema: parse(""),
            catalog: Some(ts_catalog("2.17.2")),
            canonical: None,
            migrated_extensions: None,
            view_dependencies: None,
            view_definitions: None,
        };
        let err = generate_migration_sql(&target, Some(source), &pg_config(), false).unwrap_err();
        let msg = err.to_string();
        let (major, minor) = prax_migrate::timescale::TIMESCALE_MIN_VERSION;
        assert!(
            msg.contains("2.17.2") && msg.contains(&format!("{major}.{minor}")),
            "msg: {msg}"
        );
        assert!(msg.contains("2.18"), "msg: {msg}");
    }

    #[test]
    fn test_generate_rejects_old_timescale_when_opted_in_by_extension_only() {
        // Listing `timescaledb` opts in as much as an `@@timescale.*`
        // attribute does, so the version gate applies too.
        let target = parse(
            r#"
            datasource db {
                provider = "postgresql"
                url = "postgres://x"
                extensions = [timescaledb]
            }
            model A { id Int @id }
            "#,
        );
        let source = DiffSource {
            schema: parse(""),
            catalog: Some(ts_catalog("2.17.2")),
            canonical: None,
            migrated_extensions: None,
            view_dependencies: None,
            view_definitions: None,
        };
        let msg = generate_migration_sql(&target, Some(source), &pg_config(), false)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("2.17.2") && msg.contains("2.18"), "msg: {msg}");
    }

    #[test]
    fn test_generate_ignores_old_timescale_without_opt_in() {
        let target = parse(PLAIN_METRIC);
        let source = DiffSource {
            schema: parse(PLAIN_METRIC),
            catalog: Some(ts_catalog("2.17.2")),
            canonical: None,
            migrated_extensions: None,
            view_dependencies: None,
            view_definitions: None,
        };
        let generated = generate_migration_sql(&target, Some(source), &pg_config(), false)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(!generated.has_statements, "sql: {}", generated.sql);
    }

    #[test]
    fn test_statements_sql_only_when_there_are_statements() {
        let schema = parse(USERS_V1);
        let created = generate_migration_sql(&schema, None, &pg_config(), false).unwrap();
        assert_eq!(created.statements_sql(), Some(created.sql.as_str()));

        let unchanged =
            generate_migration_sql(&schema, Some(parse(USERS_V1).into()), &pg_config(), false)
                .unwrap();
        assert_eq!(unchanged.statements_sql(), None);
    }

    #[test]
    fn test_comment_lines_cannot_break_out_into_sql() {
        // A database-sourced name carrying a newline must stay inside the
        // comment rather than become an executable statement.
        let mut out = String::new();
        // The same composition `generate_migration_sql` uses: notes are made
        // one-line-safe once, then written as comment lines.
        push_comment_lines(
            &mut out,
            "SKIPPED (needs --allow-destructive): ",
            &one_line_safe(vec!["Drop table \"x\nDROP TABLE users; --\"".to_string()]),
        );
        push_comment_lines(
            &mut out,
            "WARNING: ",
            &one_line_safe(vec!["a\r\nb\u{2028}c".to_string()]),
        );
        assert_eq!(out.lines().count(), 2, "out: {out:?}");
        assert!(out.lines().all(|l| l.starts_with("-- ")), "out: {out:?}");
        assert!(
            statements_only(&out).trim().is_empty(),
            "no statement may escape: {out:?}"
        );
    }

    /// A catalog holding a hand-made `Metric` hypertable on `time`.
    fn hypertable_catalog() -> crate::commands::introspect::PostgresCatalog {
        use prax_migrate::timescale::catalog::{DimensionRow, ExtensionRow, HypertableRow};
        crate::commands::introspect::PostgresCatalog {
            extensions: vec!["timescaledb".to_string()],
            used_extensions: Vec::new(),
            timescale: prax_migrate::TimescaleCatalog::from_rows(prax_migrate::CatalogRows {
                extensions: vec![ExtensionRow {
                    name: "timescaledb".to_string(),
                    version: "2.18.2".to_string(),
                }],
                hypertables: vec![HypertableRow {
                    table: "Metric".to_string(),
                    columnstore_enabled: false,
                }],
                dimensions: vec![DimensionRow {
                    table: "Metric".to_string(),
                    column: "time".to_string(),
                    is_time: true,
                    interval: Some((0, 7, 0)),
                    partitions: None,
                }],
                ..Default::default()
            })
            .unwrap(),
        }
    }

    const PLAIN_METRIC: &str = r#"
        model Metric {
            time  DateTime
            value Float
            @@id([time])
        }
    "#;

    #[test]
    fn test_generate_ignores_timescale_state_without_opt_in() {
        // A hypertable created by hand and modeled as a plain table, in a
        // schema that never mentions TimescaleDB: nothing to do.
        let target = parse(PLAIN_METRIC);
        let source = DiffSource {
            schema: parse(PLAIN_METRIC),
            catalog: Some(hypertable_catalog()),
            canonical: None,
            migrated_extensions: None,
            view_dependencies: None,
            view_definitions: None,
        };
        let generated = generate_migration_sql(&target, Some(source), &pg_config(), false)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(!generated.has_statements, "sql: {}", generated.sql);
    }

    #[test]
    fn test_generate_opted_in_rejects_undeclared_hypertable() {
        let datasource = r#"
            datasource db {
                provider = "postgresql"
                url = "postgres://x"
                extensions = [timescaledb]
            }
        "#;
        let target = parse(&format!("{datasource}{PLAIN_METRIC}"));
        let source = DiffSource {
            schema: parse(PLAIN_METRIC),
            catalog: Some(hypertable_catalog()),
            canonical: None,
            migrated_extensions: None,
            view_dependencies: None,
            view_definitions: None,
        };
        let msg = generate_migration_sql(&target, Some(source), &pg_config(), false)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("its model does not declare @@timescale.hypertable"),
            "msg: {msg}"
        );
    }

    #[test]
    fn test_generate_passes_installed_extensions() {
        let target = parse(
            r#"
            datasource db {
                provider = "postgresql"
                url = "postgres://x"
                extensions = [timescaledb]
            }
            model A { id Int @id }
            "#,
        );
        let source = DiffSource {
            schema: parse(""),
            catalog: Some(crate::commands::introspect::PostgresCatalog {
                extensions: vec!["timescaledb".to_string()],
                used_extensions: Vec::new(),
                timescale: None,
            }),
            canonical: None,
            migrated_extensions: None,
            view_dependencies: None,
            view_definitions: None,
        };
        let sql = generate_migration_sql(&target, Some(source), &pg_config(), false)
            .unwrap()
            .sql;
        assert!(!sql.contains("CREATE EXTENSION"), "sql: {sql}");
    }

    fn foreign_key(name: &str) -> prax_migrate::ForeignKeyDiff {
        prax_migrate::ForeignKeyDiff {
            constraint_name: name.into(),
            columns: vec!["c".into()],
            referenced_table: "t".into(),
            referenced_columns: vec!["id".into()],
            on_delete: None,
            on_update: None,
            deferrability: Default::default(),
        }
    }

    /// A table kept (its drop held back) keeps its foreign keys, so the
    /// unique one of them references is not dropped either; the note
    /// names both. The same drop goes ahead with --allow-destructive.
    #[test]
    fn a_unique_a_kept_table_references_is_held_back() {
        let source = parse(
            "model Org {\n  id Int @id @auto\n  code String @unique\n  members Member[]\n}\n\
             model Member {\n  id Int @id @auto\n  orgCode String\n  \
             org Org @relation(fields: [orgCode], references: [code], map: \"member_org_fk\")\n}\n",
        );
        let target = parse("model Org {\n  id Int @id @auto\n  code String\n}\n");
        let mut diff = prax_migrate::SchemaDiffer::new(target.clone())
            .with_source(source.clone())
            .diff()
            .unwrap();
        assert_eq!(diff.alter_models[0].drop_indexes[0].name, "Org_code_key");
        let notes = strip_destructive(&mut diff, Some(&source), None);
        assert!(
            diff.alter_models.iter().all(|a| a.drop_indexes.is_empty()),
            "{diff:?}"
        );
        assert!(
            notes.contains(&"Drop table \"Member\"".to_string()),
            "{notes:?}"
        );
        assert!(
            notes.iter().any(|n| n.contains("\"Org_code_key\"")
                && n.contains("\"member_org_fk\"")
                && n.contains("\"Member\"")),
            "{notes:?}"
        );

        // A unique no kept table references is dropped as before.
        let source = parse("model Org {\n  id Int @id @auto\n  code String @unique\n}\n");
        let mut diff = prax_migrate::SchemaDiffer::new(target)
            .with_source(source.clone())
            .diff()
            .unwrap();
        strip_destructive(&mut diff, Some(&source), None);
        assert_eq!(diff.alter_models[0].drop_indexes[0].name, "Org_code_key");
    }

    #[test]
    fn strip_destructive_clears_all_drop_channels() {
        use prax_migrate::{EnumAlterDiff, ModelAlterDiff, SchemaDiff};
        let mut diff = SchemaDiff {
            drop_models: vec!["Legacy".into()],
            drop_enums: vec!["OldEnum".into()],
            drop_views: vec!["OldView".into()],
            drop_extensions: vec!["pgcrypto".into()],
            alter_enums: vec![EnumAlterDiff {
                name: "Status".into(),
                add_values: Vec::new(),
                remove_values: vec!["DEPRECATED".into()],
                ..Default::default()
            }],
            alter_models: vec![ModelAlterDiff {
                name: "User".into(),
                table_name: "users".into(),
                add_fields: Vec::new(),
                drop_fields: vec!["obsolete".into()],
                alter_fields: Vec::new(),
                recreate_fields: Vec::new(),
                drop_expressions: Vec::new(),
                add_indexes: Vec::new(),
                drop_indexes: vec![prax_migrate::IndexDiff::new(
                    "idx_old",
                    "t",
                    vec!["c".into()],
                )],
                change_indexes: Vec::new(),
                rename_indexes: Vec::new(),
                add_foreign_keys: Vec::new(),
                drop_foreign_keys: vec![foreign_key("fk_old")],
                rename_foreign_keys: Vec::new(),
                alter_foreign_keys: Vec::new(),
                primary_key: None,
                add_checks: Vec::new(),
                drop_checks: Vec::new(),
                rename_checks: Vec::new(),
                comments: Vec::new(),
            }],
            ..Default::default()
        };

        strip_destructive(&mut diff, None, None);

        assert!(diff.drop_models.is_empty());
        assert!(diff.drop_enums.is_empty());
        assert!(diff.drop_views.is_empty());
        assert!(diff.drop_extensions.is_empty());
        // Of the alter_model's drops only the index and foreign key drops,
        // which lose no data, are left.
        assert_eq!(diff.alter_models.len(), 1);
        assert!(diff.alter_models[0].drop_fields.is_empty());
        assert_eq!(
            diff.alter_models[0].drop_foreign_keys[0].constraint_name,
            "fk_old"
        );
        assert_eq!(diff.alter_models[0].drop_indexes[0].name, "idx_old");
        // The alter_enum had only removals -> pruned entirely.
        assert!(diff.alter_enums.is_empty());
    }

    /// On SQLite a column created UNIQUE with its table cannot be dropped:
    /// an error with `--allow-destructive`; without, it is held back with its
    /// constraint, as any other, and the rest goes ahead.
    #[test]
    fn dropping_a_unique_sqlite_column_is_refused_or_held_back() {
        let mut config = pg_config();
        config.database.provider = "sqlite".to_string();
        let source = |name: &str| {
            parse(&format!(
                "model T {{\n id Int @id\n a Int @unique(map: \"{name}\")\n}}\n"
            ))
        };
        let target = parse("model T {\n id Int @id\n b Int?\n}\n");
        let generate = |name: &str, destructive: bool| {
            generate_migration_sql(&target, Some(source(name).into()), &config, destructive)
        };
        let error = generate("sqlite_autoindex_T_1", true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("column \"a\" of \"T\""), "{error}");
        for name in ["sqlite_autoindex_T_1", "T_a_key"] {
            let held = generate(name, false).unwrap();
            assert_eq!(held.skipped, ["Drop column \"a\" from table \"T\""]);
            assert!(held.sql.contains("ADD COLUMN \"b\""), "{}", held.sql);
            assert!(!held.sql.contains("DROP INDEX"), "{}", held.sql);
        }
        let dropped = generate("T_a_key", true).unwrap().sql;
        assert!(dropped.contains("DROP INDEX"), "{dropped}");
    }

    const USERS_WITH_LEGACY: &str = r#"
        model User {
            id     Int     @id @auto
            email  String  @unique
            legacy String?

            @@map("users")
        }
    "#;

    #[test]
    fn test_skipped_changes_reported_when_nothing_else_changes() {
        let source = parse(USERS_WITH_LEGACY);
        let target = parse(USERS_V1);
        let generated =
            generate_migration_sql(&target, Some(source.into()), &pg_config(), false).unwrap();
        assert!(!generated.has_statements, "sql: {}", generated.sql);
        assert_eq!(
            generated.skipped,
            vec!["Drop column \"legacy\" from table \"users\"".to_string()]
        );
        assert!(
            generated.sql.contains(
                "-- SKIPPED (needs --allow-destructive): Drop column \"legacy\" from table \"users\""
            ),
            "sql: {}",
            generated.sql
        );
    }

    /// A migration that adds an enum value and uses it has the `ADD VALUE`
    /// as a migration of its own, ahead of the rest, which keeps its own
    /// down; one that only adds values is one migration. `migrate diff`
    /// prints them as two scripts, saying the first must be committed
    /// before the second runs, and writes them so to `--output`.
    #[test]
    fn added_enum_values_are_a_migration_of_their_own() {
        let validated = |s: &str| prax_schema::validate_schema(s).expect("schema validates");
        let source =
            validated("enum Role { USER ADMIN }\nmodel M {\n  id Int @id\n  role Role\n}\n");
        let target = validated(
            "enum Role { USER ADMIN MEMBER }\n\
             model M {\n  id Int @id\n  role Role @default(MEMBER)\n}\n",
        );
        let generated =
            generate_migration_sql(&target, Some(source.clone().into()), &pg_config(), false)
                .unwrap();
        let values = generated
            .enum_values_first
            .as_ref()
            .unwrap_or_else(|| panic!("{}", generated.sql));
        assert!(
            values
                .sql
                .contains("ALTER TYPE \"Role\" ADD VALUE IF NOT EXISTS 'MEMBER';"),
            "{}",
            values.sql
        );
        assert!(values.sql.contains("Commit this before"), "{}", values.sql);
        assert!(!values.irreversible.is_empty());
        assert!(
            !generated.sql.lines().any(|l| l.starts_with("ALTER TYPE")),
            "{}",
            generated.sql
        );
        assert!(
            generated.sql.contains("SET DEFAULT 'MEMBER'"),
            "{}",
            generated.sql
        );
        assert!(
            generated.sql.starts_with("-- Migration generated by Prax"),
            "{}",
            generated.sql
        );
        // The rest is reversible on its own.
        assert!(
            generated.irreversible.is_empty(),
            "{:?}",
            generated.irreversible
        );
        assert!(
            generated
                .down_sql
                .as_deref()
                .is_some_and(|d| d.contains("DROP DEFAULT")),
            "{:?}",
            generated.down_sql
        );

        let scripts = diff_scripts(&generated, generated.statements_sql().unwrap());
        assert_eq!(scripts.len(), 2);
        assert!(scripts[0].0.contains("1 of 2") && scripts[0].0.contains("commit"));
        assert_eq!(scripts[0].1, values.sql);
        assert!(scripts[1].0.contains("2 of 2"));
        let file = diff_file_text(&scripts);
        let part2 = file.find("Part 2 of 2").unwrap();
        assert!(file.find("ADD VALUE").unwrap() < part2, "{file}");
        assert!(file.find("SET DEFAULT 'MEMBER'").unwrap() > part2, "{file}");

        let only_values =
            validated("enum Role { USER ADMIN MEMBER }\nmodel M {\n  id Int @id\n  role Role\n}\n");
        let generated =
            generate_migration_sql(&only_values, Some(source.into()), &pg_config(), false).unwrap();
        assert!(generated.enum_values_first.is_none());
        assert_eq!(
            diff_scripts(&generated, generated.statements_sql().unwrap()).len(),
            1
        );
    }

    /// `dev` writes the enum values migration first, then the rest, each in
    /// a directory of its own.
    #[test]
    fn dev_writes_enum_values_and_the_rest_as_two_migrations() {
        let validated = |s: &str| prax_schema::validate_schema(s).expect("schema validates");
        let source =
            validated("enum Role { USER ADMIN }\nmodel M {\n  id Int @id\n  role Role\n}\n");
        let target = validated(
            "enum Role { USER ADMIN MEMBER }\n\
             model M {\n  id Int @id\n  role Role @default(MEMBER)\n}\n",
        );
        let generated =
            generate_migration_sql(&target, Some(source.into()), &pg_config(), false).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let written = write_generated_migrations(
            dir.path(),
            "member",
            &generated,
            generated.statements_sql().unwrap(),
            &[],
        )
        .unwrap();
        let names: Vec<String> = written.iter().map(|(p, _)| display_dir_name(p)).collect();
        assert_eq!(names.len(), 2);
        assert!(names[0].ends_with("_member_enum_values"), "{names:?}");
        assert!(names[1].ends_with("_member"), "{names:?}");
        assert!(names[0] < names[1], "{names:?}");
        let first = &written[0].0;
        assert!(!first.join("migration.toml").exists());
        assert!(!first.join("enum_values.sql").exists());
        assert!(!first.join("down.sql").exists());
        assert!(
            std::fs::read_to_string(first.join("up.sql"))
                .unwrap()
                .contains("ADD VALUE IF NOT EXISTS 'MEMBER'")
        );
        let second = &written[1].0;
        let up = std::fs::read_to_string(second.join("up.sql")).unwrap();
        assert!(
            !up.contains("ADD VALUE") && up.contains("SET DEFAULT 'MEMBER'"),
            "{up}"
        );
        assert!(second.join("down.sql").exists());
    }

    /// A second `@map` change on a mapped variant (`Active @map("act")` to
    /// `@map("live")`) is a removal and an addition: the database's label
    /// `act`, read back as variant `act`, does not name `Active`. Naming
    /// the variant after its current label for one `dev` (`act
    /// @map("live")`) renames the label, as the enum docs describe; the
    /// variant can then be renamed back without changing the database.
    #[test]
    fn a_second_map_change_is_a_rename_only_when_the_variant_names_the_label() {
        let schema = |variants: &str| {
            format!("enum Status {{ {variants} }}\nmodel M {{\n  id Int @id\n  s Status\n}}\n")
        };
        // The database after `Active @map("act")`, as introspection reads it.
        let source = || parse(&schema("act"));
        let generated = generate_migration_sql(
            &parse(&schema("Active @map(\"live\")")),
            Some(source().into()),
            &pg_config(),
            false,
        )
        .unwrap();
        assert!(!generated.sql.contains("RENAME VALUE"), "{}", generated.sql);
        assert_eq!(
            generated.skipped,
            vec!["Remove value \"act\" from enum \"Status\"".to_string()]
        );

        let generated = generate_migration_sql(
            &parse(&schema("act @map(\"live\")")),
            Some(source().into()),
            &pg_config(),
            false,
        )
        .unwrap();
        assert!(
            generated
                .sql
                .contains("ALTER TYPE \"Status\" RENAME VALUE 'act' TO 'live';"),
            "{}",
            generated.sql
        );
        assert!(generated.skipped.is_empty());

        // Renaming the variant back changes nothing in the database.
        let generated = generate_migration_sql(
            &parse(&schema("Active @map(\"live\")")),
            Some(parse(&schema("live")).into()),
            &pg_config(),
            false,
        )
        .unwrap();
        assert!(!generated.has_statements, "{}", generated.sql);
    }

    /// Replacing an enum variant (`ADMIN` with `OWNER`) adds the new value
    /// and holds the removal back as destructive: it is never a label
    /// rename that would relabel the `ADMIN` rows `OWNER`.
    #[test]
    fn a_replaced_enum_variant_is_a_destructive_removal_not_a_rename() {
        let schema = |variants: &str| {
            format!("enum Role {{ {variants} }}\nmodel M {{\n  id Int @id\n  role Role\n}}\n")
        };
        let source = parse(&schema("USER ADMIN GUEST"));
        let target = parse(&schema("USER OWNER GUEST"));
        let generated =
            generate_migration_sql(&target, Some(source.into()), &pg_config(), false).unwrap();
        assert!(!generated.sql.contains("RENAME VALUE"), "{}", generated.sql);
        assert!(
            generated.sql.contains("ADD VALUE IF NOT EXISTS 'OWNER'"),
            "{}",
            generated.sql
        );
        assert_eq!(
            generated.skipped,
            vec!["Remove value \"ADMIN\" from enum \"Role\"".to_string()]
        );
    }

    /// With `--allow-destructive` a removed enum value is a migration (the
    /// type recreated), never "no changes".
    #[test]
    fn allow_destructive_removes_enum_values() {
        let schema = |variants: &str| {
            format!("enum Role {{ {variants} }}\nmodel M {{\n  id Int @id\n  role Role\n}}\n")
        };
        let source = parse(&schema("USER ADMIN GUEST"));
        let target = parse(&schema("USER GUEST"));
        let generated =
            generate_migration_sql(&target, Some(source.into()), &pg_config(), true).unwrap();
        assert!(generated.has_statements, "{}", generated.sql);
        assert!(generated.skipped.is_empty());
        assert!(generated.sql.contains("DO $prax$"), "{}", generated.sql);
        assert!(generated.down_sql.is_none());
    }

    #[test]
    fn test_allow_destructive_emits_and_skips_nothing() {
        let source = parse(USERS_WITH_LEGACY);
        let target = parse(USERS_V1);
        let generated =
            generate_migration_sql(&target, Some(source.into()), &pg_config(), true).unwrap();
        assert!(generated.has_statements);
        assert!(generated.skipped.is_empty());
        assert!(!generated.sql.contains("SKIPPED"), "sql: {}", generated.sql);
    }

    #[test]
    fn test_skipped_timescale_change_reported() {
        use prax_migrate::timescale::catalog::HypertableState;
        let source_prax = r#"
            datasource db {
                provider = "postgresql"
                url = "postgres://x"
                extensions = [timescaledb]
            }
            model Metric {
                time DateTime
                @@id([time])
                @@timescale.hypertable(time, chunkInterval: "1 day")
            }
        "#;
        let target_prax = r#"
            datasource db {
                provider = "postgresql"
                url = "postgres://x"
                extensions = [timescaledb]
            }
            model Metric {
                time DateTime
                @@id([time])
                @@timescale.hypertable(time, chunkInterval: "1 day")
                @@timescale.retention(dropAfter: "90 days")
            }
        "#;
        let mut catalog = ts_catalog("2.18.0");
        if let Some(ts) = catalog.timescale.as_mut() {
            ts.hypertables.insert(
                "Metric".into(),
                HypertableState {
                    table: "Metric".into(),
                    time_column: "time".into(),
                    chunk_interval: prax_schema::ast::PgInterval::new(0, 1, 0),
                    space: None,
                    columnstore: None,
                    retention: None,
                },
            );
        }
        let source = DiffSource {
            schema: parse(source_prax),
            catalog: Some(catalog),
            canonical: None,
            migrated_extensions: None,
            view_dependencies: None,
            view_definitions: None,
        };
        let generated =
            generate_migration_sql(&parse(target_prax), Some(source), &pg_config(), false).unwrap();
        assert!(!generated.has_statements, "sql: {}", generated.sql);
        assert!(
            generated
                .skipped
                .iter()
                .any(|n| n.contains("automatically drops chunks older than 90 days")),
            "skipped: {:?}",
            generated.skipped
        );
    }

    /// A table kept (its drop held back) keeps its foreign key, so the
    /// primary key it references cannot change either: held back with a
    /// note naming the foreign key.
    #[test]
    fn a_primary_key_a_kept_table_references_is_held_back() {
        use prax_migrate::{PrimaryKeyChange, PrimaryKeyDiff, SchemaDiff, SchemaDiffer};
        let source = parse(
            "model Org {\n  id Int @id @auto\n  members Member[]\n}\n\
             model Member {\n  id Int @id @auto\n  orgId Int\n  \
             org Org @relation(fields: [orgId], references: [id], map: \"m_org\")\n}\n",
        );
        let target = parse(
            "model Org {\n  id Int @unique @auto\n  uid String @id @default(uuid()) @comment(\"Key\")\n}\n",
        );
        let mut diff: SchemaDiff = SchemaDiffer::new(target)
            .with_source(source.clone())
            .diff()
            .unwrap();
        let org = |diff: &SchemaDiff| {
            diff.alter_models
                .iter()
                .find(|a| a.table_name == "Org")
                .cloned()
        };
        assert_eq!(
            org(&diff).unwrap().primary_key,
            Some(PrimaryKeyChange {
                old: Some(PrimaryKeyDiff {
                    name: "Org_pkey".into(),
                    columns: vec!["id".into()],
                }),
                new: Some(PrimaryKeyDiff {
                    name: "Org_pkey".into(),
                    columns: vec!["uid".into()],
                }),
            })
        );
        let notes = strip_destructive(&mut diff, Some(&source), None);
        assert!(
            org(&diff).is_none_or(|a| a.primary_key.is_none()),
            "{diff:#?}"
        );
        assert!(
            notes.iter().any(|n| n
                == "Change the primary key of table \"Org\" (foreign key \"m_org\" of table \
                    \"Member\", which is kept, references it)"),
            "{notes:?}"
        );
        // The new key's column is held back with it: no half-applied key.
        assert!(
            org(&diff).is_none_or(|a| a.add_fields.is_empty()),
            "{diff:#?}"
        );
        assert!(
            org(&diff).is_none_or(|a| a.comments.is_empty()),
            "{diff:#?}"
        );
        assert!(
            notes.iter().any(|n| n
                == "Add column \"uid\" to table \"Org\" (a column of the primary key change \
                    held back)"),
            "{notes:?}"
        );
    }

    #[test]
    fn test_strip_destructive_notes_cover_every_category() {
        use prax_migrate::{EnumAlterDiff, IndexDiff, ModelAlterDiff, ProcedureDiff, SchemaDiff};
        let mut diff = SchemaDiff {
            drop_models: vec!["t".into()],
            drop_enums: vec!["e".into()],
            drop_views: vec!["v".into()],
            drop_extensions: vec!["x".into()],
            drop_indexes: vec![IndexDiff::new("i", "t", vec!["c".into()])],
            alter_enums: vec![EnumAlterDiff {
                name: "e2".into(),
                add_values: Vec::new(),
                remove_values: vec!["val".into()],
                ..Default::default()
            }],
            alter_models: vec![ModelAlterDiff {
                name: "M".into(),
                table_name: "t2".into(),
                add_fields: Vec::new(),
                drop_fields: vec!["c".into()],
                alter_fields: Vec::new(),
                recreate_fields: Vec::new(),
                drop_expressions: Vec::new(),
                add_indexes: Vec::new(),
                drop_indexes: vec![IndexDiff::new("i2", "t", vec!["c".into()])],
                change_indexes: Vec::new(),
                rename_indexes: Vec::new(),
                add_foreign_keys: Vec::new(),
                drop_foreign_keys: vec![foreign_key("fk")],
                rename_foreign_keys: Vec::new(),
                alter_foreign_keys: Vec::new(),
                primary_key: None,
                add_checks: Vec::new(),
                drop_checks: Vec::new(),
                rename_checks: Vec::new(),
                comments: Vec::new(),
            }],
            procedures: Some(ProcedureDiff {
                drop: vec!["p".into()],
                drop_triggers: vec!["tr".into()],
                ..Default::default()
            }),
            ..Default::default()
        };
        let notes = strip_destructive(&mut diff, None, None);
        // Index and foreign key drops lose no data (and roll back): they
        // stay.
        assert_eq!(diff.drop_indexes.len(), 1);
        assert_eq!(diff.alter_models[0].drop_indexes.len(), 1);
        assert_eq!(diff.alter_models[0].drop_foreign_keys.len(), 1);
        assert_eq!(
            notes,
            vec![
                "Drop table \"t\"",
                "Drop enum \"e\"",
                "Drop view \"v\"",
                "Drop extension \"x\"",
                "Drop column \"c\" from table \"t2\"",
                "Remove value \"val\" from enum \"e2\"",
                "Drop procedure \"p\"",
                "Drop trigger \"tr\"",
            ]
        );
    }

    #[test]
    fn test_warnings_survive_an_empty_migration() {
        use prax_migrate::timescale::catalog::{AggregatePolicy, AggregateState, HypertableState};
        use prax_schema::ast::PgInterval;
        const DS: &str = "datasource db {\n  provider = \"postgresql\"\n  url = \"postgres://x\"\n  extensions = [timescaledb]\n}\n";
        const SQL: &str = "SELECT time_bucket('1 hour', \"time\") AS bucket, \"deviceId\", avg(\"value\") AS \"avgValue\"\nFROM \"Metric\"\nGROUP BY 1, 2";
        let target = parse(&format!(
            "{DS}\nmodel Metric {{\n  time DateTime\n  deviceId String\n  value Float\n\n  @@id([deviceId, time])\n  @@timescale.hypertable(time, chunkInterval: \"1 day\")\n}}\n\nview HourlyMetric {{\n  bucket DateTime\n  deviceId String\n  avgValue Float\n\n  @@timescale.continuous(source: Metric, scheduleInterval: \"1 hour\", startOffset: \"3 days\", endOffset: \"1 hour\")\n}}\n\n@@sql(\"HourlyMetric\", \"\"\"\n{SQL}\n\"\"\")\n"
        ));
        let source_schema = parse(&format!(
            "{DS}\nmodel Metric {{\n  time DateTime\n  deviceId String\n  value Float\n\n  @@id([deviceId, time])\n}}\n"
        ));
        let mut catalog = ts_catalog("2.18.0");
        if let Some(ts) = catalog.timescale.as_mut() {
            ts.hypertables.insert(
                "Metric".into(),
                HypertableState {
                    table: "Metric".into(),
                    time_column: "time".into(),
                    chunk_interval: PgInterval::new(0, 1, 0),
                    space: None,
                    columnstore: None,
                    retention: None,
                },
            );
            ts.aggregates.insert(
                "HourlyMetric".into(),
                AggregateState {
                    view: "HourlyMetric".into(),
                    source: "Metric".into(),
                    sql: None,
                    materialized_only: true,
                    policy: Some(AggregatePolicy {
                        start_offset: Some(PgInterval::new(0, 3, 0)),
                        end_offset: Some(PgInterval::new(0, 0, 3_600_000_000)),
                        schedule_interval: PgInterval::new(0, 0, 3_600_000_000),
                    }),
                },
            );
        }
        let source = DiffSource {
            schema: source_schema,
            catalog: Some(catalog),
            canonical: None,
            migrated_extensions: None,
            view_dependencies: None,
            view_definitions: None,
        };
        let generated = generate_migration_sql(&target, Some(source), &pg_config(), false).unwrap();
        assert!(!generated.has_statements, "sql: {}", generated.sql);
        assert!(generated.skipped.is_empty());
        assert_eq!(generated.warnings.len(), 1, "{:?}", generated.warnings);
        assert!(
            generated.warnings[0].contains("not created by Prax"),
            "{:?}",
            generated.warnings
        );
    }

    // -- honest-error paths ---------------------------------------------------

    #[tokio::test]
    async fn test_apply_migration_fails_without_executor() {
        let dir = tempfile::tempdir().unwrap();
        let migration_path = dir.path().join("20240101000000_init");
        std::fs::create_dir_all(&migration_path).unwrap();
        std::fs::write(migration_path.join("up.sql"), "CREATE TABLE t (id INT);").unwrap();

        let result = apply_migration(&migration_path, &Config::default()).await;

        match result {
            Err(CliError::Migration(msg)) => {
                assert!(
                    msg.contains("not yet implemented"),
                    "unexpected message: {msg}"
                );
            }
            other => panic!("expected CliError::Migration, got {other:?}"),
        }

        // The .applied marker must NOT be written for work that was not done.
        assert!(!migration_path.join(".applied").exists());
    }

    #[tokio::test]
    async fn test_apply_migration_missing_file() {
        let dir = tempfile::tempdir().unwrap();

        match apply_migration(dir.path(), &Config::default()).await {
            Err(CliError::Migration(msg)) => assert!(msg.contains("not found")),
            other => panic!("expected CliError::Migration, got {other:?}"),
        }
    }

    // -- deploy / reset / resolve ---------------------------------------------

    /// Same-second runs never collide: a second migration (same name or
    /// not) gets the next free second as its id, and an existing directory
    /// is never overwritten.
    #[test]
    fn create_migration_never_reuses_an_id_or_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let now = time::macros::datetime!(2026-01-02 03:04:05 UTC);
        let first = create_migration_at(dir.path(), "init", "SELECT 1;", None, now, &[]).unwrap();
        let same = create_migration_at(dir.path(), "init", "SELECT 2;", None, now, &[]).unwrap();
        let other = create_migration_at(dir.path(), "other", "SELECT 3;", None, now, &[]).unwrap();
        let name = |p: &Path| p.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(name(&first), "20260102030405_init");
        assert_eq!(name(&same), "20260102030406_init");
        assert_eq!(name(&other), "20260102030407_other");
        assert_eq!(
            std::fs::read_to_string(first.join("up.sql")).unwrap(),
            "SELECT 1;"
        );
        // An id taken by a directory of any name is skipped too.
        std::fs::create_dir(dir.path().join("20260102030408_manual")).unwrap();
        let next = create_migration_at(dir.path(), "x", "SELECT 4;", None, now, &[]).unwrap();
        assert_eq!(name(&next), "20260102030409_x");
    }

    /// An id the event log records (a migration removed from disk after it
    /// failed, or one applied from another checkout) is never reused.
    #[test]
    fn create_migration_avoids_ids_in_the_event_log() {
        let dir = tempfile::tempdir().unwrap();
        let now = time::macros::datetime!(2026-01-02 03:04:05 UTC);
        let reserved = ["20260102030405".to_string(), "20260102030406".to_string()];
        let path =
            create_migration_at(dir.path(), "init", "SELECT 1;", None, now, &reserved).unwrap();
        assert_eq!(
            path.file_name().unwrap().to_string_lossy(),
            "20260102030407_init"
        );
    }

    #[test]
    fn create_migration_writes_up_and_down_sql() {
        let dir = tempfile::tempdir().unwrap();
        let path = create_migration(
            dir.path(),
            "init",
            "CREATE TABLE t();",
            Some("DROP TABLE t;"),
            &[],
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(path.join("up.sql")).unwrap(),
            "CREATE TABLE t();"
        );
        assert_eq!(
            std::fs::read_to_string(path.join("down.sql")).unwrap(),
            "DROP TABLE t;"
        );
        assert!(!path.join("migration.sql").exists());

        let path = create_migration(dir.path(), "other", "SELECT 1;", None, &[]).unwrap();
        assert!(path.join("up.sql").exists());
        assert!(!path.join("down.sql").exists());
    }

    fn sqlite_config() -> Config {
        let mut config = Config::default();
        config.database.provider = "sqlite".to_string();
        config
    }

    #[test]
    fn non_postgres_provider_is_refused_with_a_consistent_message() {
        for cmd in ["deploy", "reset", "resolve", "rollback", "history"] {
            match require_postgres(cmd, &sqlite_config()) {
                Err(CliError::Command(msg)) => assert!(
                    msg.starts_with(&format!(
                        "only PostgreSQL is supported by `prax migrate {cmd}`"
                    )),
                    "{msg}"
                ),
                other => panic!("expected CliError::Command, got {other:?}"),
            }
        }
        #[cfg(feature = "postgres")]
        assert!(require_postgres("deploy", &Config::default()).is_ok());
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn reset_checks_provider_before_host() {
        let err = reset_preflight(&sqlite_config(), "postgres://db.example.com/x", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("only PostgreSQL"), "{err}");
        assert!(!err.contains("--force-remote"), "{err}");
        let err = reset_preflight(&Config::default(), "postgres://db.example.com/x", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("--force-remote"), "{err}");
    }

    #[test]
    fn dev_introspection_excludes_tracking_tables_and_adoption_target() {
        let mut config = pg_config();
        let introspection = dev_introspection_config(&config);
        for table in [
            "_prax_migrations",
            "_prax_migrations_legacy",
            "_prax_migrations_v1_backup",
        ] {
            assert!(!introspection.should_include_table(table), "{table}");
        }
        assert_eq!(introspection.database_schema, "public");

        config.migrate.schema = Some("app".to_string());
        config.migrate.adopt = Some(
            toml::from_str(
                "legacy_table = \"_prax_migrations\"\nkey_column = \"filename\"\n\
                 rename_to = \"old_tracking\"\nexpected_entries_file = \"x.txt\"\n\
                 baseline = \"20260101000000\"\n",
            )
            .unwrap(),
        );
        let introspection = dev_introspection_config(&config);
        assert!(!introspection.should_include_table("old_tracking"));
        assert!(!introspection.should_include_table("_prax_migrations_v1_backup"));
        assert!(!introspection.should_include_table("_prax_migrations_legacy"));
        // A V1 table configured as the legacy table is upgraded to
        // `<legacy_table>_v1_backup`.
        config.migrate.adopt = Some(
            toml::from_str(
                "legacy_table = \"old_v1\"\nkey_column = \"filename\"\n\
                 expected_entries_file = \"x.txt\"\nbaseline = \"20260101000000\"\n",
            )
            .unwrap(),
        );
        assert!(!dev_introspection_config(&config).should_include_table("old_v1_v1_backup"));
        assert!(introspection.should_include_table("users"));
        assert_eq!(introspection.database_schema, "app");
    }

    #[test]
    fn dev_introspects_the_configured_schema() {
        let mut config = pg_config();
        let url = "postgres://u:p@localhost/db";
        assert_eq!(
            dev_introspection_options(&config, url).schema.as_deref(),
            Some("public")
        );
        config.migrate.schema = Some("app".to_string());
        assert_eq!(
            dev_introspection_options(&config, url).schema.as_deref(),
            Some("app")
        );
        // MySQL keeps scoping to the URL's database.
        config.database.provider = "mysql".to_string();
        assert_eq!(
            dev_introspection_options(&config, "mysql://u:p@localhost/shop")
                .schema
                .as_deref(),
            Some("shop")
        );
    }

    #[test]
    fn migrate_schema_prefers_migrate_then_migrations_then_public() {
        let mut config = Config::default();
        assert_eq!(migrate_schema(&config), "public");
        config.migrations.schema = Some("legacy".to_string());
        assert_eq!(migrate_schema(&config), "legacy");
        config.migrate.schema = Some("app".to_string());
        assert_eq!(migrate_schema(&config), "app");
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn adoption_baseline_accepts_directory_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("prax")).unwrap();
        std::fs::write(dir.path().join("prax/e.txt"), "a\n\n b \n").unwrap();
        let config: Config = toml::from_str(
            "[migrate.adopt]\nlegacy_table = \"t\"\nkey_column = \"k\"\n\
             expected_entries_file = \"prax/e.txt\"\nbaseline = \"20261216000000_baseline\"\n",
        )
        .unwrap();
        let adoption = pg::adoption(dir.path(), &config).unwrap().unwrap();
        assert_eq!(adoption.baseline_id, "20261216000000");
        assert_eq!(adoption.expected_entries.len(), 2);
    }

    #[test]
    fn reset_refuses_remote_host() {
        let err = ensure_reset_allowed("postgres://db.example.com/x", false).unwrap_err();
        assert!(err.to_string().contains("--force-remote"), "{err}");
        assert!(ensure_reset_allowed("postgres://db.example.com/x", true).is_ok());
    }

    #[test]
    fn reset_allows_local_hosts() {
        for url in [
            "postgres://u:p@localhost/x",
            "postgres://u:p@127.0.0.1:5432/x",
            "postgres://u:p@[::1]/x",
            "postgres://u@%2Fvar%2Frun%2Fpostgresql/x",
            "postgres:///x?host=/var/run/postgresql",
        ] {
            assert!(ensure_reset_allowed(url, false).is_ok(), "{url}");
        }
    }

    #[test]
    fn reset_refuses_unparseable_and_lookalike_hosts() {
        for url in [
            "not a url",
            "postgres://localhost.example.com/x",
            "postgres://u@db.example.com/x?host=localhost",
        ] {
            assert!(ensure_reset_allowed(url, false).is_err(), "{url}");
        }
    }

    #[tokio::test]
    async fn test_run_resolve_requires_exactly_one_flag() {
        for (applied, rolled_back, checksum, removed) in [
            (false, false, false, false),
            (true, true, false, false),
            (true, false, true, false),
            (false, true, true, false),
            (false, false, true, true),
        ] {
            let args = crate::cli::MigrateResolveArgs {
                migration: "m".to_string(),
                applied,
                rolled_back,
                checksum,
                removed,
                reason: None,
            };
            match run_resolve(args).await {
                Err(CliError::Command(msg)) => assert!(
                    msg.contains(
                        "exactly one of --applied, --rolled-back, --checksum or --removed"
                    ),
                    "{msg}"
                ),
                other => panic!("expected CliError::Command, got {other:?}"),
            }
        }
    }

    #[test]
    fn reset_warning_names_the_event_log_schema_and_its_limits() {
        let w = reset_warning("app");
        assert!(w.contains("drop schema \"app\" with CASCADE"), "{w}");
        assert!(w.contains("`_prax_migrations` event log"), "{w}");
        assert!(w.contains("[migrate].schema"), "{w}");
        assert!(w.contains("other schemas"), "{w}");
        assert!(w.contains("search_path"), "{w}");
    }

    /// A build without the `postgres` feature tells a PostgreSQL project
    /// to rebuild, for every command including `status`.
    #[cfg(not(feature = "postgres"))]
    #[test]
    fn postgres_project_without_the_feature_is_told_to_rebuild() {
        for cmd in [
            "deploy", "reset", "resolve", "rollback", "history", "status",
        ] {
            match require_postgres(cmd, &Config::default()) {
                Err(CliError::Command(msg)) => {
                    assert!(msg.contains("rebuild with `--features postgres`"), "{msg}");
                }
                other => panic!("expected CliError::Command, got {other:?}"),
            }
        }
        let err = reset_preflight(&Config::default(), "postgres://localhost/x", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("rebuild with `--features postgres`"), "{err}");
    }

    /// `migrate status` on a PostgreSQL project without the feature fails
    /// instead of reading marker files.
    #[cfg(not(feature = "postgres"))]
    #[tokio::test]
    async fn status_does_not_fall_back_to_marker_files_for_postgres() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(CONFIG_FILE_NAME),
            "[database]\nprovider = \"postgresql\"\nurl = \"postgres://localhost/x\"\n",
        )
        .unwrap();
        match run_status_in(dir.path()).await {
            Err(CliError::Command(msg)) => {
                assert!(msg.contains("rebuild with `--features postgres`"), "{msg}");
            }
            other => panic!("expected CliError::Command, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_run_diff_from_migration_unsupported() {
        let args = crate::cli::MigrateDiffArgs {
            schema: None,
            output: None,
            from_migration: Some("20240101000000_init".to_string()),
            from_empty: false,
            allow_destructive: false,
        };

        match run_diff(args).await {
            Err(CliError::Migration(msg)) => {
                assert!(
                    msg.contains("--from-migration"),
                    "unexpected message: {msg}"
                );
            }
            other => panic!("expected CliError::Migration, got {other:?}"),
        }
    }
}
