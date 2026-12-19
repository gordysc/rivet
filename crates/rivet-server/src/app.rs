//! What every request shares, and how the server starts.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use axum::Router;
use axum::routing::get;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Postgres, Transaction};
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;
use tower_http::trace::TraceLayer;

use crate::bus::Bus;
use crate::config::Config;
use crate::gateway::{self, Hub};
use crate::rpc::Rpc;
use crate::{accounts, channels, invites, messages, workspaces};

/// The server's connections. Clones are cheap and share them.
#[derive(Clone, Debug)]
pub struct App {
    /// The database.
    pub db: PgPool,
    /// Reaches the other servers.
    pub bus: Bus,
    /// The clients connected to this one.
    pub hub: Arc<Hub>,
}

impl App {
    /// Connects to everything, brings the database up to date, and starts listening to the bus.
    ///
    /// # Errors
    ///
    /// When Postgres or Redis can't be reached, or a migration fails.
    pub async fn start(config: &Config) -> anyhow::Result<Self> {
        let db = PgPoolOptions::new()
            .max_connections(config.database_connections)
            .acquire_timeout(Duration::from_secs(10))
            .connect(config.database_url.expose())
            .await
            .context("couldn't connect to Postgres")?;
        sqlx::migrate!().run(&db).await.context("couldn't bring the database up to date")?;
        let bus = match &config.redis_url {
            Some(url) => Bus::redis(url.expose()).await.context("couldn't connect to Redis")?,
            None => Bus::local(),
        };
        Ok(Self::new(db, bus))
    }

    /// An app over a database that's already up to date. Must be called inside a Tokio runtime.
    #[must_use]
    pub fn new(db: PgPool, bus: Bus) -> Self {
        let hub = Arc::new(Hub::new(db.clone()));
        tokio::spawn(gateway::listen(bus.clone(), Arc::clone(&hub)));
        Self { db, bus, hub }
    }

    /// Starts a read-only, repeatable-read transaction so an access check and the reads that follow
    /// see one moment of the database.
    ///
    /// # Errors
    ///
    /// When Postgres can't start the transaction.
    pub async fn snapshot(&self) -> crate::Result<Transaction<'static, Postgres>> {
        let mut tx = self.db.begin().await?;
        sqlx::query("set transaction isolation level repeatable read, read only").execute(&mut *tx).await?;
        Ok(tx)
    }

    /// Everything the server answers.
    pub fn router(self) -> Router {
        let rpc = Rpc::default();
        let rpc = accounts::routes(rpc);
        let rpc = workspaces::routes(rpc);
        let rpc = invites::routes(rpc);
        let rpc = channels::routes(rpc);
        let rpc = messages::routes(rpc);
        Router::new()
            .route("/health", get(health))
            .route("/gateway", get(gateway::connect))
            .merge(rpc.into_router())
            .layer(CompressionLayer::new())
            .layer(CatchPanicLayer::new())
            .layer(TraceLayer::new_for_http())
            .with_state(self)
    }
}

/// Says whether this server can do its job, for a load balancer to ask.
async fn health(axum::extract::State(app): axum::extract::State<App>) -> crate::Result<&'static str> {
    sqlx::query("select 1").execute(&app.db).await?;
    Ok("ok")
}
