//! Fixtures shared by the PRAX_E2E-gated Postgres tests.
#![allow(dead_code)]

/// Drops a test schema or role when it goes out of scope, including when the
/// test panics, so a failed test leaves nothing behind.
///
/// `Drop` cannot be async and may run inside (or outside) a Tokio runtime,
/// so the cleanup runs on a new thread with its own runtime, and `Drop`
/// waits for it. Errors are ignored: the object may already be gone.
pub struct DropGuard {
    url: String,
    sql: String,
}

impl DropGuard {
    /// Drop schema `name` (with `CASCADE`).
    pub fn schema(url: &str, name: &str) -> Self {
        Self {
            url: url.to_owned(),
            sql: format!("DROP SCHEMA IF EXISTS {} CASCADE", quote(name)),
        }
    }

    /// Drop role `name`, with everything it owns and every privilege granted
    /// to it in this database (including database-level grants).
    pub fn role(url: &str, name: &str) -> Self {
        let literal = name.replace('\'', "''");
        let ident = quote(name).replace('\'', "''");
        Self {
            url: url.to_owned(),
            sql: format!(
                "DO $$ BEGIN \
                   IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{literal}') THEN \
                     EXECUTE 'DROP OWNED BY {ident}'; \
                     EXECUTE 'DROP ROLE {ident}'; \
                   END IF; \
                 END $$"
            ),
        }
    }
}

fn quote(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

impl Drop for DropGuard {
    fn drop(&mut self) {
        let url = std::mem::take(&mut self.url);
        let sql = std::mem::take(&mut self.sql);
        let _ = std::thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async move {
                let Ok(config) = prax_postgres::PgConfig::from_url(url) else {
                    return;
                };
                if let Ok(client) = prax_postgres::connect_standalone(&config).await {
                    let _ = client.batch_execute(&sql).await;
                }
            });
        })
        .join();
    }
}
