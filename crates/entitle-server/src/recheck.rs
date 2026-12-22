//! Asks the store about subscriptions whose access ended without word from it, so
//! that a missed renewal notification does not lock out a paying customer.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use entitle_core::{AdapterError, ProjectId, Store};
use sqlx::{FromRow, PgPool};
use tokio::sync::watch;
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::adapters::Adapters;
use crate::crypto::Cipher;
use crate::db::parse_enum;
use crate::error::ApiError;
use crate::purchases::{self, Source, apply_snapshot};

const POLL: Duration = Duration::from_secs(60);
/// Time for the store's own notification to arrive before the first check. Later
/// checks wait as long as the subscription has been lapsed, up to [`MAX_INTERVAL`].
const FIRST_CHECK: Duration = Duration::from_secs(5 * 60);
const MAX_INTERVAL: Duration = Duration::from_secs(24 * 3600);
/// Apple retries a failed renewal for up to 60 days, longer than Google and Creem.
const GIVE_UP: Duration = Duration::from_secs(60 * 24 * 3600);
/// How long an `expired` Creem subscription is checked. Creem goes on retrying the
/// payment but does not document for how long.
const CREEM_EXPIRED: Duration = Duration::from_secs(30 * 24 * 3600);
/// Subscriptions checked per project and store in one round.
const BATCH: i64 = 100;
/// After this long, a project and store's remaining checks wait for the next round, so
/// that a slow store does not hold up the others.
const ROUND: Duration = Duration::from_secs(60);
/// Limit for one check, which can take several store API calls.
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
/// Limit for each wait on a purchase that another transaction is changing.
const LOCK_TIMEOUT: &str = "SET LOCAL lock_timeout = '10s'";

#[derive(FromRow)]
struct Lapsed {
    id: Uuid,
    project_id: Uuid,
    store: String,
    original_transaction_id: String,
    updated_at: DateTime<Utc>,
}

/// Checks every subscription that is due once, and returns how many were checked. Does
/// nothing while another instance does.
///
/// Projects and stores are checked side by side, so a store that hangs or rejects
/// the credentials does not use up the time of the others.
pub async fn check_due(
    db: &PgPool,
    cipher: &Arc<Cipher>,
    adapters: &Adapters,
) -> anyhow::Result<usize> {
    let mut round = db.begin().await?;
    let alone: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended('recheck', 0))")
            .fetch_one(&mut *round)
            .await?;
    if !alone {
        return Ok(0);
    }
    // `expired` is not final for Creem. For Apple and Google only the customer can
    // resubscribe, and the app syncs that purchase.
    let due: Vec<Lapsed> = sqlx::query_as(
        "WITH lapsed AS (
            SELECT id, project_id, store, original_transaction_id, checked_at, updated_at,
                CASE WHEN status = 'grace_period'
                    THEN COALESCE(grace_period_expires_at, expires_at)
                    ELSE expires_at END AS ended_at
            FROM purchases
            WHERE kind = 'subscription' AND status NOT IN ('refunded', 'revoked')
              AND (status <> 'expired'
                OR (store = 'creem' AND expires_at > now() - make_interval(secs => $5)))
              AND expires_at <= now() AND expires_at > now() - make_interval(secs => $3)
         ), scheduled AS (
            SELECT *, CASE WHEN checked_at >= ended_at
                THEN checked_at + LEAST(
                    GREATEST(checked_at - ended_at, make_interval(secs => $1)),
                    make_interval(secs => $2))
                ELSE ended_at + make_interval(secs => $1) END AS due_at
            FROM lapsed
         ), due AS (
            SELECT *, row_number() OVER (
                PARTITION BY project_id, store ORDER BY due_at, id
            ) AS position
            FROM scheduled
            WHERE due_at <= now()
              AND EXISTS (SELECT 1 FROM store_credentials c
                WHERE c.project_id = scheduled.project_id AND c.store = scheduled.store)
         )
         SELECT id, project_id, store, original_transaction_id, updated_at FROM due
         WHERE position <= $4 ORDER BY position",
    )
    .bind(FIRST_CHECK.as_secs_f64())
    .bind(MAX_INTERVAL.as_secs_f64())
    .bind(GIVE_UP.as_secs_f64())
    .bind(BATCH)
    .bind(CREEM_EXPIRED.as_secs_f64())
    .fetch_all(db)
    .await?;

    let mut groups: BTreeMap<(Uuid, String), Vec<Lapsed>> = BTreeMap::new();
    for l in due {
        groups
            .entry((l.project_id, l.store.clone()))
            .or_default()
            .push(l);
    }
    let mut tasks = JoinSet::new();
    for group in groups.into_values() {
        let (db, cipher, adapters) = (db.clone(), cipher.clone(), adapters.clone());
        tasks.spawn(async move { check_group(&db, &cipher, &adapters, &group).await });
    }
    let mut checked = 0;
    while let Some(group) = tasks.join_next().await {
        match group {
            Ok(n) => checked += n,
            Err(error) => tracing::error!(%error, "subscription check task failed"),
        }
    }
    round.commit().await?;
    Ok(checked)
}

/// Checks lapsed subscriptions of one project and store, one after the other.
async fn check_group(db: &PgPool, cipher: &Cipher, adapters: &Adapters, group: &[Lapsed]) -> usize {
    let started = Instant::now();
    let mut checked = 0;
    for l in group {
        if started.elapsed() > ROUND {
            break;
        }
        match check(db, cipher, adapters, l).await {
            Ok(true) => checked += 1,
            Ok(false) => {}
            Err(error) => {
                checked += 1;
                // Not the transaction id: for Google that is the purchase token.
                tracing::warn!(purchase_id = %l.id, store = %l.store, %error, "subscription check failed");
                // The other subscriptions would fail too: try the next one next round.
                if matches!(
                    error,
                    ApiError::Adapter(AdapterError::Upstream(_) | AdapterError::Credentials(_))
                ) {
                    break;
                }
            }
        }
    }
    checked
}

/// Checks one subscription. `false` if it was updated since it was selected. An
/// interrupted check leaves no trace, so it is repeated right away; a failed one waits.
async fn check(
    db: &PgPool,
    cipher: &Cipher,
    adapters: &Adapters,
    l: &Lapsed,
) -> Result<bool, ApiError> {
    let still_due: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM purchases
         WHERE id = $1 AND updated_at = $2)",
    )
    .bind(l.id)
    .bind(l.updated_at)
    .fetch_one(db)
    .await?;
    if !still_due {
        return Ok(false);
    }
    if let Err(error) = refresh(db, cipher, adapters, l).await {
        let mut tx = db.begin().await?;
        sqlx::query(LOCK_TIMEOUT).execute(&mut *tx).await?;
        // Unless a notification changed it meanwhile: then the next round decides anew.
        sqlx::query("UPDATE purchases SET checked_at = now() WHERE id = $1 AND updated_at = $2")
            .bind(l.id)
            .bind(l.updated_at)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Err(error);
    }
    Ok(true)
}

/// Applies the store's current state of one subscription and marks it checked.
async fn refresh(
    db: &PgPool,
    cipher: &Cipher,
    adapters: &Adapters,
    l: &Lapsed,
) -> Result<(), ApiError> {
    let project = ProjectId(l.project_id);
    let store: Store = parse_enum(&l.store)?;
    let fetch = adapters.fetch_purchases(db, cipher, project, store, &l.original_transaction_id);
    let snapshots = tokio::time::timeout(CHECK_TIMEOUT, fetch)
        .await
        .map_err(|_| AdapterError::Upstream("timed out".into()))??;

    let mut tx = db.begin().await?;
    sqlx::query(LOCK_TIMEOUT).execute(&mut *tx).await?;
    purchases::lock(&mut tx, project, store, &l.original_transaction_id).await?;
    // Meanwhile a notification may have brought newer state than the one fetched, or the
    // customer was erased: neither may be undone, and the next round decides anew.
    let unchanged: Option<(Uuid,)> =
        sqlx::query_as("SELECT id FROM purchases WHERE id = $1 AND updated_at = $2 FOR UPDATE")
            .bind(l.id)
            .bind(l.updated_at)
            .fetch_optional(&mut *tx)
            .await?;
    if unchanged.is_some() {
        let now = Utc::now();
        // Google also returns the purchase this one replaced, which was not selected.
        for s in snapshots
            .iter()
            .filter(|s| s.original_transaction_id == l.original_transaction_id)
        {
            apply_snapshot(&mut tx, project, s, Source::Notification, now).await?;
        }
        sqlx::query("UPDATE purchases SET checked_at = now() WHERE id = $1")
            .bind(l.id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Runs [`check_due`] every [`POLL`] until `shutdown` flips to `true`. A round in
/// progress is dropped then: each check commits on its own and can be repeated.
pub async fn run_worker(
    db: PgPool,
    cipher: Arc<Cipher>,
    adapters: Adapters,
    mut shutdown: watch::Receiver<bool>,
) {
    tracing::info!("subscription check worker started");
    let rounds = async {
        loop {
            match check_due(&db, &cipher, &adapters).await {
                Ok(0) => {}
                Ok(checked) => tracing::info!(checked, "checked lapsed subscriptions"),
                Err(error) => tracing::error!(?error, "subscription check round failed"),
            }
            tokio::time::sleep(POLL).await;
        }
    };
    tokio::select! {
        () = rounds => {}
        _ = shutdown.wait_for(|stop| *stop) => {}
    }
    tracing::info!("subscription check worker stopped");
}
