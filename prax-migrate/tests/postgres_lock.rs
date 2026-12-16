//! PRAX_E2E-gated tests for the Postgres advisory lock.
#![cfg(feature = "postgres")]

use std::time::Duration;

use prax_migrate::postgres::pg_advisory_lock;
use prax_postgres::PgConfig;

fn e2e_config() -> Option<PgConfig> {
    if std::env::var("PRAX_E2E").ok().as_deref() != Some("1") {
        return None;
    }
    let url = std::env::var("POSTGRES_URL").unwrap_or_else(|_| {
        "postgres://prax:prax_test_password@localhost:5432/prax_test".to_owned()
    });
    Some(PgConfig::from_url(url).expect("parse POSTGRES_URL"))
}

fn random_key() -> i64 {
    uuid::Uuid::new_v4().as_u128() as i64
}

#[tokio::test]
async fn second_lock_waits_until_first_dropped() {
    let Some(cfg) = e2e_config() else {
        return;
    };
    let key = random_key();
    let a = pg_advisory_lock(&cfg, key).await.expect("lock A");

    let cfg_b = cfg.clone();
    let mut b = tokio::spawn(async move { pg_advisory_lock(&cfg_b, key).await });

    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut b)
            .await
            .is_err(),
        "B must still be waiting while A holds the lock"
    );

    drop(a);
    let lock_b = tokio::time::timeout(Duration::from_secs(2), b)
        .await
        .expect("B acquires within 2s")
        .expect("join")
        .expect("lock B");
    assert_eq!(lock_b.id(), key);
}

#[tokio::test]
async fn lock_released_when_client_dropped_without_unlock() {
    let Some(cfg) = e2e_config() else {
        return;
    };
    let key = random_key();
    let a = pg_advisory_lock(&cfg, key).await.expect("lock A");
    drop(a); // no explicit pg_advisory_unlock

    let b = tokio::time::timeout(Duration::from_secs(2), pg_advisory_lock(&cfg, key))
        .await
        .expect("lock is free after the session closed")
        .expect("lock B");
    drop(b);
}

#[tokio::test]
async fn lock_wait_ignores_configured_statement_timeout() {
    let Some(base) = e2e_config() else {
        return;
    };
    let mut cfg = base;
    cfg.statement_timeout = Some(Duration::from_millis(200));
    let key = random_key();
    let a = pg_advisory_lock(&cfg, key).await.expect("lock A");

    let cfg_b = cfg.clone();
    let mut b = tokio::spawn(async move { pg_advisory_lock(&cfg_b, key).await });

    assert!(
        tokio::time::timeout(Duration::from_millis(600), &mut b)
            .await
            .is_err(),
        "B must keep waiting past statement_timeout, not error with 57014"
    );

    drop(a);
    tokio::time::timeout(Duration::from_secs(2), b)
        .await
        .expect("B acquires within 2s")
        .expect("join")
        .expect("lock B");
}

#[tokio::test]
async fn idle_lock_session_survives_idle_session_timeout() {
    let Some(base) = e2e_config() else {
        return;
    };
    let mut cfg = base;
    cfg.options
        .push(("idle_session_timeout".to_string(), "200ms".to_string()));
    let key = random_key();
    let a = pg_advisory_lock(&cfg, key).await.expect("lock A");

    // Longer than idle_session_timeout: the server would end A's session.
    tokio::time::sleep(Duration::from_millis(600)).await;

    let cfg_b = cfg.clone();
    let mut b = tokio::spawn(async move { pg_advisory_lock(&cfg_b, key).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut b)
            .await
            .is_err(),
        "A's idle lock session must survive idle_session_timeout"
    );

    drop(a);
    tokio::time::timeout(Duration::from_secs(2), b)
        .await
        .expect("B acquires within 2s")
        .expect("join")
        .expect("lock B");
}
