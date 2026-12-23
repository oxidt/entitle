use std::sync::Arc;

use anyhow::Context;
use clap::Parser;
use entitle_server::cli::{Cli, Command, RotateArgs, run_admin};
use entitle_server::config::Config;
use entitle_server::rate_limit::SdkBudget;
use entitle_server::{
    Adapters, AppState, Cipher, MIGRATOR, cleanup, fx, outbox, recheck, rotate, router,
};
use sqlx::postgres::PgPoolOptions;
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        None | Some(Command::Serve) => serve().await,
        Some(Command::Admin(args)) => {
            match run_admin(args).await? {
                serde_json::Value::String(message) => println!("{message}"),
                value => println!("{}", serde_json::to_string_pretty(&value)?),
            }
            Ok(())
        }
        Some(Command::RotateEncryptionKey(args)) => rotate_key(args).await,
    }
}

async fn rotate_key(args: RotateArgs) -> anyhow::Result<()> {
    let old = Cipher::from_base64(&args.old_key).context("old key")?;
    let new = Cipher::from_base64(&args.new_key).context("new key")?;
    if args.old_key.trim() == args.new_key.trim() {
        anyhow::bail!("the old and the new key are the same");
    }
    let db = PgPoolOptions::new()
        .max_connections(1)
        .connect(&args.database_url)
        .await
        .context("connecting to postgres")?;
    // The sealed columns of this version must exist.
    MIGRATOR.run(&db).await.context("running migrations")?;
    let rotated = rotate::rotate_encryption_key(&db, &old, &new).await?;
    println!(
        "Re-encrypted {} store credentials, {} webhook signing secrets and {} identity secrets. \
         Start entitle with the new ENTITLE_ENCRYPTION_KEY.",
        rotated.store_credentials, rotated.webhook_secrets, rotated.identity_secrets
    );
    Ok(())
}

async fn serve() -> anyhow::Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if std::env::var("ENTITLE_LOG_FORMAT").as_deref() == Ok("json") {
        tracing_subscriber::fmt()
            .json()
            .with_env_filter(filter)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }

    let config = Config::from_env()?;
    let cipher = Arc::new(Cipher::from_base64(&config.encryption_key)?);
    let db = PgPoolOptions::new()
        .max_connections(20)
        .connect(&config.database_url)
        .await
        .context("connecting to postgres")?;
    MIGRATOR.run(&db).await.context("running migrations")?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let worker = tokio::spawn(outbox::run_worker(
        db.clone(),
        cipher.clone(),
        config.webhook_allow_private,
        shutdown_rx.clone(),
    ));
    let fx_worker = tokio::spawn(fx::run_worker(db.clone(), shutdown_rx.clone()));
    let cleanup_worker = tokio::spawn(cleanup::run_worker(db.clone(), shutdown_rx.clone()));
    let adapters = Adapters::real();
    let recheck_worker = tokio::spawn(recheck::run_worker(
        db.clone(),
        cipher.clone(),
        adapters.clone(),
        shutdown_rx,
    ));

    let state = AppState {
        db,
        cipher,
        admin_token: config.admin_token.into(),
        adapters,
        webhook_allow_private: config.webhook_allow_private,
        trust_proxy: config.trust_proxy,
        public_url: config.public_url.map(Into::into),
        sdk_budget: SdkBudget::per_minute(config.sdk_rate_per_ip, config.sdk_rate_per_project),
    };
    let listener = tokio::net::TcpListener::bind(config.bind)
        .await
        .with_context(|| format!("binding {}", config.bind))?;
    tracing::info!(addr = %config.bind, "entitle listening");
    axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;

    let _ = shutdown_tx.send(true);
    worker.await?;
    fx_worker.await?;
    recheck_worker.await?;
    cleanup_worker.await?;
    tracing::info!("shut down cleanly");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.expect("ctrl-c handler");
    };
    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("shutdown signal received");
}
