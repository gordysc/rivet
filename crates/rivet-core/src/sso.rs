//! OpenID Connect single sign-on: organisation configuration and desktop sign-in.
//!
//! The desktop app uses an RFC 8252 loopback redirect (`http://127.0.0.1:<port>/...` or
//! `http://[::1]:<port>/...`) rather than a custom `rivet://` URI scheme. Loopback listeners need
//! no OS protocol registration on Linux, macOS, or Windows, and binding an ephemeral local port
//! gives the app exclusive ownership of the callback so another local application cannot hijack
//! the one-time exchange code (RFC 8252 Section 8.1).

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use url::{Host, Url};

use crate::account::{Secret, Session};
use crate::member::Update;
use crate::{ApiError, Empty, OrgId, SsoProviderId, WorkspaceId, method};

/// Fixed path on the Rivet server that receives callbacks from the identity provider.
pub const CALLBACK_PATH: &str = "/auth/sso/callback";

/// Most email domains one organisation's SSO provider may cover.
pub const MAX_SSO_DOMAINS: usize = 50;

/// Longest loopback redirect URI accepted from the desktop app, in bytes.
pub const MAX_REDIRECT_URI_LEN: usize = 256;

/// Longest client ID accepted for an OpenID Connect provider, in characters.
pub const MAX_CLIENT_ID_LEN: usize = 256;

/// Longest issuer URL accepted for an OpenID Connect provider, in bytes.
pub const MAX_ISSUER_URL_LEN: usize = 512;

/// Exact length of a base64url-encoded (without padding) SHA-256 PKCE `S256` challenge.
const PKCE_S256_CHALLENGE_LEN: usize = 43;

/// Shortest allowed RFC 7636 PKCE `code_verifier`, in bytes.
const MIN_PKCE_VERIFIER_LEN: usize = 43;

/// Longest allowed RFC 7636 PKCE `code_verifier`, in bytes.
const MAX_PKCE_VERIFIER_LEN: usize = 128;

/// Lowest ephemeral port accepted on a loopback redirect URI (excludes privileged ports).
const MIN_LOOPBACK_PORT: u16 = 1024;

/// An organisation's OpenID Connect identity provider as returned to organisation admins.
///
/// The client secret is never returned; [`has_client_secret`](Self::has_client_secret) only says
/// whether one is stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SsoProvider {
    /// Its ID.
    pub id: SsoProviderId,
    /// The organisation that owns this provider.
    pub org_id: OrgId,
    /// The organisation's URL slug, used to start sign-in without an email address.
    pub org_slug: String,
    /// The provider's OpenID Connect issuer URL.
    pub issuer_url: String,
    /// The OAuth 2.0 client identifier registered with the provider.
    pub client_id: String,
    /// Whether an encrypted client secret is stored for this provider.
    pub has_client_secret: bool,
    /// Verified company email domains covered by this provider, sorted and lowercase.
    pub domains: Vec<String>,
    /// Whether first-time sign-in creates a Rivet account automatically.
    pub auto_provision: bool,
    /// Workspace inside the organisation that new SSO sign-ins join automatically, if set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_workspace_id: Option<WorkspaceId>,
    /// Whether password sign-in and password reset are refused for covered domains (except break-glass owners).
    pub required: bool,
    /// The fixed HTTPS callback URL to register with the identity provider, when `RIVET_PUBLIC_URL` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback_url: Option<String>,
    /// When the provider was created.
    pub created_at: Timestamp,
    /// When the provider was last changed.
    pub updated_at: Timestamp,
}

/// Reads an organisation's OpenID Connect provider and operator-verified domains.
///
/// Only admins and owners of `org_id` may call this method.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GetProvider {
    /// The organisation whose provider to read.
    pub org_id: OrgId,
}
method!(GetProvider, "sso.getProvider", Account => GetProviderOutput);

/// An organisation's current SSO configuration and verified domains.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetProviderOutput {
    /// The configured OpenID Connect provider, or `None` when SSO is not set up.
    pub provider: Option<SsoProvider>,
    /// Email domains confirmed for this organisation by the server operator.
    pub verified_domains: Vec<String>,
    /// Fixed callback URL to register with the identity provider, when `RIVET_PUBLIC_URL` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback_url: Option<String>,
}

/// Creates or updates an organisation's OpenID Connect provider.
///
/// Only admins and owners of `org_id` may call this method. Every domain in [`domains`](Self::domains)
/// must be confirmed for this organisation by the server operator (`RIVET_SSO_VERIFIED_DOMAINS`).
/// Turning on [`required`](Self::required) requires at least one organisation owner to have a
/// password set as a break-glass fallback, and immediately ends existing password sessions for
/// covered non-owner accounts.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetProvider {
    /// The organisation to configure.
    pub org_id: OrgId,
    /// The provider's OpenID Connect issuer URL (for example, `https://acme.okta.com`).
    pub issuer_url: String,
    /// The OAuth 2.0 client ID issued by the provider.
    pub client_id: String,
    /// The client secret. Omit to keep the current secret, `null` to clear it, or a value to set it.
    #[serde(default, skip_serializing_if = "Update::is_keep")]
    pub client_secret: Update<Secret>,
    /// Email domains covered by this provider. Must be non-empty and confirmed for this organisation.
    pub domains: Vec<String>,
    /// Create a Rivet account automatically on first SSO sign-in when `true`.
    #[serde(default)]
    pub auto_provision: bool,
    /// Workspace belonging to `org_id` that SSO users join automatically, if set.
    #[serde(default)]
    pub default_workspace_id: Option<WorkspaceId>,
    /// Refuse password sign-in and password reset for covered domains (except break-glass owners).
    #[serde(default)]
    pub required: bool,
}
method!(SetProvider, "sso.setProvider", Account => SsoProvider);

/// Removes an organisation's OpenID Connect provider and stops enforcing SSO for its domains.
///
/// Only admins and owners of `org_id` may call this method.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeleteProvider {
    /// The organisation whose provider to delete.
    pub org_id: OrgId,
}
method!(DeleteProvider, "sso.deleteProvider", Account => Empty);

/// Starts an OpenID Connect sign-in flow for the desktop app.
///
/// Supply either [`email`](Self::email) or [`org_slug`](Self::org_slug), never both. The server
/// looks up providers by email domain or organisation slug only, never revealing whether an email
/// address has an account.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Start {
    /// Work email address used to find the organisation's provider by domain.
    #[serde(default)]
    pub email: Option<String>,
    /// Organisation slug used to find the provider directly.
    #[serde(default)]
    pub org_slug: Option<String>,
    /// Base64url-encoded (no padding) SHA-256 PKCE `S256` challenge generated by the desktop app.
    pub code_challenge: String,
    /// Loopback HTTP URI where the desktop app listens for the one-time exchange code (RFC 8252).
    pub redirect_uri: String,
}
method!(Start, "auth.sso.start", Public => StartOutput);

/// The provider authorization URL to open in the user's system browser.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartOutput {
    /// Full authorization URL at the identity provider.
    pub authorize_url: String,
}

/// Trades the single-use exchange code from the loopback callback for a Rivet [`Session`].
///
/// The caller proves it started the flow by supplying the PKCE [`code_verifier`](Self::code_verifier)
/// whose SHA-256 hash matches the [`Start::code_challenge`] sent earlier.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Finish {
    /// One-time exchange code received on the desktop app's loopback listener.
    pub code: Secret,
    /// PKCE `code_verifier` generated by the desktop app before calling [`Start`].
    pub code_verifier: Secret,
}
method!(Finish, "auth.sso.finish", Public => Session);

/// Validates an RFC 8252 loopback redirect URI for the desktop app.
///
/// Allows only `http://127.0.0.1:<port>/...` and `http://[::1]:<port>/...` with an explicit
/// unprivileged port (`>= 1024`), no credentials, no query string, no fragment, no backslashes,
/// and no dot path segments (including percent-encoded `.`, `..`, `/`, or `\`). Rejects
/// `localhost` hostnames because local host files or DNS can redirect them.
///
/// # Errors
///
/// Returns [`ApiError`] with [`ErrorCode::Invalid`](crate::ErrorCode::Invalid) when `raw` violates
/// any loopback redirect rule.
pub fn validate_loopback_redirect_uri(raw: &str) -> Result<String, ApiError> {
    let invalid = || ApiError::invalid("Use a loopback redirect URI such as http://127.0.0.1:49152/callback.");
    if raw.is_empty() || raw.len() > MAX_REDIRECT_URI_LEN || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(invalid());
    }
    // Check raw path text before `Url::parse` because WHATWG URL parsing normalizes dot segments
    // (`..` / `.`) and treats `\` as a path separator in `http://` URLs.
    if raw.contains('\\') || raw.contains('?') || raw.contains('#') {
        return Err(invalid());
    }
    let Some(after_scheme) = raw.strip_prefix("http://") else {
        return Err(invalid());
    };
    if let Some((_, raw_path)) = after_scheme.split_once('/')
        && has_forbidden_raw_path_segment(raw_path)
    {
        return Err(invalid());
    }
    let url = Url::parse(raw).map_err(|_| invalid())?;
    if url.scheme() != "http" {
        return Err(invalid());
    }
    if !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
        return Err(invalid());
    }
    let is_loopback_literal = match url.host() {
        Some(Host::Ipv4(v4)) => v4.is_loopback() && v4.octets() == [127, 0, 0, 1],
        Some(Host::Ipv6(v6)) => v6.is_loopback(),
        _ => false,
    };
    if !is_loopback_literal {
        return Err(invalid());
    }
    let Some(port) = url.port() else {
        return Err(invalid());
    };
    if port < MIN_LOOPBACK_PORT {
        return Err(invalid());
    }
    let path = url.path();
    if !path.starts_with('/') {
        return Err(invalid());
    }
    Ok(url.into())
}

/// Returns `true` when `raw_path` contains a dot segment (`.` or `..`, raw or `%2e`-encoded)
/// or a percent-encoded slash or backslash (`%2f` / `%5c`).
fn has_forbidden_raw_path_segment(raw_path: &str) -> bool {
    let lower = raw_path.to_ascii_lowercase();
    if lower.contains("%2f") || lower.contains("%5c") {
        return true;
    }
    lower.split('/').any(|seg| matches!(seg, "." | ".." | "%2e" | "%2e%2e" | ".%2e" | "%2e."))
}

/// Validates an RFC 7636 PKCE `S256` code challenge (43 base64url characters without padding).
///
/// # Errors
///
/// Returns [`ApiError`] with [`ErrorCode::Invalid`](crate::ErrorCode::Invalid) when `raw` is not
/// a valid 256-bit base64url digest.
pub fn validate_pkce_challenge(raw: &str) -> Result<(), ApiError> {
    let valid = raw.len() == PKCE_S256_CHALLENGE_LEN && raw.bytes().all(is_base64url_byte);
    if valid { Ok(()) } else { Err(ApiError::invalid("Provide a valid PKCE S256 code challenge.")) }
}

/// Validates an RFC 7636 PKCE `code_verifier` (43 to 128 unreserved URI characters).
///
/// # Errors
///
/// Returns [`ApiError`] with [`ErrorCode::Invalid`](crate::ErrorCode::Invalid) when `raw` is out
/// of length range or contains disallowed characters.
pub fn validate_pkce_verifier(raw: &str) -> Result<(), ApiError> {
    let valid = (MIN_PKCE_VERIFIER_LEN..=MAX_PKCE_VERIFIER_LEN).contains(&raw.len()) && raw.bytes().all(is_pkce_unreserved_byte);
    if valid { Ok(()) } else { Err(ApiError::invalid("Provide a valid PKCE code verifier.")) }
}

/// Returns `true` when `byte` is in the URL-safe base64 alphabet without padding (`A-Z`, `a-z`, `0-9`, `-`, `_`).
fn is_base64url_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'
}

/// Returns `true` when `byte` is an RFC 7636 Section 4.1 unreserved character (`ALPHA / DIGIT / "-" / "." / "_" / "~"`).
fn is_pkce_unreserved_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorCode;

    /// Confirms loopback redirect validation allows `127.0.0.1` and `[::1]` on ephemeral ports only.
    #[test]
    fn loopback_redirect_uri_is_strictly_validated() {
        assert_eq!(validate_loopback_redirect_uri("http://127.0.0.1:49152/callback").unwrap(), "http://127.0.0.1:49152/callback");
        assert_eq!(validate_loopback_redirect_uri("http://[::1]:54321/sso/done").unwrap(), "http://[::1]:54321/sso/done");

        for bad in [
            "",
            "https://127.0.0.1:49152/callback",
            "http://localhost:49152/callback",
            "http://127.0.0.2:49152/callback",
            "http://127.0.0.1/callback",
            "http://127.0.0.1:80/callback",
            "http://127.0.0.1:1023/callback",
            "http://127.0.0.1:49152/callback?foo=bar",
            "http://127.0.0.1:49152/callback#frag",
            "http://user@127.0.0.1:49152/callback",
            "http://127.0.0.1:49152/../escape",
            "http://127.0.0.1:49152/./callback",
            "http://127.0.0.1:49152/%2e%2e/escape",
            "http://127.0.0.1:49152/.%2E/escape",
            "http://127.0.0.1:49152/%2e./escape",
            "http://127.0.0.1:49152/%2e/callback",
            "http://127.0.0.1:49152/%2e%2e%2fescape",
            "http://127.0.0.1:49152/..\\escape",
            "rivet://callback",
            "javascript:alert(1)",
            "http://192.168.1.10:49152/callback",
        ] {
            assert_eq!(validate_loopback_redirect_uri(bad).unwrap_err().code, ErrorCode::Invalid, "{bad:?} must fail");
        }
    }

    /// Confirms PKCE challenge and verifier format rules and secret redaction in `Debug`.
    #[test]
    fn pkce_validators_and_secret_debug_work() {
        let good_challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert!(validate_pkce_challenge(good_challenge).is_ok());
        assert!(validate_pkce_challenge("too-short").is_err());
        assert!(validate_pkce_challenge(&format!("{good_challenge}=")).is_err());

        let good_verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert!(validate_pkce_verifier(good_verifier).is_ok());
        assert!(validate_pkce_verifier("short").is_err());
        assert!(validate_pkce_verifier(&"a".repeat(129)).is_err());
        assert!(validate_pkce_verifier(&format!("{good_verifier}!")).is_err());

        let finish = Finish { code: Secret::new("rvo_secret_code"), code_verifier: Secret::new(good_verifier) };
        let dbg = format!("{finish:?}");
        assert!(!dbg.contains("rvo_secret_code"));
        assert!(!dbg.contains(good_verifier));
    }
}
