//! Deletes finished webhook deliveries and ids of processed store notifications once
//! they are old, so that these tables do not grow forever.

use std::time::Duration;

use sqlx::PgPool;
use tokio::sync::watch;

const INTERVAL: Duration = Duration::from_secs(6 * 3600);
/// How long failed deliveries are kept and store events are accepted. Stores resend a
/// notification for days, at most weeks.
pub const KEEP_DAYS: i32 = 90;
/// Rows deleted per statement, so that each holds its locks only briefly.
const BATCH: i64 = 5000;

/// `SKIP LOCKED`: a login or an erasure may be changing the same rows. A failed delivery
/// counts from its last attempt, which a manual retry renews. Pending ones stay.
const DELIVERIES: &str = "DELETE FROM outbox WHERE id IN (
    SELECT id FROM outbox
    WHERE (status = 'delivered' AND delivered_at < now() - interval '30 days')
       OR (status = 'failed' AND next_attempt_at < now() - make_interval(days => $2))
    LIMIT $1 FOR UPDATE SKIP LOCKED)";
/// Ids are kept a day longer than events are accepted: the store's clock may be ahead.
const STORE_EVENTS: &str = "DELETE FROM store_events WHERE (project_id, store, event_id) IN (
    SELECT project_id, store, event_id FROM store_events
    WHERE received_at < now() - make_interval(days => $2 + 1)
    LIMIT $1 FOR UPDATE SKIP LOCKED)";

/// Deletes everything that is old enough.
pub async fn delete_old(db: &PgPool) -> sqlx::Result<()> {
    for (table, delete) in [("outbox", DELIVERIES), ("store_events", STORE_EVENTS)] {
        let mut total = 0;
        loop {
            let deleted = sqlx::query(delete)
                .bind(BATCH)
                .bind(KEEP_DAYS)
                .execute(db)
                .await?
                .rows_affected();
            total += deleted;
            if deleted < BATCH as u64 {
                break;
            }
        }
        if total > 0 {
            tracing::info!(table, rows = total, "deleted old rows");
        }
    }
    Ok(())
}

/// Cleans up on start and every [`INTERVAL`] until `shutdown` flips to `true`.
pub async fn run_worker(db: PgPool, mut shutdown: watch::Receiver<bool>) {
    let work = async {
        loop {
            if let Err(error) = delete_old(&db).await {
                tracing::warn!(?error, "cleanup failed");
            }
            tokio::time::sleep(INTERVAL).await;
        }
    };
    tracing::info!("cleanup worker started");
    tokio::select! {
        () = work => {}
        _ = shutdown.wait_for(|stop| *stop) => {}
    }
    tracing::info!("cleanup worker stopped");
}
