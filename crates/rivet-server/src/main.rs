//! Starts the server.

use anyhow::Context as _;
use clap::Parser as _;
use rivet_server::App;
use rivet_server::config::Config;
use rivet_server::ops;
use tokio::net::TcpListener;
use tokio::signal;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = Config::parse();
    let filter = EnvFilter::try_from_env("RIVET_LOG").unwrap_or_else(|_| "info,sqlx=warn".into());
    let logs = tracing_subscriber::fmt().with_env_filter(filter);
    if config.log_json {
        logs.json().init()
    } else {
        logs.init()
    }

    let app = App::start(&config).await?;
    if std::env::var("RIVET_DIAGNOSTICS_LAUNCH").as_deref() == Ok("1") {
        let metrics = app.metrics.clone();
        let pool = app.db.clone();
        tokio::spawn(async move {
            loop {
                metrics.report_diagnostics(&pool);
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        });
    }
    let listener = TcpListener::bind(config.listen).await.with_context(|| format!("couldn't listen on {}", config.listen))?;
    let metrics_listener = match config.metrics_listen {
        Some(address) => {
            let bound = TcpListener::bind(address).await.with_context(|| format!("couldn't listen for metrics on {address}"))?;
            tracing::info!(address = %address, "metrics listening");
            Some(bound)
        }
        None => None,
    };
    tracing::info!(address = %config.listen, "listening");
    ops::serve(app, listener, metrics_listener, stopped()).await
}

/// Waits to be told to stop, by Ctrl+C or by whatever runs the server.
async fn stopped() {
    let interrupted = async {
        // Without a handler there's no way to be told, so wait for the other signal.
        if signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminated = async {
        match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(mut terminate) => drop(terminate.recv().await),
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminated = std::future::pending::<()>();
    tokio::select! { () = interrupted => {}, () = terminated => {} }
    tracing::info!("stopping");
}
