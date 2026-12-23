mod common;

use axum::http::{Method, StatusCode};
use common::TestApp;
use entitle_server::cleanup::delete_old;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

async fn left(db: &PgPool, sql: &'static str) -> Vec<String> {
    sqlx::query_scalar(sql).fetch_all(db).await.unwrap()
}

#[sqlx::test(migrator = "entitle_server::MIGRATOR")]
async fn old_finished_deliveries_are_deleted(db: PgPool) {
    let app = TestApp::new(db).await;
    sqlx::query(
        "WITH endpoint AS (
            INSERT INTO webhook_endpoints (id, project_id, url, sealed_secret)
            VALUES (gen_random_uuid(), $1, 'http://127.0.0.1:9/hook', '') RETURNING id
         )
         INSERT INTO outbox (id, endpoint_id, event_id, event_type, payload, status, created_at,
            next_attempt_at, delivered_at)
         SELECT gen_random_uuid(), endpoint.id, gen_random_uuid(), name, '{}', status,
            now() - interval '1 year', now() - attempted * interval '1 day',
            now() - delivered * interval '1 day'
         FROM endpoint, (VALUES
            ('delivered 29', 'delivered', 200, 29),
            ('delivered 31', 'delivered', 200, 31),
            ('failed 89', 'failed', 89, NULL),
            ('failed 91', 'failed', 91, NULL),
            ('pending', 'pending', 200, NULL)
         ) AS t(name, status, attempted, delivered)",
    )
    .bind(app.project)
    .execute(&app.db)
    .await
    .unwrap();

    delete_old(&app.db).await.unwrap();
    assert_eq!(
        left(&app.db, "SELECT event_type FROM outbox ORDER BY 1").await,
        ["delivered 29", "failed 89", "pending"]
    );
}

#[sqlx::test(migrator = "entitle_server::MIGRATOR")]
async fn old_store_events_are_deleted_in_batches(db: PgPool) {
    let app = TestApp::new(db).await;
    sqlx::query(
        "INSERT INTO store_events (project_id, store, event_id, received_at)
         SELECT $1, 'creem', 'old ' || n, now() - interval '91 days' FROM generate_series(1, 5001) n
         UNION ALL SELECT $1, 'creem', 'recent', now() - interval '89 days'",
    )
    .bind(app.project)
    .execute(&app.db)
    .await
    .unwrap();

    // A row in use is left for the next run, without waiting for it.
    let mut busy = app.db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM store_events WHERE event_id = 'old 7' FOR UPDATE")
        .execute(&mut *busy)
        .await
        .unwrap();
    delete_old(&app.db).await.unwrap();
    let events = "SELECT event_id FROM store_events ORDER BY 1";
    assert_eq!(left(&app.db, events).await, ["old 7", "recent"]);

    busy.rollback().await.unwrap();
    delete_old(&app.db).await.unwrap();
    assert_eq!(left(&app.db, events).await, ["recent"]);
}

#[sqlx::test(migrator = "entitle_server::MIGRATOR")]
async fn a_retry_of_a_delivery_that_is_being_deleted_is_not_confirmed(db: PgPool) {
    let app = TestApp::new(db).await;
    let id: Uuid = sqlx::query_scalar(
        "WITH endpoint AS (
            INSERT INTO webhook_endpoints (id, project_id, url, sealed_secret)
            VALUES (gen_random_uuid(), $1, 'http://127.0.0.1:9/hook', '') RETURNING id
         )
         INSERT INTO outbox (id, endpoint_id, event_id, event_type, payload, status)
         SELECT gen_random_uuid(), id, gen_random_uuid(), 'renewal', '{}', 'failed' FROM endpoint
         RETURNING id",
    )
    .bind(app.project)
    .fetch_one(&app.db)
    .await
    .unwrap();

    let mut cleanup = app.db.begin().await.unwrap();
    sqlx::query("DELETE FROM outbox")
        .execute(&mut *cleanup)
        .await
        .unwrap();
    let path = format!(
        "/admin/v1/projects/{}/webhooks/deliveries/{id}/retry",
        app.project
    );
    let (retry, ()) = tokio::join!(app.admin(Method::POST, &path, Value::Null), async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        cleanup.commit().await.unwrap();
    });
    assert_eq!(retry.0, StatusCode::NOT_FOUND);
}
