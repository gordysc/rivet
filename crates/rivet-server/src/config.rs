//! Settings, from the command line or the environment.

use std::net::SocketAddr;

use clap::Parser;
use rivet_core::account::Secret;

/// How to run the server. Every option can be given in the environment instead, as `--help` shows.
#[derive(Clone, Debug, Parser)]
pub struct Config {
    /// The Postgres database, as `postgres://user:password@host/name`.
    #[arg(long, env = "DATABASE_URL", value_parser = secret, hide_env_values = true)]
    pub database_url: Secret,

    /// The Redis server that links several Rivet servers. One on its own doesn't need it.
    #[arg(long, env = "REDIS_URL", value_parser = secret, hide_env_values = true)]
    pub redis_url: Option<Secret>,

    /// The address to listen on.
    #[arg(long, env = "RIVET_LISTEN", default_value = "127.0.0.1:7400")]
    pub listen: SocketAddr,

    /// The most connections to Postgres to keep open.
    #[arg(long, env = "RIVET_DATABASE_CONNECTIONS", default_value_t = 20)]
    pub database_connections: u32,

    /// Write logs as JSON, one event to a line.
    #[arg(long, env = "RIVET_LOG_JSON")]
    pub log_json: bool,
}

/// Both URLs hold passwords, so neither may show in logs.
#[expect(clippy::unnecessary_wraps, reason = "clap wants a Result")]
fn secret(value: &str) -> Result<Secret, std::convert::Infallible> {
    Ok(Secret::new(value))
}
