//! SCIM 2.0 provisioning: organisation bearer token management.
//!
//! Organisation admins create, list, and revoke long-lived bearer tokens for SCIM 2.0 identity
//! providers such as Okta and Microsoft Entra ID. Each token is shown once on creation and stored
//! only as its SHA-256 hash.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::account::Secret;
use crate::{AccountId, ApiError, Empty, OrgId, ScimTokenId, method};

/// Base path on the Rivet server for all SCIM 2.0 endpoints.
pub const SCIM_BASE_PATH: &str = "/scim/v2";

/// Longest label accepted for a SCIM provisioning token, in characters.
pub const MAX_TOKEN_NAME: usize = 80;

/// Metadata for one SCIM 2.0 bearer token. Never carries the token secret.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScimTokenInfo {
    /// Its ID.
    pub id: ScimTokenId,
    /// The organisation this token provisions.
    pub org_id: OrgId,
    /// Human-readable label chosen by the admin who created it.
    pub name: String,
    /// Account of the organisation admin who created this token.
    pub created_by: AccountId,
    /// When the token was created.
    pub created_at: Timestamp,
    /// Optional time when the token stops working automatically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    /// Approximate time the token was last accepted on `/scim/v2`, if ever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<Timestamp>,
    /// When the token was revoked, if it has been revoked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<Timestamp>,
}

/// Creates a SCIM 2.0 bearer token for an organisation.
///
/// Only admins and owners of `org_id` may call this method. The returned [`CreatedScimToken::token`]
/// is shown once and cannot be retrieved again.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateToken {
    /// The organisation to issue the token for.
    pub org_id: OrgId,
    /// Label describing which identity provider or integration uses this token.
    pub name: String,
    /// Optional future timestamp when the token expires automatically.
    #[serde(default)]
    pub expires_at: Option<Timestamp>,
}
method!(CreateToken, "scim.createToken", Account => CreatedScimToken);

/// Result of [`CreateToken`]: token metadata paired with the one-time bearer secret.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreatedScimToken {
    /// Stored metadata for the new token.
    pub info: ScimTokenInfo,
    /// Raw `rvsc_...` bearer token. Shown once and never stored by the server.
    pub token: Secret,
}

/// Lists SCIM 2.0 bearer tokens for an organisation without their secrets.
///
/// Only admins and owners of `org_id` may call this method.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ListTokens {
    /// The organisation whose tokens to list.
    pub org_id: OrgId,
    /// Include revoked tokens when `true`. Defaults to `false`.
    #[serde(default)]
    pub include_revoked: bool,
}
method!(ListTokens, "scim.listTokens", Account => ScimTokenList);

/// The SCIM 2.0 tokens returned by [`ListTokens`], newest first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScimTokenList {
    /// Token metadata entries without secrets.
    pub tokens: Vec<ScimTokenInfo>,
}

/// Permanently revokes a SCIM 2.0 bearer token.
///
/// Only admins and owners of `org_id` may call this method. Revoking an already-revoked token is a
/// no-op.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RevokeToken {
    /// The organisation that owns the token.
    pub org_id: OrgId,
    /// The token to revoke.
    pub token: ScimTokenId,
}
method!(RevokeToken, "scim.revokeToken", Account => Empty);

/// Trims and validates a SCIM token label against length and single-line rules.
///
/// # Errors
///
/// Returns [`ApiError`] with [`ErrorCode::Invalid`](crate::ErrorCode::Invalid) when the label is
/// empty, longer than [`MAX_TOKEN_NAME`] characters, or contains control characters.
pub fn check_token_name(input: &str) -> Result<String, ApiError> {
    let name = input.trim();
    if name.is_empty() || name.chars().count() > MAX_TOKEN_NAME {
        return Err(ApiError::invalid(format!("Give the SCIM token a name, in up to {MAX_TOKEN_NAME} characters.")));
    }
    if name.chars().any(char::is_control) {
        return Err(ApiError::invalid("SCIM token names must stay on one line."));
    }
    Ok(name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorCode;

    /// Confirms token name validation and ensures raw secrets never appear in `Debug` output.
    #[test]
    fn token_name_validation_and_secret_redaction_work() {
        assert_eq!(check_token_name("  Okta Production  ").unwrap(), "Okta Production");
        for bad in ["", "   ", "line1\nline2", &"a".repeat(MAX_TOKEN_NAME + 1)] {
            assert_eq!(check_token_name(bad).unwrap_err().code, ErrorCode::Invalid, "{bad:?} must fail");
        }
        let created = CreatedScimToken {
            info: ScimTokenInfo {
                id: ScimTokenId::new(),
                org_id: OrgId::new(),
                name: "Okta".into(),
                created_by: AccountId::new(),
                created_at: Timestamp::UNIX_EPOCH,
                expires_at: None,
                last_used_at: None,
                revoked_at: None,
            },
            token: Secret::new("rvsc_super_secret_token"),
        };
        let dbg = format!("{created:?}");
        assert!(!dbg.contains("rvsc_super_secret_token"));
    }
}
