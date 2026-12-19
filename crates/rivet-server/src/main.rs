//! Starts the server.

use std::net::SocketAddr;

use anyhow::Context as _;
use clap::Parser as _;
use rivet_server::App;
use rivet_server::config::Config;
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
    let listener = TcpListener::bind(config.listen).await.with_context(|| format!("couldn't listen on {}", config.listen))?;
    tracing::info!(address = %config.listen, "listening");
    axum::serve(listener, app.router().into_make_service_with_connect_info::<SocketAddr>()).with_graceful_shutdown(stopped()).await?;
    Ok(())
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
