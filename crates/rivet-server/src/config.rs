//! Settings, from the command line or the environment.

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Parser, ValueEnum};
use rivet_core::account::Secret;

use crate::limits::{DEFAULT_MAIL_PER_IP, DEFAULT_SIGN_IN_PER_IP, DEFAULT_SIGN_UP_PER_IP};

/// Transport security for outgoing SMTP connections.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum SmtpTls {
    /// Upgrade a plain connection with STARTTLS (port 587).
    #[default]
    Starttls,
    /// Connect over TLS from the start (port 465).
    Tls,
    /// No encryption, for local relays on loopback.
    None,
}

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

    /// How many reverse proxies sit in front of this server, for reading client addresses from
    /// `X-Forwarded-For`. Leave at 0 when the server faces clients directly.
    #[arg(long, env = "RIVET_TRUSTED_PROXIES", default_value_t = 0)]
    pub trusted_proxies: usize,

    /// Most sign-in and two-factor attempts allowed per client address (or IPv6 /64) in 5 minutes.
    #[arg(long, env = "RIVET_LIMIT_SIGN_IN_PER_IP", default_value_t = DEFAULT_SIGN_IN_PER_IP)]
    pub limit_sign_in_per_ip: u32,

    /// Most sign-ups allowed per client address (or IPv6 /64) in 1 hour.
    #[arg(long, env = "RIVET_LIMIT_SIGN_UP_PER_IP", default_value_t = DEFAULT_SIGN_UP_PER_IP)]
    pub limit_sign_up_per_ip: u32,

    /// Most public mail-sending requests allowed per client address (or IPv6 /64) in 15 minutes.
    #[arg(long, env = "RIVET_LIMIT_MAIL_PER_IP", default_value_t = DEFAULT_MAIL_PER_IP)]
    pub limit_mail_per_ip: u32,

    /// Key for encrypting two-factor secrets at rest, at least 32 bytes. Without it, two-factor
    /// sign-in cannot be turned on.
    #[arg(long, env = "RIVET_SECRET_KEY", value_parser = secret, hide_env_values = true)]
    pub secret_key: Option<Secret>,

    /// Folder where outgoing mail is saved as one file per message when SMTP is not set.
    #[arg(long, env = "RIVET_MAIL_DIR", default_value = "./data/mail")]
    pub mail_dir: PathBuf,

    /// SMTP server hostname. When omitted, outgoing mail is written to `RIVET_MAIL_DIR`.
    #[arg(long, env = "RIVET_SMTP_HOST")]
    pub smtp_host: Option<String>,

    /// SMTP server port.
    #[arg(long, env = "RIVET_SMTP_PORT", default_value_t = 587)]
    pub smtp_port: u16,

    /// Username for SMTP authentication, if the server requires one.
    #[arg(long, env = "RIVET_SMTP_USERNAME")]
    pub smtp_username: Option<String>,

    /// Password for SMTP authentication.
    #[arg(long, env = "RIVET_SMTP_PASSWORD", value_parser = secret, hide_env_values = true)]
    pub smtp_password: Option<Secret>,

    /// Sender address on outgoing mail, such as `Rivet <noreply@example.com>`.
    #[arg(long, env = "RIVET_SMTP_FROM", default_value = "Rivet <noreply@localhost>")]
    pub smtp_from: String,

    /// Transport security for SMTP: `starttls`, `tls` (implicit TLS), or `none`.
    #[arg(long, env = "RIVET_SMTP_TLS", value_enum, default_value_t = SmtpTls::Starttls)]
    pub smtp_tls: SmtpTls,

    /// Local folder for uploaded files, used when no S3 bucket is set.
    #[arg(long, env = "RIVET_FILES", default_value = "./data/files")]
    pub files: PathBuf,

    /// The largest file upload allowed, in megabytes.
    #[arg(long, env = "RIVET_MAX_FILE_MB", default_value_t = 1024)]
    pub max_file_mb: u64,

    /// S3 bucket for uploaded files. When set, files live in S3 instead of [`Self::files`].
    #[arg(long, env = "RIVET_S3_BUCKET")]
    pub s3_bucket: Option<String>,

    /// Region for the S3 bucket.
    #[arg(long, env = "RIVET_S3_REGION")]
    pub s3_region: Option<String>,

    /// Custom endpoint URL for S3-compatible services such as MinIO or R2.
    #[arg(long, env = "RIVET_S3_ENDPOINT")]
    pub s3_endpoint: Option<String>,

    /// Access key ID for S3.
    #[arg(long, env = "RIVET_S3_ACCESS_KEY", value_parser = secret, hide_env_values = true)]
    pub s3_access_key: Option<Secret>,

    /// Secret access key for S3.
    #[arg(long, env = "RIVET_S3_SECRET_KEY", value_parser = secret, hide_env_values = true)]
    pub s3_secret_key: Option<Secret>,

    /// Use path-style S3 URLs instead of virtual-hosted bucket subdomains.
    #[arg(long, env = "RIVET_S3_PATH_STYLE")]
    pub s3_path_style: bool,
}

/// Wraps a raw command-line or environment string in [`Secret`] so clap never prints it.
#[expect(clippy::unnecessary_wraps, reason = "clap wants a Result")]
fn secret(value: &str) -> Result<Secret, std::convert::Infallible> {
    Ok(Secret::new(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies per-address rate-limit flags parse and override defaults cleanly.
    #[test]
    fn per_address_limit_flags_override_defaults() {
        let defaults = Config::try_parse_from(["rivet-server", "--database-url", "postgres://u:p@localhost/db"]).unwrap();
        assert_eq!(defaults.limit_sign_in_per_ip, DEFAULT_SIGN_IN_PER_IP);
        assert_eq!(defaults.limit_sign_up_per_ip, DEFAULT_SIGN_UP_PER_IP);
        assert_eq!(defaults.limit_mail_per_ip, DEFAULT_MAIL_PER_IP);

        let custom = Config::try_parse_from([
            "rivet-server",
            "--database-url",
            "postgres://u:p@localhost/db",
            "--limit-sign-in-per-ip",
            "1200",
            "--limit-sign-up-per-ip",
            "400",
            "--limit-mail-per-ip",
            "300",
        ])
        .unwrap();
        assert_eq!(custom.limit_sign_in_per_ip, 1200);
        assert_eq!(custom.limit_sign_up_per_ip, 400);
        assert_eq!(custom.limit_mail_per_ip, 300);
    }
}
