mod common;

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use chrono::{Duration, Utc};
use common::TestApp;
use entitle_core::testing::sub;
use entitle_core::{CustomerId, Money, PurchaseKind, PurchaseSnapshot, PurchaseStatus, Store};
use entitle_server::Adapters;
use entitle_server::recheck::check_due;
use serde_json::json;
use sqlx::PgPool;

async fn check(app: &TestApp) -> usize {
    let adapters = Adapters {
        creem: app.fakes.creem.clone(),
        apple: app.fakes.apple.clone(),
        google: app.fakes.google.clone(),
    };
    check_due(&app.db, &Arc::new(common::cipher()), &adapters)
        .await
        .unwrap()
}

/// A project with a webhook endpoint (so events are queued) and the customer `alice`.
async fn setup(db: PgPool) -> (TestApp, CustomerId) {
    let app = TestApp::new(db).await;
    let (s, _) = app
        .admin(
            Method::POST,
            &format!("/admin/v1/projects/{}/webhooks", app.project),
            json!({"url": "http://127.0.0.1:9/hook"}),
        )
        .await;
    assert!(s.is_success());
    let info = app.customer("alice").await;
    let alice = info["customer_id"].as_str().unwrap().parse().unwrap();
    (app, CustomerId(alice))
}

/// Alice's monthly App Store subscription, whose period ended `ago`.
fn lapsed(alice: CustomerId, id: &str, ago: Duration) -> PurchaseSnapshot {
    let end = Utc::now() - ago;
    let mut s = sub(
        Store::AppStore,
        "pro_monthly",
        end - Duration::days(30),
        Some(end),
    );
    s.original_transaction_id = id.into();
    s.customer_ref = Some(alice);
    s
}

fn renewed(old: &PurchaseSnapshot) -> PurchaseSnapshot {
    let mut s = old.clone();
    s.store_transaction_id = "renewal".into();
    s.expires_at = Some(old.expires_at.unwrap() + Duration::days(30));
    s.as_of = Utc::now();
    s
}

fn fetched(app: &TestApp) -> Vec<String> {
    app.fakes.apple.fetched.lock().unwrap().clone()
}

async fn events(app: &TestApp) -> Vec<String> {
    sqlx::query_scalar("SELECT event_type FROM outbox ORDER BY created_at, event_type")
        .fetch_all(&app.db)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "entitle_server::MIGRATOR")]
async fn a_missed_renewal_restores_access(db: PgPool) {
    let (app, alice) = setup(db).await;
    let old = lapsed(alice, "1", Duration::hours(1));
    app.notify("apple", "n1", vec![old.clone()]).await;
    assert!(app.customer("alice").await["entitlements"]["pro"].is_null());

    app.fakes
        .apple
        .fetch
        .lock()
        .unwrap()
        .insert("1".into(), vec![renewed(&old)]);
    assert_eq!(check(&app).await, 1);
    assert!(app.customer("alice").await["entitlements"]["pro"].is_object());
    assert_eq!(events(&app).await, ["initial_purchase", "renewal"]);
    assert_eq!(check(&app).await, 0, "the new period has not ended");

    // The renewal notification arrives after all: nothing is announced twice.
    let status = app.notify("apple", "n2", vec![renewed(&old)]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(events(&app).await.len(), 2);
}

#[sqlx::test(migrator = "entitle_server::MIGRATOR")]
async fn an_ended_subscription_is_recorded_once(db: PgPool) {
    let (app, alice) = setup(db).await;
    let old = lapsed(alice, "1", Duration::hours(1));
    app.notify("apple", "n1", vec![old.clone()]).await;
    let mut ended = old;
    ended.status = PurchaseStatus::Expired;
    ended.auto_renew = false;
    ended.as_of = Utc::now();
    app.fakes
        .apple
        .fetch
        .lock()
        .unwrap()
        .insert("1".into(), vec![ended]);
    assert_eq!(check(&app).await, 1);
    assert_eq!(events(&app).await, ["initial_purchase", "expiration"]);
    sqlx::query("UPDATE purchases SET checked_at = NULL")
        .execute(&app.db)
        .await
        .unwrap();
    assert_eq!(check(&app).await, 0, "expired is final for Apple");
}

#[sqlx::test(migrator = "entitle_server::MIGRATOR")]
async fn creem_can_still_collect_an_expired_subscription(db: PgPool) {
    let (app, alice) = setup(db).await;
    let mut old = lapsed(alice, "sub_1", Duration::hours(1));
    old.store = Store::Creem;
    old.product_id = "prod_pro".into();
    old.status = PurchaseStatus::Expired;
    old.auto_renew = false;
    let mut given_up = lapsed(alice, "sub_2", Duration::days(31));
    given_up.store = Store::Creem;
    given_up.status = PurchaseStatus::Expired;
    app.notify("creem", "n1", vec![old.clone(), given_up]).await;
    let mut paid = renewed(&old);
    paid.status = PurchaseStatus::Active;
    paid.auto_renew = true;
    app.fakes
        .creem
        .fetch
        .lock()
        .unwrap()
        .insert("sub_1".into(), vec![paid]);
    assert_eq!(check(&app).await, 1);
    assert_eq!(*app.fakes.creem.fetched.lock().unwrap(), ["sub_1"]);
    assert!(app.customer("alice").await["entitlements"]["pro"].is_object());
}

#[sqlx::test(migrator = "entitle_server::MIGRATOR")]
async fn checks_get_rarer_the_longer_a_subscription_is_lapsed(db: PgPool) {
    let (app, alice) = setup(db).await;
    // The store does not know it: nothing changes, but it is asked again later.
    app.notify("apple", "n1", vec![lapsed(alice, "1", Duration::hours(2))])
        .await;
    assert_eq!(check(&app).await, 1);
    assert_eq!(check(&app).await, 0);
    // (minutes after the end of the last check, due again two hours after the end)
    for (last_check, due) in [(5, true), (59, true), (61, false), (119, false)] {
        sqlx::query("UPDATE purchases SET checked_at = expires_at + make_interval(mins => $1)")
            .bind(last_check)
            .execute(&app.db)
            .await
            .unwrap();
        assert_eq!(check(&app).await == 1, due, "{last_check}");
    }
    // At most a day apart.
    sqlx::query(
        "UPDATE purchases SET expires_at = now() - interval '30 days',
            checked_at = now() - interval '25 hours'",
    )
    .execute(&app.db)
    .await
    .unwrap();
    assert_eq!(check(&app).await, 1);
}

#[sqlx::test(migrator = "entitle_server::MIGRATOR")]
async fn a_store_outage_pauses_only_that_store(db: PgPool) {
    let (app, alice) = setup(db).await;
    let one = lapsed(alice, "1", Duration::hours(2));
    let two = lapsed(alice, "2", Duration::hours(1));
    app.notify("apple", "n1", vec![one, two.clone()]).await;
    let mut google = lapsed(alice, "token", Duration::hours(1));
    google.store = Store::PlayStore;
    google.product_id = "pro_yearly".into();
    app.notify("google", "n2", vec![google.clone()]).await;
    app.fakes
        .google
        .fetch
        .lock()
        .unwrap()
        .insert("token".into(), vec![renewed(&google)]);
    app.fakes
        .apple
        .fetch
        .lock()
        .unwrap()
        .insert("2".into(), vec![renewed(&two)]);

    *app.fakes.apple.down.lock().unwrap() = true;
    assert_eq!(check(&app).await, 2);
    assert_eq!(fetched(&app), ["1"], "one failed call ends the round");
    assert!(app.customer("alice").await["entitlements"]["pro"].is_object());

    // The next round goes on with the next subscription; an unknown one stops nobody.
    *app.fakes.apple.down.lock().unwrap() = false;
    sqlx::query("UPDATE purchases SET checked_at = NULL WHERE original_transaction_id = '1'")
        .execute(&app.db)
        .await
        .unwrap();
    assert_eq!(check(&app).await, 2);
    assert_eq!(fetched(&app), ["1", "1", "2"]);
    assert_eq!(
        app.count(
            "SELECT count(*) FROM purchases WHERE store = 'app_store' AND expires_at > now()"
        )
        .await,
        1
    );
}

#[sqlx::test(migrator = "entitle_server::MIGRATOR")]
async fn only_recently_lapsed_subscriptions_are_checked(db: PgPool) {
    let (app, alice) = setup(db).await;
    let just_ended = lapsed(alice, "just-ended", Duration::minutes(2));
    let running = lapsed(alice, "running", Duration::days(-3));
    let old = lapsed(alice, "old", Duration::days(61));
    let mut refunded = lapsed(alice, "refunded", Duration::hours(1));
    refunded.status = PurchaseStatus::Refunded;
    let mut one_time = lapsed(alice, "one-time", Duration::hours(1));
    one_time.kind = PurchaseKind::OneTime;
    let mut grace = lapsed(alice, "grace", Duration::days(1));
    grace.status = PurchaseStatus::GracePeriod;
    grace.grace_period_expires_at = Some(Utc::now() + Duration::days(6));
    let mut retry = lapsed(alice, "retry", Duration::days(1));
    retry.status = PurchaseStatus::BillingRetry;
    let all = vec![just_ended, running, old, refunded, one_time, grace, retry];
    assert_eq!(app.notify("apple", "n1", all).await, StatusCode::OK);
    assert_eq!(check(&app).await, 1);
    assert_eq!(fetched(&app), ["retry"]);

    // Without credentials there is nobody to ask.
    sqlx::query("DELETE FROM store_credentials")
        .execute(&app.db)
        .await
        .unwrap();
    sqlx::query("UPDATE purchases SET checked_at = NULL")
        .execute(&app.db)
        .await
        .unwrap();
    assert_eq!(check(&app).await, 0);
}

/// Runs `meanwhile` while the check waits for the store's answer about subscription `1`.
async fn check_with(app: &TestApp, meanwhile: impl Future<Output = ()>) {
    let answer = app.fakes.apple.gate.write().await;
    tokio::join!(check(app), async {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while fetched(app).is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("nothing was checked");
        meanwhile.await;
        drop(answer);
    });
}

#[sqlx::test(migrator = "entitle_server::MIGRATOR")]
async fn a_customer_erased_during_a_check_stays_erased(db: PgPool) {
    let (app, alice) = setup(db).await;
    let old = lapsed(alice, "1", Duration::hours(1));
    app.notify("apple", "n1", vec![old.clone()]).await;
    app.fakes
        .apple
        .fetch
        .lock()
        .unwrap()
        .insert("1".into(), vec![renewed(&old)]);
    check_with(&app, async {
        entitle_server::customers::delete(&app.db, alice)
            .await
            .unwrap();
    })
    .await;
    assert_eq!(app.count("SELECT count(*) FROM purchases").await, 0);
}

#[sqlx::test(migrator = "entitle_server::MIGRATOR")]
async fn notifications_during_a_round_win_over_its_checks(db: PgPool) {
    let (app, alice) = setup(db).await;
    let one = lapsed(alice, "1", Duration::hours(2));
    let two = lapsed(alice, "2", Duration::hours(1));
    app.notify("apple", "n1", vec![one.clone(), two.clone()])
        .await;
    for s in [&one, &two] {
        let mut ended = s.clone();
        ended.status = PurchaseStatus::Expired;
        ended.as_of = Utc::now() + Duration::minutes(1);
        app.fakes
            .apple
            .fetch
            .lock()
            .unwrap()
            .insert(s.original_transaction_id.clone(), vec![ended]);
    }
    // Both are refunded while the first is being checked and the second is next.
    let refunds = [one, two].map(|mut s| {
        s.status = PurchaseStatus::Refunded;
        s.as_of = Utc::now();
        s
    });
    check_with(&app, async {
        app.notify("apple", "n2", refunds.to_vec()).await;
    })
    .await;
    assert_eq!(fetched(&app), ["1"], "the second is not due any more");
    assert_eq!(
        app.count("SELECT count(*) FROM purchases WHERE status = 'refunded'")
            .await,
        2
    );
}

#[sqlx::test(migrator = "entitle_server::MIGRATOR")]
async fn a_check_leaves_the_replaced_purchase_alone(db: PgPool) {
    let (app, alice) = setup(db).await;
    let mut new = lapsed(alice, "new", Duration::hours(1));
    new.store = Store::PlayStore;
    let mut replaced = new.clone();
    replaced.original_transaction_id = "replaced".into();
    replaced.status = PurchaseStatus::Refunded;
    app.notify("google", "n1", vec![new.clone(), replaced.clone()])
        .await;
    replaced.status = PurchaseStatus::Expired;
    replaced.as_of = Utc::now();
    app.fakes
        .google
        .fetch
        .lock()
        .unwrap()
        .insert("new".into(), vec![renewed(&new), replaced]);
    assert_eq!(check(&app).await, 1);
    assert_eq!(
        app.count("SELECT count(*) FROM purchases WHERE status = 'refunded'")
            .await,
        1
    );
}

#[sqlx::test(migrator = "entitle_server::MIGRATOR")]
async fn a_google_refund_reported_after_the_check_counts(db: PgPool) {
    let (app, alice) = setup(db).await;
    let mut old = lapsed(alice, "token", Duration::hours(2));
    old.store = Store::PlayStore;
    app.notify("google", "n1", vec![old.clone()]).await;
    let mut ended = old.clone();
    ended.status = PurchaseStatus::Expired;
    ended.auto_renew = false;
    ended.as_of = Utc::now();
    ended.price = None;
    app.fakes
        .google
        .fetch
        .lock()
        .unwrap()
        .insert("token".into(), vec![ended.clone()]);
    assert_eq!(check(&app).await, 1);
    assert_eq!(events(&app).await, ["initial_purchase", "expiration"]);

    let end = ended.expires_at.unwrap();
    ended.status = PurchaseStatus::Refunded;
    ended.as_of = Utc::now() - Duration::hours(1);
    ended.expires_at = Some(end - Duration::days(1));
    ended.price = Some(Money {
        amount_minor: 499,
        currency: "EUR".into(),
    });
    app.notify("google", "n2", vec![ended.clone()]).await;
    assert_eq!(
        events(&app).await,
        ["initial_purchase", "expiration", "refund"]
    );
    // Reports date the refund to its event; older states still cannot undo it.
    let dated: chrono::DateTime<Utc> =
        sqlx::query_scalar("SELECT as_of FROM purchase_history WHERE status = 'refunded'")
            .fetch_one(&app.db)
            .await
            .unwrap();
    assert!((dated - ended.as_of).abs() < Duration::seconds(1));
    // The newer state stays, and the refund adds what it lacks.
    let (stored, price): (chrono::DateTime<Utc>, Option<i64>) =
        sqlx::query_as("SELECT expires_at, price_amount_minor FROM purchases")
            .fetch_one(&app.db)
            .await
            .unwrap();
    assert!((stored - end).abs() < Duration::seconds(1));
    assert_eq!(price, Some(499));
    old.as_of = Utc::now() - Duration::minutes(30);
    app.notify("google", "n3", vec![old]).await;
    assert_eq!(
        app.count("SELECT count(*) FROM purchases WHERE status = 'refunded'")
            .await,
        1
    );
}

#[sqlx::test(migrator = "entitle_server::MIGRATOR")]
async fn a_google_grace_extension_is_announced(db: PgPool) {
    let (app, alice) = setup(db).await;
    let mut grace = lapsed(alice, "token", Duration::hours(1));
    grace.store = Store::PlayStore;
    grace.product_id = "pro_yearly".into();
    grace.status = PurchaseStatus::GracePeriod;
    grace.grace_period_expires_at = grace.expires_at;
    app.notify("google", "n1", vec![grace.clone()]).await;
    assert_eq!(app.customer("alice").await["entitlements"], json!({}));

    let mut longer = grace.clone();
    longer.expires_at = Some(Utc::now() + Duration::days(1));
    longer.grace_period_expires_at = longer.expires_at;
    longer.as_of = Utc::now();
    app.fakes
        .google
        .fetch
        .lock()
        .unwrap()
        .insert("token".into(), vec![longer]);
    assert_eq!(check(&app).await, 1);
    assert!(app.customer("alice").await["entitlements"]["pro"].is_object());
    assert_eq!(
        events(&app).await,
        ["billing_issue", "initial_purchase", "resume"]
    );
}

/// The notification took longer than the extension lasted.
#[sqlx::test(migrator = "entitle_server::MIGRATOR")]
async fn a_grace_extension_that_is_over_is_not_announced(db: PgPool) {
    let (app, alice) = setup(db).await;
    let mut grace = lapsed(alice, "token", Duration::hours(3));
    grace.store = Store::PlayStore;
    grace.status = PurchaseStatus::GracePeriod;
    app.notify("google", "n1", vec![grace.clone()]).await;
    grace.expires_at = Some(Utc::now() - Duration::hours(1));
    grace.as_of = Utc::now() - Duration::hours(2);
    app.notify("google", "n2", vec![grace]).await;
    assert_eq!(events(&app).await, ["billing_issue", "initial_purchase"]);
}

#[sqlx::test(migrator = "entitle_server::MIGRATOR")]
async fn a_superseded_check_is_decided_anew(db: PgPool) {
    let (app, alice) = setup(db).await;
    let old = lapsed(alice, "1", Duration::days(20));
    app.notify("apple", "n1", vec![old.clone()]).await;
    app.fakes
        .apple
        .fetch
        .lock()
        .unwrap()
        .insert("1".into(), vec![renewed(&old)]);
    check_with(&app, async {
        let mut retry = old.clone();
        retry.status = PurchaseStatus::BillingRetry;
        retry.as_of = Utc::now() - Duration::hours(1);
        app.notify("apple", "n2", vec![retry]).await;
    })
    .await;
    assert_eq!(check(&app).await, 1, "still due");
    assert!(app.customer("alice").await["entitlements"]["pro"].is_object());
}

#[sqlx::test(migrator = "entitle_server::MIGRATOR")]
async fn an_interrupted_check_is_repeated(db: PgPool) {
    let (app, alice) = setup(db).await;
    app.notify("apple", "n1", vec![lapsed(alice, "1", Duration::days(20))])
        .await;
    let answer = app.fakes.apple.gate.write().await;
    let cut_off = std::time::Duration::from_millis(500);
    assert!(tokio::time::timeout(cut_off, check(&app)).await.is_err());
    assert_eq!(fetched(&app), ["1"]);
    drop(answer);
    // The dropped round gives its lock back in the background.
    let repeated = async {
        while check(&app).await == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), repeated)
        .await
        .expect("the check is not repeated");
}

#[sqlx::test(migrator = "entitle_server::MIGRATOR")]
async fn only_one_instance_checks_at_a_time(db: PgPool) {
    let (app, alice) = setup(db).await;
    app.notify("apple", "n1", vec![lapsed(alice, "1", Duration::hours(1))])
        .await;
    check_with(&app, async { assert_eq!(check(&app).await, 0) }).await;
    assert_eq!(fetched(&app), ["1"]);
}

#[sqlx::test(migrator = "entitle_server::MIGRATOR")]
async fn the_most_overdue_check_goes_first(db: PgPool) {
    let (app, alice) = setup(db).await;
    let retry = lapsed(alice, "retry", Duration::hours(10));
    let new = lapsed(alice, "new", Duration::hours(1));
    app.notify("apple", "n1", vec![new, retry]).await;
    // Due again eight hours ago: before the first check of the other one.
    sqlx::query(
        "UPDATE purchases SET checked_at = expires_at + interval '1 hour'
         WHERE original_transaction_id = 'retry'",
    )
    .execute(&app.db)
    .await
    .unwrap();
    assert_eq!(check(&app).await, 2);
    assert_eq!(fetched(&app), ["retry", "new"]);
}
