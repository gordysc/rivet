//! Signed desktop app updates: Ed25519 manifest verification, bounded HTTPS downloads, atomic
//! replacement on Linux, and safe download-page handoff elsewhere.
//!
//! Security invariants:
//! 1. Manifests are verified with built-in Ed25519 public keys **before** parsing the inner
//!    payload JSON.
//! 2. Older versions, expired manifests, channel mismatches, wrong sizes, wrong SHA-256 digests,
//!    and redirects to plain `http://` are always refused.
//! 3. Update requests carry no user, account, workspace, or device identifiers.
//! 4. Downloads stream to a private folder (`0o700` on Unix) with strict byte caps and never
//!    install automatically; installation happens only when the person presses "Restart to update".
//! 5. On Linux, self-replacement runs only for an AppImage or an executable in a directory owned
//!    by the current user; system packages report that the package manager handles updates.
//!    On macOS and Windows (not tested by Linux CI), Rivet offers the verified download page.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::Duration;

use aws_lc_rs::signature::{ED25519, UnparsedPublicKey};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::StreamExt;
use jiff::{SignedDuration, Timestamp};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::app::App;

/// Current desktop app version compiled from `Cargo.toml`.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default download page offered when a manifest omits `download_page`.
pub const DEFAULT_DOWNLOAD_PAGE: &str = "https://github.com/gordysc/rivet/releases";

/// Maximum signed manifest size accepted over HTTP, in bytes (64 KiB).
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;

/// Maximum number of signatures inspected in one manifest envelope.
pub const MAX_SIGNATURES: usize = 8;

/// Maximum update package size accepted for download, in bytes (200 MiB).
pub const MAX_UPDATE_BYTES: u64 = 200 * 1024 * 1024;

/// Error text for a redirect to plain HTTP, which [`classify_reqwest_error`] looks for.
const REFUSED_REDIRECT: &str = "refused redirect to plain http";

/// Maximum number of HTTPS redirects followed while fetching a manifest or package.
pub const MAX_REDIRECTS: usize = 5;

/// Initial delay after app start before running the first automatic update check, in seconds.
const INITIAL_CHECK_DELAY_SECS: i64 = 10;

/// Base interval between automatic update checks: 6 hours, in seconds.
pub const CHECK_INTERVAL_SECS: i64 = 6 * 60 * 60;

/// Maximum jitter added or subtracted around [`CHECK_INTERVAL_SECS`]: 30 minutes, in seconds.
pub const CHECK_JITTER_SECS: i64 = 30 * 60;

/// Connect timeout for update HTTP requests.
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Overall timeout for fetching the small signed manifest.
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Overall timeout for streaming an update binary.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Static non-identifying User-Agent header sent on update requests.
const UPDATE_USER_AGENT: &str = "Rivet";

/// System-managed Linux path prefixes that Rivet never self-replaces.
const LINUX_SYSTEM_PREFIXES: &[&str] = &["/usr/", "/bin/", "/sbin/", "/opt/", "/snap/", "/app/", "/nix/"];

/// Release track chosen in Preferences.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateChannel {
    /// Production releases for everyday use.
    #[default]
    Stable,
    /// Pre-release builds for early testing.
    Beta,
}

impl UpdateChannel {
    /// Every channel in display order.
    pub const ALL: [Self; 2] = [Self::Stable, Self::Beta];

    /// Short sentence-case UI label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stable => "Stable",
            Self::Beta => "Beta",
        }
    }

    /// Wire name used inside signed manifests and URL templates.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
        }
    }

    /// Position in [`Self::ALL`] for segmented controls.
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Stable => 0,
            Self::Beta => 1,
        }
    }

    /// Converts a segmented-control index back into an [`UpdateChannel`].
    #[must_use]
    pub const fn from_index(index: usize) -> Self {
        match index {
            1 => Self::Beta,
            _ => Self::Stable,
        }
    }
}

/// One pre-release identifier in a Semantic Version (for example `beta` or `1` in `0.2.0-beta.1`).
#[derive(Clone, Debug, PartialEq, Eq)]
enum PreIdent {
    /// Numeric identifier compared numerically per SemVer 2.0.0.
    Numeric(u64),
    /// Alphanumeric identifier compared lexically in ASCII order.
    Alpha(String),
}

impl Ord for PreIdent {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            // SemVer 2.0.0 Section 11.4.4: numeric identifiers always have lower precedence than non-numeric.
            (Self::Numeric(_), Self::Alpha(_)) => Ordering::Less,
            (Self::Alpha(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::Alpha(a), Self::Alpha(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreIdent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Strictly parsed Semantic Version (`MAJOR.MINOR.PATCH[-PRERELEASE]`) for downgrade protection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    /// Major release number.
    pub major: u64,
    /// Minor release number.
    pub minor: u64,
    /// Patch release number.
    pub patch: u64,
    /// Optional pre-release identifiers (empty means a final release).
    pre: Vec<PreIdent>,
}

impl Version {
    /// Parses a strict SemVer string without a leading `v` or build metadata tricks.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.is_empty() || raw.len() > 64 || !raw.is_ascii() || raw.contains('+') {
            return None;
        }
        let (core, pre_raw) = match raw.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (raw, None),
        };
        let mut parts = core.split('.');
        let major = parse_semver_num(parts.next()?)?;
        let minor = parse_semver_num(parts.next()?)?;
        let patch = parse_semver_num(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        let mut pre = Vec::new();
        if let Some(pre_str) = pre_raw {
            if pre_str.is_empty() {
                return None;
            }
            for seg in pre_str.split('.') {
                if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                    return None;
                }
                if seg.bytes().all(|b| b.is_ascii_digit()) {
                    pre.push(PreIdent::Numeric(parse_semver_num(seg)?));
                } else {
                    pre.push(PreIdent::Alpha(seg.to_owned()));
                }
            }
        }
        Some(Self { major, minor, patch, pre })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            f.write_str("-")?;
            for (idx, ident) in self.pre.iter().enumerate() {
                if idx > 0 {
                    f.write_str(".")?;
                }
                match ident {
                    PreIdent::Numeric(n) => write!(f, "{n}")?,
                    PreIdent::Alpha(s) => f.write_str(s)?,
                }
            }
        }
        Ok(())
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch)).then_with(|| {
            match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                // SemVer 2.0.0: a release without pre-release tags has higher precedence than one with them.
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            }
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Parses a non-negative SemVer numeric identifier, rejecting leading zeros on multi-digit numbers.
fn parse_semver_num(raw: &str) -> Option<u64> {
    if raw.is_empty() || (raw.len() > 1 && raw.starts_with('0')) || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

/// One trusted Ed25519 public key built into the app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustedKey {
    /// Human-readable key identifier used during key rotation (for example `"2026-main"`).
    pub id: String,
    /// Raw 32-byte Ed25519 public key.
    pub bytes: [u8; 32],
}

impl TrustedKey {
    /// Parses a comma-separated list of `<id>:<base64>` (or bare `<base64>`) Ed25519 public keys.
    ///
    /// Returns `None` if the list is empty or any entry is malformed.
    #[must_use]
    pub fn parse_list(raw: &str) -> Option<Vec<Self>> {
        let mut keys = Vec::new();
        for (idx, part) in raw.split(',').enumerate() {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (id, b64) = match trimmed.split_once(':') {
                Some((id, rest)) if !id.trim().is_empty() => (id.trim().to_owned(), rest.trim()),
                _ => (format!("key-{}", idx + 1), trimmed),
            };
            let decoded = BASE64.decode(b64).ok()?;
            let bytes: [u8; 32] = decoded.try_into().ok()?;
            keys.push(Self { id, bytes });
        }
        (!keys.is_empty()).then_some(keys)
    }
}

/// Build-time configuration for signed updates.
///
/// Absent (`None`) when `RIVET_UPDATE_URL` or `RIVET_UPDATE_PUBLIC_KEYS` is not set at compile
/// time, which turns updates off completely and hides the Preferences update controls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateConfig {
    /// HTTPS manifest URL or template containing `{channel}` (such as
    /// `https://updates.example.com/rivet/{channel}.json`).
    pub manifest_url: String,
    /// Trusted Ed25519 public keys embedded at build time.
    pub keys: Vec<TrustedKey>,
    /// HTTPS download page used on platforms without in-app binary replacement.
    pub download_page: String,
}

impl UpdateConfig {
    /// Reads build-time update settings from `RIVET_UPDATE_URL`, `RIVET_UPDATE_PUBLIC_KEYS`, and
    /// optional `RIVET_DOWNLOAD_PAGE_URL`.
    ///
    /// Returns `None` when either the URL or keys are missing or invalid.
    #[must_use]
    pub fn from_build() -> Option<Self> {
        let url = option_env!("RIVET_UPDATE_URL")?.trim();
        let keys_raw = option_env!("RIVET_UPDATE_PUBLIC_KEYS")?.trim();
        let download_page = option_env!("RIVET_DOWNLOAD_PAGE_URL").map(str::trim).filter(|s| !s.is_empty());
        Self::parse(url, keys_raw, download_page)
    }

    /// Parses and validates an update URL, key list, and optional download page URL.
    #[must_use]
    pub fn parse(manifest_url: &str, keys_raw: &str, download_page: Option<&str>) -> Option<Self> {
        let url = manifest_url.trim();
        if !url.starts_with("https://") {
            return None;
        }
        // Validate the resolved template for the default channel so malformed URLs fail early.
        let sample = resolve_manifest_url(url, UpdateChannel::Stable)?;
        validate_https_url(&sample).ok()?;
        let keys = TrustedKey::parse_list(keys_raw)?;
        let page = download_page.unwrap_or(DEFAULT_DOWNLOAD_PAGE);
        validate_https_url(page).ok()?;
        Some(Self { manifest_url: url.to_owned(), keys, download_page: page.to_owned() })
    }

    /// Resolves the manifest URL for `channel`.
    #[must_use]
    pub fn url_for(&self, channel: UpdateChannel) -> Option<String> {
        resolve_manifest_url(&self.manifest_url, channel)
    }
}

/// Resolves a manifest URL or `{channel}` template for `channel`.
fn resolve_manifest_url(template: &str, channel: UpdateChannel) -> Option<String> {
    if template.contains("{channel}") {
        Some(template.replace("{channel}", channel.slug()))
    } else if template.ends_with(".json") {
        Some(template.to_owned())
    } else {
        let trimmed = template.trim_end_matches('/');
        Some(format!("{trimmed}/{}.json", channel.slug()))
    }
}

/// Outer signed manifest envelope downloaded from the update server.
///
/// The Ed25519 signature covers the exact decoded bytes of [`Self::payload`] before any inner
/// JSON is parsed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SignedManifestEnvelope {
    /// Standard base64 encoding of the UTF-8 JSON [`ManifestPayload`] bytes.
    pub payload: String,
    /// One or more Ed25519 signatures over the exact decoded `payload` bytes.
    pub signatures: Vec<ManifestSignature>,
}

/// One Ed25519 signature inside [`SignedManifestEnvelope`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManifestSignature {
    /// Identifier of the signing key (informational; every trusted key is checked cleanly).
    #[serde(default)]
    pub key_id: String,
    /// Standard base64 encoding of the 64-byte Ed25519 signature.
    pub signature: String,
}

/// Signed update manifest payload parsed only after Ed25519 verification succeeds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestPayload {
    /// Manifest schema version; must equal `1`.
    pub schema: u32,
    /// Release version string (strict SemVer, such as `"0.2.0"`).
    pub version: String,
    /// Release channel (`"stable"` or `"beta"`).
    pub channel: UpdateChannel,
    /// When the manifest was created.
    pub published_at: Timestamp,
    /// When the manifest expires and must be refused.
    pub expires_at: Timestamp,
    /// Optional HTTPS release notes / manual download page URL.
    #[serde(default)]
    pub download_page: Option<String>,
    /// Optional short release summary.
    #[serde(default)]
    pub notes: Option<String>,
    /// Downloadable artifacts keyed by `<os>-<arch>[-<kind>]`.
    pub artifacts: BTreeMap<String, ManifestArtifact>,
}

/// One platform artifact listed inside a verified [`ManifestPayload`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestArtifact {
    /// HTTPS URL where the package file is hosted.
    pub url: String,
    /// Exact expected size of the file, in bytes.
    pub size: u64,
    /// Exact expected lowercase hex SHA-256 digest (64 hex characters).
    pub sha256: String,
}

/// Outcome of verifying a signed manifest against the running version, channel, and clock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestDecision {
    /// The signed manifest matches the current version; no update is needed.
    UpToDate,
    /// A newer signed release is available.
    Available {
        /// Parsed newer release version.
        version: Version,
        /// Verified download page URL (from manifest or fallback config).
        download_page: String,
        /// Matching artifact for this platform and install kind, if present.
        artifact: Option<VerifiedArtifact>,
    },
}

/// Verified artifact metadata ready for bounded HTTPS download.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedArtifact {
    /// Validated download URL.
    pub url: String,
    /// Exact expected byte length.
    pub size: u64,
    /// Parsed 32-byte SHA-256 digest.
    pub sha256: [u8; 32],
}

/// Why an update check, verification, download, or replacement failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateError {
    /// Network or HTTP failure while fetching the manifest or package.
    Network(String),
    /// The manifest exceeded size limits or was malformed JSON.
    InvalidManifest(String),
    /// No trusted Ed25519 key verified the manifest signature.
    BadSignature,
    /// The manifest's expiry time has passed.
    Expired,
    /// The manifest offered a version older than the running version.
    Downgrade,
    /// The manifest's channel did not match the requested channel.
    WrongChannel,
    /// A manifest or artifact URL was not HTTPS (or redirected to plain HTTP).
    InsecureUrl,
    /// The downloaded byte count did not match the signed manifest or exceeded the cap.
    WrongSize,
    /// The downloaded file's SHA-256 digest did not match the signed manifest.
    WrongHash,
    /// Local filesystem or replacement failure; the existing executable was kept.
    Install(String),
}

impl UpdateError {
    /// Short, plain user-facing sentence explaining what went wrong and what to do.
    #[must_use]
    pub fn user_message(&self) -> String {
        match self {
            Self::Network(_) => "Couldn't reach the update server. Check your connection and try again.".into(),
            Self::InvalidManifest(_) => "The update information couldn't be read. Try again later.".into(),
            Self::BadSignature => "The update signature wasn't valid, so Rivet refused the update.".into(),
            Self::Expired => "The update information has expired. Try again later.".into(),
            Self::Downgrade => "The update server offered an older version, so Rivet refused it.".into(),
            Self::WrongChannel => "The update channel didn't match your setting, so Rivet refused it.".into(),
            Self::InsecureUrl => "Rivet refused an unencrypted update address.".into(),
            Self::WrongSize => "The downloaded update had the wrong size and was discarded.".into(),
            Self::WrongHash => "The downloaded update failed its integrity check and was discarded.".into(),
            Self::Install(msg) => msg.clone(),
        }
    }
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.user_message())
    }
}

impl std::error::Error for UpdateError {}

/// How Rivet is installed on this computer, which governs whether in-app replacement is allowed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallKind {
    /// Linux AppImage in a directory owned by the current user.
    AppImage(PathBuf),
    /// Linux standalone binary in a directory owned by the current user.
    UserBinary(PathBuf),
    /// Linux system package (such as `.deb` in `/usr/bin`) managed by the OS package manager.
    SystemPackage,
    /// Platform where in-app binary replacement is not performed (macOS and Windows); Rivet offers
    /// the verified download page instead.
    ManualDownload,
}

impl InstallKind {
    /// Detects the active installation kind on the current operating system.
    #[must_use]
    pub fn detect() -> Self {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let Ok(self_meta) = fs::metadata("/proc/self") else {
                return Self::SystemPackage;
            };
            let current_uid = self_meta.uid();
            let appimage = std::env::var_os("APPIMAGE").filter(|v| !v.is_empty()).map(PathBuf::from);
            let Ok(exe) = std::env::current_exe().and_then(fs::canonicalize) else {
                return Self::SystemPackage;
            };
            classify_linux_install(
                appimage.as_deref(),
                &exe,
                current_uid,
                |path| fs::symlink_metadata(path).ok().filter(|m| !m.file_type().is_symlink()).map(|m| m.uid()),
                |path| fs::symlink_metadata(path).ok().is_some_and(|m| m.file_type().is_file()),
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            // macOS and Windows self-replacement cannot be tested on Linux CI, so offer the
            // verified download page safely there instead.
            Self::ManualDownload
        }
    }

    /// Returns the manifest artifact key for the current OS, processor architecture, and install kind.
    #[must_use]
    pub fn artifact_key(&self) -> Option<String> {
        let arch = match std::env::consts::ARCH {
            "x86_64" => "x86_64",
            "aarch64" => "aarch64",
            _ => return None,
        };
        match self {
            Self::AppImage(_) => Some(format!("linux-{arch}-appimage")),
            Self::UserBinary(_) => Some(format!("linux-{arch}-binary")),
            Self::SystemPackage => None,
            Self::ManualDownload => {
                let os = match std::env::consts::OS {
                    "macos" => "macos",
                    "windows" => "windows",
                    "linux" => "linux",
                    _ => return None,
                };
                Some(format!("{os}-{arch}"))
            }
        }
    }

    /// Target executable path replaced when the person presses "Restart to update", if supported.
    #[must_use]
    pub fn replaceable_path(&self) -> Option<&Path> {
        match self {
            Self::AppImage(path) | Self::UserBinary(path) => Some(path.as_path()),
            Self::SystemPackage | Self::ManualDownload => None,
        }
    }
}

/// Pure Linux install-kind classifier so unit tests can verify every ownership and path rule
/// without touching the host system.
#[must_use]
pub fn classify_linux_install(
    appimage: Option<&Path>,
    exe: &Path,
    current_uid: u32,
    path_uid: impl Fn(&Path) -> Option<u32>,
    is_regular_file: impl Fn(&Path) -> bool,
) -> InstallKind {
    if let Some(img) = appimage {
        let parent_owned = img.parent().and_then(&path_uid) == Some(current_uid);
        let file_owned = path_uid(img) == Some(current_uid);
        if is_regular_file(img) && file_owned && parent_owned && !is_linux_system_path(img) {
            return InstallKind::AppImage(img.to_path_buf());
        }
        return InstallKind::SystemPackage;
    }
    if is_linux_system_path(exe) {
        return InstallKind::SystemPackage;
    }
    let parent_owned = exe.parent().and_then(&path_uid) == Some(current_uid);
    let file_owned = path_uid(exe) == Some(current_uid);
    if is_regular_file(exe) && file_owned && parent_owned { InstallKind::UserBinary(exe.to_path_buf()) } else { InstallKind::SystemPackage }
}

/// Returns `true` when `path` lies inside a standard Linux system-managed prefix.
fn is_linux_system_path(path: &Path) -> bool {
    let text = path.to_string_lossy();
    LINUX_SYSTEM_PREFIXES.iter().any(|prefix| text.starts_with(prefix))
}

/// Context passed to [`verify_manifest`] describing the trusted keys, current release, and clock.
///
/// The lifetime `'a` ties borrowed slices and strings to the caller's configuration.
#[derive(Clone, Copy, Debug)]
pub struct VerifyContext<'a> {
    /// Trusted Ed25519 public keys built into the app.
    pub keys: &'a [TrustedKey],
    /// Version of the running app; older versions in the manifest are refused.
    pub current_version: &'a Version,
    /// Release channel requested by the person (`Stable` or `Beta`).
    pub expected_channel: UpdateChannel,
    /// Target artifact key for this OS, architecture, and install kind, if self-update applies.
    pub artifact_key: Option<&'a str>,
    /// Fallback HTTPS download page URL used when a manifest omits `download_page`.
    pub fallback_download_page: &'a str,
    /// Current wall-clock timestamp used to refuse expired manifests.
    pub now: Timestamp,
    /// Allows `http://127.0.0.1` / `http://[::1]` artifact URLs only for local tests; always `false` in production.
    pub allow_loopback_http: bool,
}

/// Verifies a signed manifest envelope using [`VerifyContext::keys`] **before** parsing the inner
/// JSON payload.
///
/// # Errors
///
/// Returns [`UpdateError`] when the envelope is oversized, invalid JSON, unsigned or badly signed,
/// expired, on the wrong channel, older than `current_version`, or contains an insecure or
/// malformed artifact entry.
pub fn verify_manifest(raw: &[u8], ctx: &VerifyContext<'_>) -> Result<ManifestDecision, UpdateError> {
    if raw.is_empty() || raw.len() > MAX_MANIFEST_BYTES {
        return Err(UpdateError::InvalidManifest("manifest exceeds size limit".into()));
    }
    if ctx.keys.is_empty() {
        return Err(UpdateError::BadSignature);
    }
    let envelope: SignedManifestEnvelope =
        serde_json::from_slice(raw).map_err(|_| UpdateError::InvalidManifest("envelope is not valid JSON".into()))?;
    if envelope.signatures.is_empty() || envelope.signatures.len() > MAX_SIGNATURES {
        return Err(UpdateError::BadSignature);
    }
    if envelope.payload.len() > MAX_MANIFEST_BYTES * 2 {
        return Err(UpdateError::InvalidManifest("encoded payload too large".into()));
    }
    let payload_bytes =
        BASE64.decode(envelope.payload.trim()).map_err(|_| UpdateError::InvalidManifest("payload is not valid base64".into()))?;
    if payload_bytes.is_empty() || payload_bytes.len() > MAX_MANIFEST_BYTES {
        return Err(UpdateError::InvalidManifest("decoded payload exceeds size limit".into()));
    }

    // Verify at least one Ed25519 signature over the exact raw payload bytes BEFORE parsing it.
    let verified = envelope.signatures.iter().any(|entry| {
        let Ok(sig_bytes) = BASE64.decode(entry.signature.trim()) else {
            return false;
        };
        if sig_bytes.len() != 64 {
            return false;
        }
        ctx.keys.iter().any(|key| {
            let public_key = UnparsedPublicKey::new(&ED25519, &key.bytes);
            public_key.verify(&payload_bytes, &sig_bytes).is_ok()
        })
    });
    if !verified {
        return Err(UpdateError::BadSignature);
    }

    // Only now that authenticity is proven do we deserialize the inner JSON payload.
    let payload: ManifestPayload =
        serde_json::from_slice(&payload_bytes).map_err(|_| UpdateError::InvalidManifest("payload JSON is invalid".into()))?;
    if payload.schema != 1 {
        return Err(UpdateError::InvalidManifest("unsupported manifest schema".into()));
    }
    if payload.channel != ctx.expected_channel {
        return Err(UpdateError::WrongChannel);
    }
    if payload.expires_at <= payload.published_at || ctx.now >= payload.expires_at {
        return Err(UpdateError::Expired);
    }
    let offered = Version::parse(&payload.version).ok_or_else(|| UpdateError::InvalidManifest("invalid version".into()))?;
    match offered.cmp(ctx.current_version) {
        Ordering::Less => return Err(UpdateError::Downgrade),
        Ordering::Equal => return Ok(ManifestDecision::UpToDate),
        Ordering::Greater => {}
    }

    let download_page = match payload.download_page.as_deref() {
        Some(url) => {
            validate_https_url(url)?;
            url.to_owned()
        }
        None => {
            validate_https_url(ctx.fallback_download_page)?;
            ctx.fallback_download_page.to_owned()
        }
    };

    let artifact = match ctx.artifact_key.and_then(|key| payload.artifacts.get(key)) {
        Some(entry) => {
            validate_download_url(&entry.url, ctx.allow_loopback_http)?;
            if entry.size == 0 || entry.size > MAX_UPDATE_BYTES {
                return Err(UpdateError::WrongSize);
            }
            let sha256 = decode_sha256_hex(&entry.sha256).ok_or(UpdateError::WrongHash)?;
            Some(VerifiedArtifact { url: entry.url.clone(), size: entry.size, sha256 })
        }
        None => None,
    };

    Ok(ManifestDecision::Available { version: offered, download_page, artifact })
}

/// Validates that `raw` is a clean `https://` URL with no embedded credentials.
fn validate_https_url(raw: &str) -> Result<Url, UpdateError> {
    let url = Url::parse(raw).map_err(|_| UpdateError::InsecureUrl)?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() || url.host_str().is_none() {
        return Err(UpdateError::InsecureUrl);
    }
    Ok(url)
}

/// Validates a download URL, enforcing HTTPS in production and allowing only `127.0.0.1` / `[::1]`
/// HTTP when `allow_loopback_http` is set by local tests.
fn validate_download_url(raw: &str, allow_loopback_http: bool) -> Result<Url, UpdateError> {
    let url = Url::parse(raw).map_err(|_| UpdateError::InsecureUrl)?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(UpdateError::InsecureUrl);
    }
    match url.scheme() {
        "https" if url.host_str().is_some() => Ok(url),
        "http" if allow_loopback_http => {
            let is_loopback = match url.host() {
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                _ => false,
            };
            if is_loopback { Ok(url) } else { Err(UpdateError::InsecureUrl) }
        }
        _ => Err(UpdateError::InsecureUrl),
    }
}

/// Decodes a 64-character hex string into a 32-byte SHA-256 digest.
#[must_use]
pub fn decode_sha256_hex(raw: &str) -> Option<[u8; 32]> {
    let bytes = raw.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, &[hi_b, lo_b]) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let hi = hex_nibble(hi_b)?;
        let lo = hex_nibble(lo_b)?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

/// Converts one ASCII hex digit byte into its 4-bit value.
fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Builds a hardened [`reqwest::Client`] for update checks and downloads.
///
/// Refuses every redirect to plain `http://` (even in local test mode), caps redirect hops at
/// [`MAX_REDIRECTS`], sends a static `User-Agent: Rivet` header, and attaches no user credentials.
///
/// # Errors
///
/// Returns [`UpdateError::Network`] if TLS or client initialization fails.
pub fn build_http_client(https_only: bool, total_timeout: Duration) -> Result<reqwest::Client, UpdateError> {
    let redirect = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        // Always refuse any redirect to non-HTTPS so an attacker cannot downgrade a download.
        if attempt.url().scheme() != "https" {
            return attempt.error(REFUSED_REDIRECT);
        }
        attempt.follow()
    });
    reqwest::Client::builder()
        .https_only(https_only)
        .redirect(redirect)
        .user_agent(UPDATE_USER_AGENT)
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .timeout(total_timeout)
        .build()
        .map_err(|_| UpdateError::Network("could not initialize HTTPS client".into()))
}

/// Fetches a signed manifest over HTTPS with a strict [`MAX_MANIFEST_BYTES`] ceiling.
///
/// # Errors
///
/// Returns [`UpdateError`] on non-HTTPS URLs, HTTP errors, redirects to plain HTTP, or oversized
/// response bodies.
pub async fn fetch_manifest(url: &str, allow_loopback_http: bool) -> Result<Vec<u8>, UpdateError> {
    validate_download_url(url, allow_loopback_http)?;
    let client = build_http_client(!allow_loopback_http, MANIFEST_TIMEOUT)?;
    let response = client.get(url).send().await.map_err(classify_reqwest_error)?;
    if !response.status().is_success() {
        return Err(UpdateError::Network(format!("HTTP {}", response.status().as_u16())));
    }
    if let Some(len) = response.content_length()
        && len > MAX_MANIFEST_BYTES as u64
    {
        return Err(UpdateError::InvalidManifest("manifest Content-Length exceeds limit".into()));
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(classify_reqwest_error)?;
        if body.len().saturating_add(chunk.len()) > MAX_MANIFEST_BYTES {
            return Err(UpdateError::InvalidManifest("manifest body exceeds limit".into()));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Streams a verified artifact into a private staging directory, enforcing exact byte size and
/// SHA-256 digest before renaming the file into place.
///
/// On any error, size mismatch, or hash mismatch, the temporary download file is deleted.
///
/// # Errors
///
/// Returns [`UpdateError`] when the download fails, redirects to plain HTTP, exceeds `max_bytes`,
/// has the wrong size, or fails its SHA-256 check.
pub async fn download_artifact(
    artifact: &VerifiedArtifact,
    staging_dir: &Path,
    version: &str,
    max_bytes: u64,
    progress: Option<Arc<AtomicU64>>,
    allow_loopback_http: bool,
) -> Result<PathBuf, UpdateError> {
    validate_download_url(&artifact.url, allow_loopback_http)?;
    let cap = max_bytes.min(MAX_UPDATE_BYTES);
    if artifact.size == 0 || artifact.size > cap {
        return Err(UpdateError::WrongSize);
    }
    ensure_private_dir(staging_dir).map_err(|_| UpdateError::Install("Couldn't create the private updates folder.".into()))?;

    let client = build_http_client(!allow_loopback_http, DOWNLOAD_TIMEOUT)?;
    let response = client.get(&artifact.url).send().await.map_err(classify_reqwest_error)?;
    if !response.status().is_success() {
        return Err(UpdateError::Network(format!("HTTP {}", response.status().as_u16())));
    }
    if let Some(len) = response.content_length()
        && len != artifact.size
    {
        return Err(UpdateError::WrongSize);
    }

    let safe_ver: String = version.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-') { c } else { '_' }).collect();
    let temp_path = staging_dir.join(format!("download-{safe_ver}-{}.part", std::process::id()));
    let final_path = staging_dir.join(format!("staged-{safe_ver}"));
    let mut file =
        create_private_file(&temp_path).map_err(|_| UpdateError::Install("Couldn't create the temporary update file.".into()))?;

    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut stream = response.bytes_stream();
    let write_result: Result<(), UpdateError> = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(classify_reqwest_error)?;
            let next = downloaded.checked_add(chunk.len() as u64).ok_or(UpdateError::WrongSize)?;
            if next > artifact.size || next > cap {
                return Err(UpdateError::WrongSize);
            }
            file.write_all(&chunk).map_err(|_| UpdateError::Install("Couldn't write the downloaded update.".into()))?;
            hasher.update(&chunk);
            downloaded = next;
            if let Some(counter) = &progress {
                counter.store(downloaded, AtomicOrdering::Release);
            }
        }
        file.sync_all().map_err(|_| UpdateError::Install("Couldn't flush the downloaded update to disk.".into()))?;
        Ok(())
    }
    .await;

    // Close the file handle before checking, removing, or renaming (required on Windows too).
    drop(file);
    if let Err(err) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }
    if downloaded != artifact.size {
        let _ = fs::remove_file(&temp_path);
        return Err(UpdateError::WrongSize);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    if !constant_time_eq(&digest, &artifact.sha256) {
        let _ = fs::remove_file(&temp_path);
        return Err(UpdateError::WrongHash);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o700)).is_err() {
            let _ = fs::remove_file(&temp_path);
            return Err(UpdateError::Install("Couldn't mark the downloaded update as executable.".into()));
        }
    }
    if fs::rename(&temp_path, &final_path).is_err() {
        let _ = fs::remove_file(&temp_path);
        return Err(UpdateError::Install("Couldn't stage the verified update file.".into()));
    }
    Ok(final_path)
}

/// Maps a [`reqwest::Error`] into [`UpdateError::InsecureUrl`] when the custom redirect policy
/// refused plain HTTP, or [`UpdateError::Network`] otherwise.
fn classify_reqwest_error(error: reqwest::Error) -> UpdateError {
    // reqwest's own text only says what failed. The reason is in the errors that it wraps.
    let causes = std::iter::successors(Some(&error as &dyn std::error::Error), |cause| cause.source());
    let refused = causes.map(ToString::to_string).any(|text| text.contains(REFUSED_REDIRECT) || text.contains("URL scheme is not allowed"));
    if refused { UpdateError::InsecureUrl } else { UpdateError::Network("request failed".into()) }
}

/// Record of an atomic executable replacement that can be rolled back if relaunching fails.
#[derive(Debug)]
pub struct AppliedUpdate {
    /// Replaced executable path.
    pub target: PathBuf,
    /// Hard link to the previous executable, kept until the new process starts.
    backup: PathBuf,
}

impl AppliedUpdate {
    /// Removes the temporary backup file after the new process has started cleanly.
    pub fn commit(self) {
        let _ = fs::remove_file(self.backup);
    }

    /// Restores the previous executable after a failed restart.
    ///
    /// # Errors
    ///
    /// Returns the filesystem error if the backup cannot replace the new binary.
    pub fn rollback(self) -> io::Result<()> {
        fs::rename(self.backup, self.target)
    }

    /// Reports what remains on disk if the operating system cannot launch the new app.
    fn restore_after_failed_start(self) -> String {
        match self.rollback() {
            Ok(()) => "The updated app couldn't start. Rivet restored the previous version. Try again later.".into(),
            Err(_) => "Rivet couldn't start the update or restore the previous version. Reinstall Rivet before you quit.".into(),
        }
    }
}

/// Atomically replaces `target` with `staged` after re-checking `staged`'s SHA-256 digest.
///
/// Copies `staged` into a sibling temporary file inside `target`'s parent directory so the final
/// `fs::rename` stays on one filesystem. On any error before the rename succeeds, cleans up the
/// temporary file and leaves `target` untouched.
///
/// # Errors
///
/// Returns [`UpdateError::WrongHash`] if `staged` no longer matches `expected_sha256`, or
/// [`UpdateError::Install`] if copying, permissions, backup creation, or atomic rename fails.
pub fn apply_staged_update(staged: &Path, expected_sha256: &[u8; 32], target: &Path) -> Result<AppliedUpdate, UpdateError> {
    let staged_meta = fs::symlink_metadata(staged).map_err(|_| UpdateError::Install("The downloaded update file is missing.".into()))?;
    if !staged_meta.file_type().is_file() {
        return Err(UpdateError::Install("The downloaded update path is not a regular file.".into()));
    }
    let actual_hash = hash_file(staged).map_err(|_| UpdateError::Install("Couldn't read the downloaded update file.".into()))?;
    if !constant_time_eq(&actual_hash, expected_sha256) {
        return Err(UpdateError::WrongHash);
    }

    let parent = target.parent().ok_or_else(|| UpdateError::Install("Couldn't find the app's install folder.".into()))?;
    let target_meta =
        fs::symlink_metadata(target).map_err(|_| UpdateError::Install("Couldn't inspect the installed app binary.".into()))?;
    if target_meta.file_type().is_symlink() || !target_meta.file_type().is_file() {
        return Err(UpdateError::Install("Rivet only replaces a regular executable file.".into()));
    }

    let pid = std::process::id();
    let temp_new = parent.join(format!(".rivet-update-{pid}.new"));
    let backup = parent.join(format!(".rivet-update-{pid}.bak"));
    let _ = fs::remove_file(&temp_new);

    // Copy into the target directory so `fs::rename` is atomic on POSIX filesystems.
    if let Err(err) = copy_and_sync(staged, &temp_new) {
        let _ = fs::remove_file(&temp_new);
        return Err(UpdateError::Install(format!("Couldn't prepare the new app file ({}). The old copy was kept.", err.kind())));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Preserve the existing executable's permissions (at least owner rwx).
        let mode = target_meta.permissions().mode() | 0o700;
        if fs::set_permissions(&temp_new, fs::Permissions::from_mode(mode)).is_err() {
            let _ = fs::remove_file(&temp_new);
            return Err(UpdateError::Install("Couldn't set permissions on the new app file. The old copy was kept.".into()));
        }
    }

    // Never overwrite a backup left behind by a failed rollback.
    if fs::hard_link(target, &backup).is_err() {
        let _ = fs::remove_file(&temp_new);
        return Err(UpdateError::Install("Rivet couldn't back up the app. Install the update manually.".into()));
    }
    if let Err(err) = fs::rename(&temp_new, target) {
        let _ = fs::remove_file(&temp_new);
        let _ = fs::remove_file(&backup);
        return Err(UpdateError::Install(format!("Couldn't replace the app ({}). The old copy was kept.", err.kind())));
    }

    Ok(AppliedUpdate { target: target.to_path_buf(), backup })
}

/// Computes the SHA-256 digest of a file on disk using a fixed-size streaming buffer.
fn hash_file(path: &Path) -> io::Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

/// Copies `src` to a brand-new `dst` file and flushes it to disk with `sync_all`.
fn copy_and_sync(src: &Path, dst: &Path) -> io::Result<()> {
    let mut input = File::open(src)?;
    let mut output = create_private_file(dst)?;
    io::copy(&mut input, &mut output)?;
    output.sync_all()
}

/// Creates a private directory (mode `0o700` on Unix), rejecting symlinks.
fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "updates path is not a directory"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir)?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)?;
    }
    Ok(())
}

/// Creates a new file with owner-only permissions (`0o600` on Unix).
fn create_private_file(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(path)
    }
    #[cfg(not(unix))]
    {
        fs::OpenOptions::new().create_new(true).write(true).open(path)
    }
}

/// Constant-time 32-byte equality check for SHA-256 digests.
fn constant_time_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Computes the next automatic check delay in seconds: 6 hours plus or minus 30 minutes of jitter.
#[must_use]
pub fn next_check_interval_secs() -> i64 {
    let offset: i64 = rand::rng().random_range(-CHECK_JITTER_SECS..=CHECK_JITTER_SECS);
    CHECK_INTERVAL_SECS + offset
}

/// Current status of the updater shown in Preferences and the quiet sidebar notice.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpdateStatus {
    /// This build has no update URL or public keys configured.
    #[default]
    Disabled,
    /// Configured, waiting for the first check.
    Idle,
    /// Checking the signed manifest right now.
    Checking,
    /// Verified manifest matches the running version.
    UpToDate,
    /// Downloading the verified package in the background.
    Downloading {
        /// Version being downloaded.
        version: String,
        /// Bytes downloaded so far.
        downloaded: u64,
        /// Total expected bytes from the signed manifest.
        total: u64,
    },
    /// Rivet is preparing the replacement and restarting. Only one install can run at a time.
    Installing {
        /// Version shown in the progress notice.
        version: String,
    },
    /// Package downloaded and verified; waiting for the person to press "Restart to update".
    ReadyToInstall {
        /// Ready version string.
        version: String,
        /// Verified staged executable path inside the private updates folder.
        staged_path: PathBuf,
        /// Verified SHA-256 digest re-checked right before replacement.
        sha256: [u8; 32],
    },
    /// A newer signed release is available on a platform that uses the download page.
    ManualAvailable {
        /// Newer version string.
        version: String,
        /// Verified HTTPS download page URL.
        download_page: String,
    },
    /// A newer signed release is available, and this Linux copy is managed by a package manager.
    SystemPackageAvailable {
        /// Newer version string.
        version: String,
    },
    /// The last check, download, or install failed with a plain message.
    Failed {
        /// Plain explanation shown in Preferences and (when appropriate) the quiet notice.
        message: String,
    },
}

/// Result of one background update check (and optional artifact download).
#[derive(Debug)]
enum CheckOutcome {
    /// Already running the latest release on this channel.
    UpToDate,
    /// Package downloaded and verified on disk, ready for restart.
    ReadyToInstall {
        /// New version string.
        version: String,
        /// Verified staged file path.
        staged_path: PathBuf,
        /// Verified SHA-256 digest.
        sha256: [u8; 32],
    },
    /// Newer release found on a system that opens the download page instead of self-replacing.
    ManualAvailable {
        /// New version string.
        version: String,
        /// Verified HTTPS download page URL.
        download_page: String,
    },
    /// Newer release found on a Linux system package install.
    SystemPackageAvailable {
        /// New version string.
        version: String,
    },
    /// Check or download failed cleanly.
    Failed(UpdateError),
}

/// Shared progress bridge updated by the background download task and polled on [`App::tick`].
struct DownloadTracker {
    /// `(version, total_bytes)` set as soon as the verified package download begins.
    started: std::sync::Mutex<Option<(String, u64)>>,
    /// Bytes downloaded so far.
    downloaded: Arc<AtomicU64>,
}

/// Updater state owned by [`App`].
pub struct UpdateState {
    /// Build-time update configuration, or `None` when updates are compiled off.
    pub config: Option<UpdateConfig>,
    /// Detected install kind controlling self-replacement vs download page vs package manager.
    pub install_kind: InstallKind,
    /// Private folder where downloaded update binaries are staged.
    pub staging_dir: Option<PathBuf>,
    /// Current updater status.
    pub status: UpdateStatus,
    /// Timestamp of the last completed update check, if any.
    pub last_checked: Option<Timestamp>,
    /// Next scheduled automatic check time.
    pub next_check_at: Option<Timestamp>,
    /// Version (or `"failed"`) dismissed from the quiet sidebar notice.
    pub dismissed_notice: Option<String>,
    /// Monotonic counter invalidating stale background checks after channel switches or retries.
    generation: u64,
    /// Shared progress tracker updated from the background download task and read on [`App::tick`].
    download_tracker: Option<Arc<DownloadTracker>>,
    /// Profile resolved from the command line or environment at startup.
    pub(crate) profile: Option<String>,
    /// Hook run right before spawning the replacement binary to release the single-instance lock.
    on_before_relaunch: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Default for UpdateState {
    fn default() -> Self {
        Self {
            config: None,
            install_kind: InstallKind::ManualDownload,
            staging_dir: None,
            status: UpdateStatus::Disabled,
            last_checked: None,
            next_check_at: None,
            dismissed_notice: None,
            generation: 0,
            download_tracker: None,
            profile: None,
            on_before_relaunch: None,
        }
    }
}

impl fmt::Debug for UpdateState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpdateState")
            .field("configured", &self.config.is_some())
            .field("install_kind", &self.install_kind)
            .field("status", &self.status)
            .field("last_checked", &self.last_checked)
            .finish_non_exhaustive()
    }
}

impl UpdateState {
    /// Returns `true` when this build has update settings configured.
    #[must_use]
    pub const fn is_configured(&self) -> bool {
        self.config.is_some()
    }

    /// Configures live updates using `config`, `install_kind`, `staging_dir`, and `now`.
    pub fn configure(&mut self, config: Option<UpdateConfig>, install_kind: InstallKind, staging_dir: Option<PathBuf>, now: Timestamp) {
        self.config = config;
        self.install_kind = install_kind;
        self.staging_dir = staging_dir;
        if self.config.is_some() {
            self.status = UpdateStatus::Idle;
            self.next_check_at = now.checked_add(SignedDuration::from_secs(INITIAL_CHECK_DELAY_SECS)).ok();
        } else {
            self.status = UpdateStatus::Disabled;
            self.next_check_at = None;
        }
    }

    /// Installs a hook invoked right before relaunching into an updated binary (to release the
    /// single-instance lock).
    pub fn set_before_relaunch(&mut self, hook: Arc<dyn Fn() + Send + Sync>) {
        self.on_before_relaunch = Some(hook);
    }

    /// Whether the quiet sidebar notice should be visible right now.
    #[must_use]
    pub fn shows_sidebar_notice(&self) -> bool {
        match &self.status {
            UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. } => true,
            UpdateStatus::ReadyToInstall { version, .. } | UpdateStatus::ManualAvailable { version, .. } => {
                self.dismissed_notice.as_deref() != Some(version.as_str())
            }
            UpdateStatus::Failed { .. } => self.dismissed_notice.as_deref() != Some("failed"),
            UpdateStatus::Disabled
            | UpdateStatus::Idle
            | UpdateStatus::Checking
            | UpdateStatus::UpToDate
            | UpdateStatus::SystemPackageAvailable { .. } => false,
        }
    }
}

impl App {
    /// Advances update progress and starts periodic background checks every ~6 hours with jitter.
    pub(crate) fn tick_updates(&mut self, now: Timestamp) {
        if let Some(tracker) = &self.updates.download_tracker {
            let bytes = tracker.downloaded.load(AtomicOrdering::Acquire);
            if let UpdateStatus::Downloading { downloaded, total, .. } = &mut self.updates.status {
                *downloaded = bytes.min(*total);
            } else if matches!(self.updates.status, UpdateStatus::Checking)
                && let Some((version, total)) = tracker.started.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
            {
                self.updates.status = UpdateStatus::Downloading { version, downloaded: bytes.min(total), total };
            }
        }
        if !self.updates.is_configured() || !self.preferences.auto_updates {
            return;
        }
        if matches!(
            self.updates.status,
            UpdateStatus::Checking
                | UpdateStatus::Downloading { .. }
                | UpdateStatus::Installing { .. }
                | UpdateStatus::ReadyToInstall { .. }
        ) {
            return;
        }
        if self.updates.next_check_at.is_some_and(|at| now >= at) {
            self.check_for_updates(false);
        }
    }

    /// Toggles automatic background update checks and saves preferences.
    pub fn toggle_auto_updates(&mut self) {
        if !self.updates.is_configured() {
            return;
        }
        self.preferences.auto_updates = !self.preferences.auto_updates;
        self.save_preferences();
        if self.preferences.auto_updates {
            self.updates.next_check_at = self.now.checked_add(SignedDuration::from_secs(next_check_interval_secs())).ok();
        } else {
            self.updates.next_check_at = None;
        }
    }

    /// Changes the update release channel (`Stable` or `Beta`), saves preferences, and checks.
    pub fn set_update_channel(&mut self, channel: UpdateChannel) {
        if !self.updates.is_configured() || self.preferences.update_channel == channel {
            return;
        }
        self.preferences.update_channel = channel;
        self.save_preferences();
        self.updates.dismissed_notice = None;
        self.check_for_updates(true);
    }

    /// Dismisses the quiet sidebar update notice for the current offered version or failure.
    pub fn dismiss_update_notice(&mut self) {
        let key = match &self.updates.status {
            UpdateStatus::ReadyToInstall { version, .. } | UpdateStatus::ManualAvailable { version, .. } => Some(version.clone()),
            UpdateStatus::Failed { .. } => Some("failed".to_owned()),
            _ => None,
        };
        if let Some(key) = key {
            self.updates.dismissed_notice = Some(key);
        }
    }

    /// Starts a signed manifest check (and background download when supported) off the UI thread.
    pub fn check_for_updates(&mut self, manual: bool) {
        let Some(config) = self.updates.config.clone() else { return };
        if matches!(self.updates.status, UpdateStatus::Checking | UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. }) {
            return;
        }
        let channel = self.preferences.update_channel;
        let Some(manifest_url) = config.url_for(channel) else { return };
        let Some(current) = Version::parse(CURRENT_VERSION) else { return };

        self.updates.generation += 1;
        let generation = self.updates.generation;
        self.updates.status = UpdateStatus::Checking;
        if manual {
            self.updates.dismissed_notice = None;
        }
        // Schedule the next check immediately so errors still respect the 6-hour jittered cadence.
        self.updates.next_check_at = self.now.checked_add(SignedDuration::from_secs(next_check_interval_secs())).ok();

        let install_kind = self.updates.install_kind.clone();
        let staging_dir = self.updates.staging_dir.clone();
        let tracker = Arc::new(DownloadTracker { started: std::sync::Mutex::new(None), downloaded: Arc::new(AtomicU64::new(0)) });
        self.updates.download_tracker = Some(Arc::clone(&tracker));

        self.backend.spawn(
            async move {
                let raw = match fetch_manifest(&manifest_url, false).await {
                    Ok(bytes) => bytes,
                    Err(err) => return CheckOutcome::Failed(err),
                };
                let artifact_key = install_kind.artifact_key();
                let decision = match verify_manifest(
                    &raw,
                    &VerifyContext {
                        keys: &config.keys,
                        current_version: &current,
                        expected_channel: channel,
                        artifact_key: artifact_key.as_deref(),
                        fallback_download_page: &config.download_page,
                        now: Timestamp::now(),
                        allow_loopback_http: false,
                    },
                ) {
                    Ok(decision) => decision,
                    Err(err) => return CheckOutcome::Failed(err),
                };
                match decision {
                    ManifestDecision::UpToDate => CheckOutcome::UpToDate,
                    ManifestDecision::Available { version, download_page, artifact } => {
                        let ver_str = version.to_string();
                        match install_kind {
                            InstallKind::SystemPackage => CheckOutcome::SystemPackageAvailable { version: ver_str },
                            InstallKind::ManualDownload => CheckOutcome::ManualAvailable { version: ver_str, download_page },
                            InstallKind::AppImage(_) | InstallKind::UserBinary(_) => {
                                let (Some(artifact), Some(dir)) = (artifact, staging_dir) else {
                                    return CheckOutcome::ManualAvailable { version: ver_str, download_page };
                                };
                                *tracker.started.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                                    Some((ver_str.clone(), artifact.size));
                                match download_artifact(
                                    &artifact,
                                    &dir,
                                    &ver_str,
                                    MAX_UPDATE_BYTES,
                                    Some(Arc::clone(&tracker.downloaded)),
                                    false,
                                )
                                .await
                                {
                                    Ok(staged_path) => {
                                        CheckOutcome::ReadyToInstall { version: ver_str, staged_path, sha256: artifact.sha256 }
                                    }
                                    Err(err) => CheckOutcome::Failed(err),
                                }
                            }
                        }
                    }
                }
            },
            move |app, outcome| {
                if app.updates.generation != generation {
                    return;
                }
                app.updates.download_tracker = None;
                if app.preferences.update_channel != channel {
                    // The person picked another channel while this check ran. Its answer is for the
                    // old channel, so drop it and ask again.
                    app.updates.status = UpdateStatus::Idle;
                    app.check_for_updates(manual);
                    return;
                }
                app.updates.last_checked = Some(app.now);
                app.updates.status = match outcome {
                    CheckOutcome::UpToDate => UpdateStatus::UpToDate,
                    CheckOutcome::ReadyToInstall { version, staged_path, sha256 } => {
                        UpdateStatus::ReadyToInstall { version, staged_path, sha256 }
                    }
                    CheckOutcome::ManualAvailable { version, download_page } => UpdateStatus::ManualAvailable { version, download_page },
                    CheckOutcome::SystemPackageAvailable { version } => UpdateStatus::SystemPackageAvailable { version },
                    CheckOutcome::Failed(err) => {
                        let message = err.user_message();
                        if !manual {
                            // Keep silent on background network glitches; still surface errors in Preferences.
                            app.updates.dismissed_notice = Some("failed".to_owned());
                        }
                        UpdateStatus::Failed { message }
                    }
                };
            },
        );
    }

    /// Starts one background install when the person presses “Restart to update”.
    pub fn restart_to_update(&mut self) {
        let UpdateStatus::ReadyToInstall { version, staged_path, sha256 } = &self.updates.status else {
            return;
        };
        let Some(target) = self.updates.install_kind.replaceable_path().map(Path::to_path_buf) else {
            return;
        };
        let (staged, expected_hash) = (staged_path.clone(), *sha256);
        self.updates.status = UpdateStatus::Installing { version: version.clone() };
        self.updates.dismissed_notice = None;
        self.backend.background(
            move || apply_staged_update(&staged, &expected_hash, &target).map(|update| (update, staged)),
            |app, result| match result {
                Ok((update, staged)) => app.relaunch_update(update, staged),
                Err(error) => app.install_failed(error.user_message()),
            },
        );
    }

    /// Includes edits made during installation in the final save before releasing the instance lock.
    fn relaunch_update(&mut self, update: AppliedUpdate, staged: PathBuf) {
        let flush = self.prepare_flush();
        let release = self.updates.on_before_relaunch.clone();
        let mut command = relaunch_command(&update.target, self.updates.profile.as_deref());
        self.backend.background(
            move || {
                flush();
                if let Some(release) = release {
                    release();
                }
                if command.spawn().is_err() {
                    return Err(update.restore_after_failed_start());
                }
                update.commit();
                let _ = fs::remove_file(staged);
                Ok(())
            },
            |app, result| match result {
                Ok(()) => app.notifications.quit(),
                Err(message) => app.install_failed(message),
            },
        );
    }

    /// Keeps the window open and explains how to recover from an install failure.
    fn install_failed(&mut self, message: String) {
        self.updates.status = UpdateStatus::Failed { message: message.clone() };
        self.toast_error(message);
    }
}

/// Builds a restart command without replaying a startup link or a background launch.
pub(crate) fn relaunch_command(target: &Path, profile: Option<&str>) -> std::process::Command {
    let mut command = std::process::Command::new(target);
    if let Some(name) = profile {
        command.args(["--profile", name]);
    }
    command
}

#[cfg(test)]
mod tests {
    //! Update recovery without launching another process.

    use super::*;

    /// A missing backup must never produce a success message.
    #[test]
    fn failed_rollback_reports_recovery_instructions() {
        let dir = tempfile::tempdir().unwrap();
        let update = AppliedUpdate { target: dir.path().join("app"), backup: dir.path().join("missing") };
        assert!(update.restore_after_failed_start().contains("Reinstall"));
    }
}
