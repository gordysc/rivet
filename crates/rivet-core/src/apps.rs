//! Workspace apps, their bot users, scoped bot tokens, and incoming webhooks.

use std::fmt;
use std::str::FromStr;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::account::Secret;
use crate::{ApiError, BotAppId, BotTokenId, ChannelId, Empty, MemberId, WebhookId, method};

/// The longest app name, in characters.
pub const MAX_NAME: usize = 80;

/// The longest app description, in characters.
pub const MAX_DESCRIPTION: usize = 500;

/// The longest token or webhook label, in characters.
pub const MAX_LABEL: usize = 80;

/// One permission granted to a workspace app's bot tokens.
///
/// Every API method is denied to bot tokens by default unless it declares the [`BotScope`] it
/// needs. Changing an app's scopes updates all of its tokens at once.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum BotScope {
    /// Read public channels, joined private channels, channel members, and channel bookmarks.
    #[serde(rename = "channels:read")]
    ChannelsRead,
    /// Read channel history, threads, pins, and message search in readable channels.
    #[serde(rename = "messages:read")]
    MessagesRead,
    /// Post messages and edit or delete the bot's own messages in joined channels.
    #[serde(rename = "messages:write")]
    MessagesWrite,
    /// Add and remove the bot's own emoji reactions in joined channels.
    #[serde(rename = "reactions:write")]
    ReactionsWrite,
    /// Read workspace member profiles and presence.
    #[serde(rename = "people:read")]
    PeopleRead,
    /// List, search, and download files in readable channels.
    #[serde(rename = "files:read")]
    FilesRead,
    /// Upload files and rename or delete the bot's own files.
    #[serde(rename = "files:write")]
    FilesWrite,
}

impl BotScope {
    /// Every defined bot scope, in canonical order.
    pub const ALL: [Self; 7] = [
        Self::ChannelsRead,
        Self::MessagesRead,
        Self::MessagesWrite,
        Self::ReactionsWrite,
        Self::PeopleRead,
        Self::FilesRead,
        Self::FilesWrite,
    ];

    /// The wire and database name of this scope, such as `"messages:write"`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChannelsRead => "channels:read",
            Self::MessagesRead => "messages:read",
            Self::MessagesWrite => "messages:write",
            Self::ReactionsWrite => "reactions:write",
            Self::PeopleRead => "people:read",
            Self::FilesRead => "files:read",
            Self::FilesWrite => "files:write",
        }
    }

    /// Single-bit flag for storing this scope inside [`BotScopes`].
    const fn bit(self) -> u32 {
        match self {
            Self::ChannelsRead => 1 << 0,
            Self::MessagesRead => 1 << 1,
            Self::MessagesWrite => 1 << 2,
            Self::ReactionsWrite => 1 << 3,
            Self::PeopleRead => 1 << 4,
            Self::FilesRead => 1 << 5,
            Self::FilesWrite => 1 << 6,
        }
    }
}

impl fmt::Display for BotScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for BotScope {
    type Err = ApiError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "channels:read" => Ok(Self::ChannelsRead),
            "messages:read" => Ok(Self::MessagesRead),
            "messages:write" => Ok(Self::MessagesWrite),
            "reactions:write" => Ok(Self::ReactionsWrite),
            "people:read" => Ok(Self::PeopleRead),
            "files:read" => Ok(Self::FilesRead),
            "files:write" => Ok(Self::FilesWrite),
            _ => Err(ApiError::invalid("That isn't a recognised app scope.")),
        }
    }
}

/// A compact, copyable set of [`BotScope`]s held by an authenticated bot token.
///
/// Storing scopes in a `u32` bitmask keeps `Actor` `Copy` and makes every permission check a
/// single bitwise test with no heap allocation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct BotScopes(u32);

impl BotScopes {
    /// An empty scope set allowing no bot API calls.
    pub const EMPTY: Self = Self(0);

    /// Builds a scope set from a slice of [`BotScope`]s.
    #[must_use]
    pub fn from_slice(scopes: &[BotScope]) -> Self {
        let mut bits = 0;
        for scope in scopes {
            bits |= scope.bit();
        }
        Self(bits)
    }

    /// Parses scope strings from database storage, ignoring unknown entries from newer versions.
    #[must_use]
    pub fn from_strings(scopes: &[String]) -> Self {
        let mut bits = 0;
        for raw in scopes {
            if let Ok(scope) = raw.parse::<BotScope>() {
                bits |= scope.bit();
            }
        }
        Self(bits)
    }

    /// Returns whether this set includes `scope`.
    #[must_use]
    pub const fn contains(self, scope: BotScope) -> bool {
        (self.0 & scope.bit()) != 0
    }

    /// Adds `scope` to this set.
    pub fn insert(&mut self, scope: BotScope) {
        self.0 |= scope.bit();
    }

    /// Returns whether no scopes are enabled.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Expands this set back into a canonically ordered `Vec<BotScope>`.
    #[must_use]
    pub fn to_vec(self) -> Vec<BotScope> {
        BotScope::ALL.into_iter().filter(|&scope| self.contains(scope)).collect()
    }
}

/// Validates and trims an app name.
///
/// # Errors
///
/// Returns [`ApiError`] when the name is empty, longer than [`MAX_NAME`] characters, or contains
/// control characters.
pub fn check_name(input: &str) -> Result<String, ApiError> {
    let name = input.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME {
        return Err(ApiError::invalid(format!("Give the app a name, in up to {MAX_NAME} characters.")));
    }
    if name.chars().any(char::is_control) {
        return Err(ApiError::invalid("App names must stay on one line."));
    }
    Ok(name.to_owned())
}

/// Validates and trims an app description.
///
/// # Errors
///
/// Returns [`ApiError`] when the description is longer than [`MAX_DESCRIPTION`] characters.
pub fn check_description(input: &str) -> Result<String, ApiError> {
    let description = input.trim();
    if description.chars().count() > MAX_DESCRIPTION {
        return Err(ApiError::invalid(format!("App descriptions can be up to {MAX_DESCRIPTION} characters.")));
    }
    Ok(description.to_owned())
}

/// Validates and trims a token or webhook name.
///
/// # Errors
///
/// Returns [`ApiError`] when the label is empty, longer than [`MAX_LABEL`] characters, or contains
/// control characters.
pub fn check_label(input: &str, kind: &str) -> Result<String, ApiError> {
    let name = input.trim();
    if name.is_empty() || name.chars().count() > MAX_LABEL {
        return Err(ApiError::invalid(format!("Give the {kind} a name, in up to {MAX_LABEL} characters.")));
    }
    if name.chars().any(char::is_control) {
        return Err(ApiError::invalid(format!("The {kind} name must stay on one line.")));
    }
    Ok(name.to_owned())
}

/// Normalises a scope list by sorting into canonical [`BotScope`] order and removing duplicates.
#[must_use]
pub fn normalize_scopes(scopes: &[BotScope]) -> Vec<BotScope> {
    BotScopes::from_slice(scopes).to_vec()
}

/// An app installed in a workspace, owning one bot member, its scoped tokens, and its webhooks.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotApp {
    /// Its ID.
    pub id: BotAppId,
    /// Display name, shared with the app's bot member.
    pub name: String,
    /// Short note saying what the app does.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// The workspace bot member that posts and reads for this app.
    pub bot_member: MemberId,
    /// The member who created the app.
    pub created_by: MemberId,
    /// Scopes granted to this app's bot tokens, in canonical order.
    pub scopes: Vec<BotScope>,
    /// Whether the app is currently active. Disabling deactivates the bot and refuses its tokens.
    pub enabled: bool,
    /// When the app was created.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// When the app was last changed.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub updated_at: Timestamp,
}

/// Metadata for one bot token. Never includes the token secret or its hash.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotTokenInfo {
    /// Its ID, for revoking it.
    pub id: BotTokenId,
    /// The app this token belongs to.
    pub app: BotAppId,
    /// Short label chosen when the token was created.
    pub name: String,
    /// The member who created the token.
    pub created_by: MemberId,
    /// When the token was created.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// Approximate time the token was last used, updated at most once every few minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub last_used_at: Option<Timestamp>,
    /// When the token was revoked, if it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub revoked_at: Option<Timestamp>,
}

/// A newly created bot token. [`token`](Self::token) is shown once and never stored in plain text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedBotToken {
    /// Stored metadata for the new token.
    pub info: BotTokenInfo,
    /// The `rvb_...` bearer token. Keep it secret; it cannot be read back later.
    pub token: Secret,
}

/// Metadata for one incoming webhook. Never includes the webhook secret or its hash.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookInfo {
    /// Its ID, used in `/hooks/{id}/{secret}` and for rotating or revoking it.
    pub id: WebhookId,
    /// The app whose bot posts messages for this webhook.
    pub app: BotAppId,
    /// The fixed channel this webhook posts into.
    pub channel: ChannelId,
    /// Short label chosen when the webhook was created.
    pub name: String,
    /// The member who created the webhook.
    pub created_by: MemberId,
    /// When the webhook was created.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// When the webhook's secret was last rotated, if ever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub rotated_at: Option<Timestamp>,
    /// Approximate time the webhook last accepted a post.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub last_used_at: Option<Timestamp>,
    /// When the webhook was revoked, if it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub revoked_at: Option<Timestamp>,
}

/// A newly created or rotated webhook. [`secret`](Self::secret) is shown once and never stored in
/// plain text. Post to `POST /hooks/{info.id}/{secret}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedWebhook {
    /// Stored metadata for the webhook.
    pub info: WebhookInfo,
    /// The `rvw_...` secret path segment. Keep it secret; it cannot be read back later.
    pub secret: Secret,
}

/// Creates a workspace app and its bot member.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Create {
    /// Display name for the app and its bot member, up to [`MAX_NAME`] characters.
    pub name: String,
    /// Optional description of what the app does, up to [`MAX_DESCRIPTION`] characters.
    #[serde(default)]
    pub description: String,
    /// Scopes granted to the app's bot tokens.
    #[serde(default)]
    pub scopes: Vec<BotScope>,
}
method!(Create, "apps.create" => BotApp);

/// Lists workspace apps, newest first.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct List {
    /// Include disabled apps when `true`.
    #[serde(default)]
    pub include_disabled: bool,
}
method!(List, "apps.list" => ListOutput);

/// Workspace apps returned by [`List`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListOutput {
    /// Matching apps, newest first.
    pub apps: Vec<BotApp>,
}

/// Updates an app's name, description, or scopes. Fields left as `None` stay unchanged.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Update {
    /// The app to update.
    pub app: BotAppId,
    /// New name for the app and its bot member.
    #[serde(default)]
    pub name: Option<String>,
    /// New description. An empty string clears it.
    #[serde(default)]
    pub description: Option<String>,
    /// Replaces the app's scopes when `Some`.
    #[serde(default)]
    pub scopes: Option<Vec<BotScope>>,
}
method!(Update, "apps.update" => BotApp);

/// Enables or disables an app.
///
/// Disabling deactivates the app's bot member, refuses its tokens and webhooks at once, and closes
/// every open gateway connection using them.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetEnabled {
    /// The app to enable or disable.
    pub app: BotAppId,
    /// `true` to enable the app, `false` to disable it.
    pub enabled: bool,
}
method!(SetEnabled, "apps.setEnabled" => BotApp);

/// Issues a new scoped `rvb_...` bot token for an app. Shown once.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateToken {
    /// The app that owns the new token.
    pub app: BotAppId,
    /// Short label describing where this token is used, up to [`MAX_LABEL`] characters.
    pub name: String,
}
method!(CreateToken, "apps.createToken" => CreatedBotToken);

/// Lists bot tokens issued for an app, newest first. Never returns token secrets.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ListTokens {
    /// The app whose tokens to list.
    pub app: BotAppId,
    /// Include revoked tokens when `true`.
    #[serde(default)]
    pub include_revoked: bool,
}
method!(ListTokens, "apps.listTokens" => TokenList);

/// Bot tokens returned by [`ListTokens`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenList {
    /// Tokens for the requested app, newest first.
    pub tokens: Vec<BotTokenInfo>,
}

/// Revokes a bot token immediately and closes any open gateway connections using it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RevokeToken {
    /// The token to revoke.
    pub token: BotTokenId,
}
method!(RevokeToken, "apps.revokeToken" => Empty);

/// Creates an incoming webhook that posts into `channel` as the app's bot.
///
/// If the app's bot is not yet in `channel`, creating the webhook adds the bot to `channel`
/// (requiring permission to add members to that channel).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateWebhook {
    /// The app that owns the webhook.
    pub app: BotAppId,
    /// The fixed public or private channel to post into.
    pub channel: ChannelId,
    /// Short label describing what posts through this webhook, up to [`MAX_LABEL`] characters.
    pub name: String,
}
method!(CreateWebhook, "apps.createWebhook" => CreatedWebhook);

/// Lists incoming webhooks for an app, newest first. Never returns webhook secrets.
///
/// Webhooks targeting private channels the caller cannot access are omitted.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ListWebhooks {
    /// The app whose webhooks to list.
    pub app: BotAppId,
    /// Include revoked webhooks when `true`.
    #[serde(default)]
    pub include_revoked: bool,
}
method!(ListWebhooks, "apps.listWebhooks" => WebhookList);

/// Incoming webhooks returned by [`ListWebhooks`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookList {
    /// Webhooks for the requested app, newest first.
    pub webhooks: Vec<WebhookInfo>,
}

/// Replaces a webhook's secret with a new one, immediately invalidating the previous secret.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RotateWebhook {
    /// The webhook whose secret to replace.
    pub webhook: WebhookId,
}
method!(RotateWebhook, "apps.rotateWebhook" => CreatedWebhook);

/// Revokes an incoming webhook so it can no longer post messages.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RevokeWebhook {
    /// The webhook to revoke.
    pub webhook: WebhookId,
}
method!(RevokeWebhook, "apps.revokeWebhook" => Empty);

#[cfg(test)]
mod tests {
    use super::*;

    /// Confirms every `BotScope` round-trips through JSON, strings, and `BotScopes` bitmasks.
    #[test]
    fn bot_scopes_round_trip_and_canonicalize() {
        for scope in BotScope::ALL {
            let json = serde_json::to_string(&scope).unwrap();
            assert_eq!(json, format!("\"{}\"", scope.as_str()));
            assert_eq!(serde_json::from_str::<BotScope>(&json).unwrap(), scope);
            assert_eq!(scope.as_str().parse::<BotScope>().unwrap(), scope);
        }
        assert!("unknown:scope".parse::<BotScope>().is_err());

        let reversed = [BotScope::FilesWrite, BotScope::ChannelsRead, BotScope::FilesWrite, BotScope::MessagesWrite];
        assert_eq!(normalize_scopes(&reversed), vec![BotScope::ChannelsRead, BotScope::MessagesWrite, BotScope::FilesWrite]);

        let parsed = BotScopes::from_strings(&["messages:read".into(), "future:scope".into(), "people:read".into()]);
        assert!(parsed.contains(BotScope::MessagesRead));
        assert!(parsed.contains(BotScope::PeopleRead));
        assert!(!parsed.contains(BotScope::MessagesWrite));
    }

    /// Confirms name, description, and label validation reject blank, overlong, and multiline inputs.
    #[test]
    fn validation_checks_lengths_and_newlines() {
        assert_eq!(check_name("  Deploy Bot  ").unwrap(), "Deploy Bot");
        assert!(check_name("   ").is_err());
        assert!(check_name("line1\nline2").is_err());
        assert!(check_name(&"a".repeat(MAX_NAME + 1)).is_err());

        assert_eq!(check_description("  Posts deploy alerts  ").unwrap(), "Posts deploy alerts");
        assert_eq!(check_description("   ").unwrap(), "");
        assert!(check_description(&"x".repeat(MAX_DESCRIPTION + 1)).is_err());

        assert_eq!(check_label("  CI runner  ", "token").unwrap(), "CI runner");
        assert!(check_label("", "token").is_err());
        assert!(check_label("a\nb", "webhook").is_err());
    }
}
