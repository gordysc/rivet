//! Settings, from the command line or the environment.

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Parser, ValueEnum};
use rivet_core::account::Secret;

use crate::compliance::DEFAULT_EVENT_LOG_DAYS;
use crate::exports::{
    DEFAULT_EXPORT_MAX_CONCURRENT_SERVER, DEFAULT_EXPORT_MAX_CONCURRENT_WORKSPACE, DEFAULT_EXPORT_MAX_DURATION_SECS, DEFAULT_EXPORT_MAX_MB,
    DEFAULT_EXPORT_RETENTION_DAYS,
};
use crate::imports::{
    DEFAULT_IMPORT_MAX_ARCHIVE_MB, DEFAULT_IMPORT_MAX_COMPRESSION_RATIO, DEFAULT_IMPORT_MAX_CONCURRENT_SERVER,
    DEFAULT_IMPORT_MAX_CONCURRENT_WORKSPACE, DEFAULT_IMPORT_MAX_DURATION_SECS, DEFAULT_IMPORT_MAX_ENTRIES, DEFAULT_IMPORT_MAX_JSON_DEPTH,
    DEFAULT_IMPORT_MAX_JSON_MB, DEFAULT_IMPORT_MAX_UNPACKED_MB,
};
use crate::limits::{DEFAULT_MAIL_PER_IP, DEFAULT_SIGN_IN_PER_IP, DEFAULT_SIGN_UP_PER_IP};
use crate::ops::{DEFAULT_DRAIN_TIMEOUT_SECS, DEFAULT_DRAIN_WAIT_SECS, DEFAULT_GATEWAY_DRAIN_JITTER_SECS, DEFAULT_READINESS_TIMEOUT_SECS};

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

    /// Optional separate address for Prometheus metrics at `/metrics`. Off by default so metrics
    /// never share the public listener.
    #[arg(long, env = "RIVET_METRICS_LISTEN")]
    pub metrics_listen: Option<SocketAddr>,

    /// Timeout in seconds for the database check in `/readyz` and `/health`.
    #[arg(long, env = "RIVET_READINESS_TIMEOUT_SECS", default_value_t = DEFAULT_READINESS_TIMEOUT_SECS)]
    pub readiness_timeout_secs: u64,

    /// Seconds to wait after readiness fails on shutdown so load balancers stop sending traffic.
    #[arg(long, env = "RIVET_DRAIN_WAIT_SECS", default_value_t = DEFAULT_DRAIN_WAIT_SECS)]
    pub drain_wait_secs: u64,

    /// Hard deadline in seconds after stopping the listener to finish in-flight calls and workers.
    #[arg(long, env = "RIVET_DRAIN_TIMEOUT_SECS", default_value_t = DEFAULT_DRAIN_TIMEOUT_SECS)]
    pub drain_timeout_secs: u64,

    /// Seconds over which open gateway connections are told to reconnect with jitter on shutdown.
    #[arg(long, env = "RIVET_GATEWAY_DRAIN_JITTER_SECS", default_value_t = DEFAULT_GATEWAY_DRAIN_JITTER_SECS)]
    pub gateway_drain_jitter_secs: u64,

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

    /// Key for encrypting two-factor and SSO secrets at rest, at least 32 bytes. Without it,
    /// two-factor sign-in and OIDC client secrets cannot be stored.
    #[arg(long, env = "RIVET_SECRET_KEY", value_parser = secret, hide_env_values = true)]
    pub secret_key: Option<Secret>,

    /// Public base URL of this server, such as `https://chat.acme.com`. Required for OpenID Connect
    /// callbacks at `{public_url}/auth/sso/callback`.
    #[arg(long, env = "RIVET_PUBLIC_URL")]
    pub public_url: Option<String>,

    /// Operator-confirmed domain ownership for SSO in `<org_slug_or_id>:<domain>` form
    /// (comma-separated, such as `acme:acme.com,acme:acme.io`).
    #[arg(long, env = "RIVET_SSO_VERIFIED_DOMAINS", value_delimiter = ',')]
    pub sso_verified_domains: Vec<String>,

    /// Allow outbound OpenID Connect requests to private networks and loopback (for self-hosted
    /// providers such as Keycloak). Link-local and cloud metadata addresses remain blocked.
    #[arg(long, env = "RIVET_SSO_ALLOW_PRIVATE_IPS")]
    pub sso_allow_private_ips: bool,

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

    /// How many days to keep gateway events in Postgres before trimming them (at least 1).
    #[arg(long, env = "RIVET_EVENT_LOG_DAYS", default_value_t = DEFAULT_EVENT_LOG_DAYS)]
    pub event_log_days: u32,

    /// How many days finished workspace export ZIPs remain downloadable before expiring (at least 1).
    #[arg(long, env = "RIVET_EXPORT_RETENTION_DAYS", default_value_t = DEFAULT_EXPORT_RETENTION_DAYS)]
    pub export_retention_days: u32,

    /// Maximum size of one generated workspace export ZIP, in megabytes (at least 1).
    #[arg(long, env = "RIVET_EXPORT_MAX_MB", default_value_t = DEFAULT_EXPORT_MAX_MB)]
    pub export_max_mb: u64,

    /// Maximum time a worker may spend building one workspace export, in seconds (at least 10).
    #[arg(long, env = "RIVET_EXPORT_MAX_DURATION_SECS", default_value_t = DEFAULT_EXPORT_MAX_DURATION_SECS)]
    pub export_max_duration_secs: u64,

    /// Maximum workspace exports one server may build simultaneously (at least 1).
    #[arg(long, env = "RIVET_EXPORT_MAX_CONCURRENT_SERVER", default_value_t = DEFAULT_EXPORT_MAX_CONCURRENT_SERVER)]
    pub export_max_concurrent_server: usize,

    /// Maximum workspace exports that may run simultaneously for one workspace across all servers (at least 1).
    #[arg(long, env = "RIVET_EXPORT_MAX_CONCURRENT_WORKSPACE", default_value_t = DEFAULT_EXPORT_MAX_CONCURRENT_WORKSPACE)]
    pub export_max_concurrent_workspace: u32,

    /// Maximum size of one uploaded Slack import ZIP archive, in megabytes (at least 1).
    #[arg(long, env = "RIVET_IMPORT_MAX_ARCHIVE_MB", default_value_t = DEFAULT_IMPORT_MAX_ARCHIVE_MB)]
    pub import_max_archive_mb: u64,

    /// Maximum total unpacked size allowed across all entries in one Slack import archive, in megabytes (at least 1).
    #[arg(long, env = "RIVET_IMPORT_MAX_UNPACKED_MB", default_value_t = DEFAULT_IMPORT_MAX_UNPACKED_MB)]
    pub import_max_unpacked_mb: u64,

    /// Maximum number of entries allowed inside one Slack import archive (at least 1).
    #[arg(long, env = "RIVET_IMPORT_MAX_ENTRIES", default_value_t = DEFAULT_IMPORT_MAX_ENTRIES)]
    pub import_max_entries: usize,

    /// Maximum unpacked-to-compressed ratio allowed for large entries in one Slack import archive (at least 1).
    #[arg(long, env = "RIVET_IMPORT_MAX_COMPRESSION_RATIO", default_value_t = DEFAULT_IMPORT_MAX_COMPRESSION_RATIO)]
    pub import_max_compression_ratio: u64,

    /// Maximum unpacked size of a single JSON entry inside a Slack import archive, in megabytes (at least 1).
    #[arg(long, env = "RIVET_IMPORT_MAX_JSON_MB", default_value_t = DEFAULT_IMPORT_MAX_JSON_MB)]
    pub import_max_json_mb: u64,

    /// Maximum JSON object and array nesting depth allowed in a Slack import archive (at least 8).
    #[arg(long, env = "RIVET_IMPORT_MAX_JSON_DEPTH", default_value_t = DEFAULT_IMPORT_MAX_JSON_DEPTH)]
    pub import_max_json_depth: usize,

    /// Maximum time a worker may spend on one Slack import attempt, in seconds (at least 10).
    #[arg(long, env = "RIVET_IMPORT_MAX_DURATION_SECS", default_value_t = DEFAULT_IMPORT_MAX_DURATION_SECS)]
    pub import_max_duration_secs: u64,

    /// Maximum Slack imports one server may run simultaneously (at least 1).
    #[arg(long, env = "RIVET_IMPORT_MAX_CONCURRENT_SERVER", default_value_t = DEFAULT_IMPORT_MAX_CONCURRENT_SERVER)]
    pub import_max_concurrent_server: usize,

    /// Maximum Slack imports that may run simultaneously for one workspace across all servers (at least 1).
    #[arg(long, env = "RIVET_IMPORT_MAX_CONCURRENT_WORKSPACE", default_value_t = DEFAULT_IMPORT_MAX_CONCURRENT_WORKSPACE)]
    pub import_max_concurrent_workspace: u32,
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

    /// Verifies metrics listener and drain timing flags parse and default safely.
    #[test]
    fn observability_and_drain_flags_parse() {
        let defaults = Config::try_parse_from(["rivet-server", "--database-url", "postgres://u:p@localhost/db"]).unwrap();
        assert_eq!(defaults.metrics_listen, None);
        assert_eq!(defaults.readiness_timeout_secs, DEFAULT_READINESS_TIMEOUT_SECS);
        assert_eq!(defaults.drain_wait_secs, DEFAULT_DRAIN_WAIT_SECS);
        assert_eq!(defaults.drain_timeout_secs, DEFAULT_DRAIN_TIMEOUT_SECS);
        assert_eq!(defaults.gateway_drain_jitter_secs, DEFAULT_GATEWAY_DRAIN_JITTER_SECS);

        let custom = Config::try_parse_from([
            "rivet-server",
            "--database-url",
            "postgres://u:p@localhost/db",
            "--metrics-listen",
            "127.0.0.1:9100",
            "--readiness-timeout-secs",
            "3",
            "--drain-wait-secs",
            "8",
            "--drain-timeout-secs",
            "45",
            "--gateway-drain-jitter-secs",
            "10",
        ])
        .unwrap();
        assert_eq!(custom.metrics_listen, Some("127.0.0.1:9100".parse().unwrap()));
        assert_eq!(custom.readiness_timeout_secs, 3);
        assert_eq!(custom.drain_wait_secs, 8);
        assert_eq!(custom.drain_timeout_secs, 45);
        assert_eq!(custom.gateway_drain_jitter_secs, 10);
    }

    /// Verifies workspace export configuration flags default and override cleanly.
    #[test]
    fn export_flags_default_and_override() {
        let defaults = Config::try_parse_from(["rivet-server", "--database-url", "postgres://u:p@localhost/db"]).unwrap();
        assert_eq!(defaults.export_retention_days, DEFAULT_EXPORT_RETENTION_DAYS);
        assert_eq!(defaults.export_max_mb, DEFAULT_EXPORT_MAX_MB);
        assert_eq!(defaults.export_max_duration_secs, DEFAULT_EXPORT_MAX_DURATION_SECS);
        assert_eq!(defaults.export_max_concurrent_server, DEFAULT_EXPORT_MAX_CONCURRENT_SERVER);
        assert_eq!(defaults.export_max_concurrent_workspace, DEFAULT_EXPORT_MAX_CONCURRENT_WORKSPACE);

        let custom = Config::try_parse_from([
            "rivet-server",
            "--database-url",
            "postgres://u:p@localhost/db",
            "--export-retention-days",
            "14",
            "--export-max-mb",
            "2048",
            "--export-max-duration-secs",
            "3600",
            "--export-max-concurrent-server",
            "4",
            "--export-max-concurrent-workspace",
            "2",
        ])
        .unwrap();
        assert_eq!(custom.export_retention_days, 14);
        assert_eq!(custom.export_max_mb, 2048);
        assert_eq!(custom.export_max_duration_secs, 3600);
        assert_eq!(custom.export_max_concurrent_server, 4);
        assert_eq!(custom.export_max_concurrent_workspace, 2);
    }

    /// Verifies workspace import configuration flags default and override cleanly.
    #[test]
    fn import_flags_default_and_override() {
        let defaults = Config::try_parse_from(["rivet-server", "--database-url", "postgres://u:p@localhost/db"]).unwrap();
        assert_eq!(defaults.import_max_archive_mb, DEFAULT_IMPORT_MAX_ARCHIVE_MB);
        assert_eq!(defaults.import_max_unpacked_mb, DEFAULT_IMPORT_MAX_UNPACKED_MB);
        assert_eq!(defaults.import_max_entries, DEFAULT_IMPORT_MAX_ENTRIES);
        assert_eq!(defaults.import_max_compression_ratio, DEFAULT_IMPORT_MAX_COMPRESSION_RATIO);
        assert_eq!(defaults.import_max_json_mb, DEFAULT_IMPORT_MAX_JSON_MB);
        assert_eq!(defaults.import_max_json_depth, DEFAULT_IMPORT_MAX_JSON_DEPTH);
        assert_eq!(defaults.import_max_duration_secs, DEFAULT_IMPORT_MAX_DURATION_SECS);
        assert_eq!(defaults.import_max_concurrent_server, DEFAULT_IMPORT_MAX_CONCURRENT_SERVER);
        assert_eq!(defaults.import_max_concurrent_workspace, DEFAULT_IMPORT_MAX_CONCURRENT_WORKSPACE);

        let custom = Config::try_parse_from([
            "rivet-server",
            "--database-url",
            "postgres://u:p@localhost/db",
            "--import-max-archive-mb",
            "512",
            "--import-max-unpacked-mb",
            "2048",
            "--import-max-entries",
            "50000",
            "--import-max-compression-ratio",
            "50",
            "--import-max-json-mb",
            "8",
            "--import-max-json-depth",
            "32",
            "--import-max-duration-secs",
            "3600",
            "--import-max-concurrent-server",
            "2",
            "--import-max-concurrent-workspace",
            "1",
        ])
        .unwrap();
        assert_eq!(custom.import_max_archive_mb, 512);
        assert_eq!(custom.import_max_unpacked_mb, 2048);
        assert_eq!(custom.import_max_entries, 50_000);
        assert_eq!(custom.import_max_compression_ratio, 50);
        assert_eq!(custom.import_max_json_mb, 8);
        assert_eq!(custom.import_max_json_depth, 32);
        assert_eq!(custom.import_max_duration_secs, 3600);
        assert_eq!(custom.import_max_concurrent_server, 2);
        assert_eq!(custom.import_max_concurrent_workspace, 1);
    }
}
