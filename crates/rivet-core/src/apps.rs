//! Workspace apps, their bot users, scoped bot tokens, incoming webhooks, and outgoing event
//! subscriptions.

use std::fmt;
use std::str::FromStr;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::account::Secret;
use crate::blocks::Block;
use crate::channel::ChannelKind;
use crate::workspace::Role;
use crate::{ApiError, AppEventId, BotAppId, BotTokenId, ChannelId, Empty, MemberId, MessageId, WebhookId, WorkspaceId, method};

/// The longest app name, in characters.
pub const MAX_NAME: usize = 80;

/// The longest app description, in characters.
pub const MAX_DESCRIPTION: usize = 500;

/// The longest token or webhook label, in characters.
pub const MAX_LABEL: usize = 80;

/// Current schema version stamped on every outgoing app event request body.
pub const APP_EVENT_SCHEMA_VERSION: u32 = 1;

/// HTTP header carrying the Unix timestamp (in whole seconds) signed with each outgoing request.
pub const APP_EVENT_TIMESTAMP_HEADER: &str = "x-rivet-timestamp";

/// HTTP header carrying one or more comma-separated `v1=<hex>` HMAC-SHA256 signatures.
pub const APP_EVENT_SIGNATURE_HEADER: &str = "x-rivet-signature";

/// HTTP header carrying the stable [`AppEventId`] of an outgoing event or test delivery.
pub const APP_EVENT_ID_HEADER: &str = "x-rivet-event-id";

/// Default number of recent delivery history entries returned by [`GetEvents`].
pub const DEFAULT_DELIVERY_HISTORY_LIMIT: u16 = 25;

/// Maximum number of recent delivery history entries returned by [`GetEvents`].
pub const MAX_DELIVERY_HISTORY_LIMIT: u16 = 100;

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
    /// Register and receive workspace slash commands.
    #[serde(rename = "commands")]
    Commands,
    /// Receive interactive block actions and modal callbacks, and open or update modals.
    #[serde(rename = "interactions")]
    Interactions,
}

impl BotScope {
    /// Every defined bot scope, in canonical order.
    pub const ALL: [Self; 9] = [
        Self::ChannelsRead,
        Self::MessagesRead,
        Self::MessagesWrite,
        Self::ReactionsWrite,
        Self::PeopleRead,
        Self::FilesRead,
        Self::FilesWrite,
        Self::Commands,
        Self::Interactions,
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
            Self::Commands => "commands",
            Self::Interactions => "interactions",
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
            Self::Commands => 1 << 7,
            Self::Interactions => 1 << 8,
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
            "commands" => Ok(Self::Commands),
            "interactions" => Ok(Self::Interactions),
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

/// One outgoing event type that a workspace app can subscribe to over HTTPS.
///
/// Each event type requires a matching [`BotScope`] on the owning app, checked both when configuring
/// the subscription and again before every delivery attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AppEventType {
    /// A text message posted in a public or private channel where the app's bot is a member.
    #[serde(rename = "message.posted")]
    MessagePosted,
    /// A message edited in a channel where the app's bot is a member.
    #[serde(rename = "message.edited")]
    MessageEdited,
    /// A message deleted in a channel where the app's bot is a member.
    #[serde(rename = "message.deleted")]
    MessageDeleted,
    /// A text message mentioning the app's bot in a channel where the bot is a member.
    #[serde(rename = "app.mention")]
    AppMention,
    /// A text message posted in a direct or group message where the app's bot is a member.
    #[serde(rename = "message.dm")]
    DirectMessage,
    /// An emoji reaction added to a message in a channel where the app's bot is a member.
    #[serde(rename = "reaction.added")]
    ReactionAdded,
    /// An emoji reaction removed from a message in a channel where the app's bot is a member.
    #[serde(rename = "reaction.removed")]
    ReactionRemoved,
    /// A member joined or was added to a channel where the app's bot is a member.
    #[serde(rename = "member.joined_channel")]
    MemberJoinedChannel,
    /// A member left or was removed from a channel where the app's bot is a member.
    #[serde(rename = "member.left_channel")]
    MemberLeftChannel,
    /// A public channel was created, or a private channel the bot is in was created.
    #[serde(rename = "channel.created")]
    ChannelCreated,
    /// A public channel or a joined private channel was renamed.
    #[serde(rename = "channel.renamed")]
    ChannelRenamed,
    /// A public channel or a joined private channel was archived.
    #[serde(rename = "channel.archived")]
    ChannelArchived,
    /// A person joined the workspace.
    #[serde(rename = "member.joined_workspace")]
    MemberJoinedWorkspace,
}

impl AppEventType {
    /// Every defined outgoing app event type, in canonical order.
    pub const ALL: [Self; 13] = [
        Self::MessagePosted,
        Self::MessageEdited,
        Self::MessageDeleted,
        Self::AppMention,
        Self::DirectMessage,
        Self::ReactionAdded,
        Self::ReactionRemoved,
        Self::MemberJoinedChannel,
        Self::MemberLeftChannel,
        Self::ChannelCreated,
        Self::ChannelRenamed,
        Self::ChannelArchived,
        Self::MemberJoinedWorkspace,
    ];

    /// The wire and database name of this event type, such as `"message.posted"`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MessagePosted => "message.posted",
            Self::MessageEdited => "message.edited",
            Self::MessageDeleted => "message.deleted",
            Self::AppMention => "app.mention",
            Self::DirectMessage => "message.dm",
            Self::ReactionAdded => "reaction.added",
            Self::ReactionRemoved => "reaction.removed",
            Self::MemberJoinedChannel => "member.joined_channel",
            Self::MemberLeftChannel => "member.left_channel",
            Self::ChannelCreated => "channel.created",
            Self::ChannelRenamed => "channel.renamed",
            Self::ChannelArchived => "channel.archived",
            Self::MemberJoinedWorkspace => "member.joined_workspace",
        }
    }

    /// The [`BotScope`] the app must hold to subscribe to and receive this event type.
    #[must_use]
    pub const fn required_scope(self) -> BotScope {
        match self {
            Self::MessagePosted
            | Self::MessageEdited
            | Self::MessageDeleted
            | Self::AppMention
            | Self::DirectMessage
            | Self::ReactionAdded
            | Self::ReactionRemoved => BotScope::MessagesRead,
            Self::MemberJoinedChannel | Self::MemberLeftChannel | Self::ChannelCreated | Self::ChannelRenamed | Self::ChannelArchived => {
                BotScope::ChannelsRead
            }
            Self::MemberJoinedWorkspace => BotScope::PeopleRead,
        }
    }
}

impl fmt::Display for AppEventType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AppEventType {
    type Err = ApiError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "message.posted" => Ok(Self::MessagePosted),
            "message.edited" => Ok(Self::MessageEdited),
            "message.deleted" => Ok(Self::MessageDeleted),
            "app.mention" => Ok(Self::AppMention),
            "message.dm" => Ok(Self::DirectMessage),
            "reaction.added" => Ok(Self::ReactionAdded),
            "reaction.removed" => Ok(Self::ReactionRemoved),
            "member.joined_channel" => Ok(Self::MemberJoinedChannel),
            "member.left_channel" => Ok(Self::MemberLeftChannel),
            "channel.created" => Ok(Self::ChannelCreated),
            "channel.renamed" => Ok(Self::ChannelRenamed),
            "channel.archived" => Ok(Self::ChannelArchived),
            "member.joined_workspace" => Ok(Self::MemberJoinedWorkspace),
            _ => Err(ApiError::invalid("That isn't a recognised app event type.")),
        }
    }
}

/// Normalises an event-type list into canonical [`AppEventType`] order without duplicates.
#[must_use]
pub fn normalize_event_types(events: &[AppEventType]) -> Vec<AppEventType> {
    let mut normalized = events.to_vec();
    normalized.sort_unstable();
    normalized.dedup();
    normalized
}

/// Public message fields carried inside outgoing app event payloads.
///
/// Decoupled from the internal gateway [`Message`](crate::message::Message) type so internal UI
/// fields can evolve without breaking external webhook receivers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppEventMessage {
    /// Its ID.
    pub id: MessageId,
    /// The channel holding this message.
    pub channel_id: ChannelId,
    /// The member who posted this message.
    pub author_id: MemberId,
    /// Message text in Rivet mrkdwn.
    pub text: String,
    /// Interactive blocks attached to this message, if any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<Block>,
    /// Root message ID when this message is a thread reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<MessageId>,
    /// Whether a thread reply was also posted into the main channel timeline.
    #[serde(default)]
    pub broadcast: bool,
    /// When the message was posted.
    pub created_at: Timestamp,
    /// When the message was last edited, if ever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_at: Option<Timestamp>,
}

/// Public channel fields carried inside outgoing channel lifecycle event payloads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppEventChannel {
    /// Its ID.
    pub id: ChannelId,
    /// Lowercase channel name without `#`.
    pub name: String,
    /// Public or private channel kind.
    pub kind: ChannelKind,
    /// Current channel topic, empty when unset.
    #[serde(default)]
    pub topic: String,
    /// Current channel purpose, empty when unset.
    #[serde(default)]
    pub purpose: String,
    /// Whether the channel is archived.
    #[serde(default)]
    pub archived: bool,
    /// The member who created the channel, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<MemberId>,
    /// When the channel was created.
    pub created_at: Timestamp,
}

/// Public member fields carried inside outgoing workspace-join event payloads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppEventMember {
    /// Its ID.
    pub id: MemberId,
    /// Display name shown in mentions and headers.
    pub display_name: String,
    /// Full name.
    pub full_name: String,
    /// Workspace role granted when joining.
    pub role: Role,
    /// Whether this member is a bot.
    #[serde(default)]
    pub bot: bool,
    /// When the member joined the workspace.
    pub joined_at: Timestamp,
}

/// Version-1 public event body nested inside [`AppEventRequest::Event`].
///
/// Separate from the internal [`Event`](crate::Event) enum so internal log shapes can change
/// independently of external receivers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum AppEventPayload {
    /// A text message was posted in a channel where the app's bot is a member.
    #[serde(rename = "message.posted")]
    MessagePosted {
        /// The posted message as it stands at delivery time.
        message: AppEventMessage,
        /// Members explicitly mentioned by the message.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mentions: Vec<MemberId>,
        /// Whether the message used `@channel`, `@here`, or `@everyone`.
        #[serde(default)]
        mentions_everyone: bool,
    },
    /// A message was edited in a channel where the app's bot is a member.
    #[serde(rename = "message.edited")]
    MessageEdited {
        /// The updated message as it stands at delivery time.
        message: AppEventMessage,
    },
    /// A message was deleted in a channel where the app's bot is a member. Never carries message text.
    #[serde(rename = "message.deleted")]
    MessageDeleted {
        /// The channel that held the message.
        channel_id: ChannelId,
        /// The deleted message's ID.
        message_id: MessageId,
        /// Root message ID when the deleted message was a thread reply.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<MessageId>,
        /// When the message was deleted.
        deleted_at: Timestamp,
    },
    /// A text message mentioned the app's bot in a channel where the bot is a member.
    #[serde(rename = "app.mention")]
    AppMention {
        /// The message mentioning the bot.
        message: AppEventMessage,
    },
    /// A text message was posted in a direct or group message where the app's bot is a member.
    #[serde(rename = "message.dm")]
    DirectMessage {
        /// The direct message.
        message: AppEventMessage,
    },
    /// Someone added an emoji reaction to a message in a channel where the bot is a member.
    #[serde(rename = "reaction.added")]
    ReactionAdded {
        /// The channel holding the message.
        channel_id: ChannelId,
        /// The message reacted to.
        message_id: MessageId,
        /// The member who added the reaction.
        member_id: MemberId,
        /// The emoji short name without colons.
        emoji: String,
    },
    /// Someone removed an emoji reaction from a message in a channel where the bot is a member.
    #[serde(rename = "reaction.removed")]
    ReactionRemoved {
        /// The channel holding the message.
        channel_id: ChannelId,
        /// The message whose reaction was removed.
        message_id: MessageId,
        /// The member who removed the reaction.
        member_id: MemberId,
        /// The emoji short name without colons.
        emoji: String,
    },
    /// A member joined or was added to a channel where the app's bot is a member.
    #[serde(rename = "member.joined_channel")]
    MemberJoinedChannel {
        /// The channel joined.
        channel_id: ChannelId,
        /// The member who joined.
        member_id: MemberId,
    },
    /// A member left or was removed from a channel where the app's bot is a member.
    #[serde(rename = "member.left_channel")]
    MemberLeftChannel {
        /// The channel left.
        channel_id: ChannelId,
        /// The member who left.
        member_id: MemberId,
    },
    /// A channel visible to the bot was created.
    #[serde(rename = "channel.created")]
    ChannelCreated {
        /// The new channel.
        channel: AppEventChannel,
    },
    /// A channel visible to the bot was renamed.
    #[serde(rename = "channel.renamed")]
    ChannelRenamed {
        /// The channel with its updated name.
        channel: AppEventChannel,
    },
    /// A channel visible to the bot was archived.
    #[serde(rename = "channel.archived")]
    ChannelArchived {
        /// The archived channel.
        channel: AppEventChannel,
    },
    /// A member joined the workspace.
    #[serde(rename = "member.joined_workspace")]
    MemberJoinedWorkspace {
        /// The new workspace member.
        member: AppEventMember,
    },
}

impl AppEventPayload {
    /// Returns the matching [`AppEventType`] for this payload variant.
    #[must_use]
    pub const fn event_type(&self) -> AppEventType {
        match self {
            Self::MessagePosted { .. } => AppEventType::MessagePosted,
            Self::MessageEdited { .. } => AppEventType::MessageEdited,
            Self::MessageDeleted { .. } => AppEventType::MessageDeleted,
            Self::AppMention { .. } => AppEventType::AppMention,
            Self::DirectMessage { .. } => AppEventType::DirectMessage,
            Self::ReactionAdded { .. } => AppEventType::ReactionAdded,
            Self::ReactionRemoved { .. } => AppEventType::ReactionRemoved,
            Self::MemberJoinedChannel { .. } => AppEventType::MemberJoinedChannel,
            Self::MemberLeftChannel { .. } => AppEventType::MemberLeftChannel,
            Self::ChannelCreated { .. } => AppEventType::ChannelCreated,
            Self::ChannelRenamed { .. } => AppEventType::ChannelRenamed,
            Self::ChannelArchived { .. } => AppEventType::ChannelArchived,
            Self::MemberJoinedWorkspace { .. } => AppEventType::MemberJoinedWorkspace,
        }
    }
}

/// Top-level JSON body sent by Rivet to an app's event subscription URL.
///
/// Every request is signed with `X-Rivet-Timestamp` and `X-Rivet-Signature` over
/// `v1:{timestamp}:{body}` and carries [`APP_EVENT_SCHEMA_VERSION`] in `schema_version`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppEventRequest {
    /// Signed ownership challenge sent before saving a new or changed subscription URL.
    ///
    /// The receiver must answer HTTP 2xx with JSON `{"challenge": "<challenge>"}`.
    UrlVerification {
        /// Public payload schema version (`1`).
        schema_version: u32,
        /// Workspace owning the app.
        workspace_id: WorkspaceId,
        /// App being configured.
        app_id: BotAppId,
        /// Random single-use token to echo back in [`ChallengeResponse`].
        challenge: String,
    },
    /// Signed synthetic test delivery triggered by [`TestEvents`].
    Test {
        /// Public payload schema version (`1`).
        schema_version: u32,
        /// Unique ID of this test delivery.
        event_id: AppEventId,
        /// Workspace owning the app.
        workspace_id: WorkspaceId,
        /// App being tested.
        app_id: BotAppId,
        /// When the test delivery was generated.
        occurred_at: Timestamp,
    },
    /// Signed workspace event callback delivered at least once.
    Event {
        /// Public payload schema version (`1`).
        schema_version: u32,
        /// Stable delivery ID across retries so receivers can deduplicate repeats.
        event_id: AppEventId,
        /// Workspace where the event occurred.
        workspace_id: WorkspaceId,
        /// Subscribed app receiving the event.
        app_id: BotAppId,
        /// When the underlying workspace event occurred.
        occurred_at: Timestamp,
        /// The public event details.
        event: AppEventPayload,
    },
}

/// JSON response expected from a receiver answering [`AppEventRequest::UrlVerification`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChallengeResponse {
    /// Exact challenge token sent in the verification request.
    pub challenge: String,
}

/// Configured outgoing event subscription for a workspace app. Never includes signing secrets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventSubscription {
    /// The app owning this subscription.
    pub app: BotAppId,
    /// Verified destination URL receiving signed HTTPS event callbacks.
    pub url: String,
    /// Subscribed event types in canonical order.
    pub events: Vec<AppEventType>,
    /// Whether delivery is currently paused (manually or after repeated failures).
    pub paused: bool,
    /// When delivery was paused, if paused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_at: Option<Timestamp>,
    /// Short explanation of why delivery was paused, if paused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<String>,
    /// Number of consecutive failed delivery attempts since the last success.
    pub consecutive_failures: u32,
    /// When `url` last passed the signed ownership challenge.
    pub verified_at: Timestamp,
    /// When the subscription was first created.
    pub created_at: Timestamp,
    /// When the subscription was last updated.
    pub updated_at: Timestamp,
}

/// One entry in an app's short delivery history. Never stores request or response bodies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventDeliveryRecord {
    /// Stable ID of the event or test delivery that was attempted.
    pub event_id: AppEventId,
    /// Event type string such as `"message.posted"` or `"test"`.
    pub event_type: String,
    /// One-based attempt number for this event.
    pub attempt: u32,
    /// Whether the receiver accepted this attempt with an HTTP 2xx status.
    pub succeeded: bool,
    /// HTTP response status code returned by the receiver, if any response arrived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    /// Static failure reason such as `"timed_out"` or `"http_status"` when `succeeded` is `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Round-trip duration of this attempt, in milliseconds.
    pub duration_ms: u32,
    /// When this delivery attempt finished.
    pub attempted_at: Timestamp,
}

/// Configures or updates an app's outgoing event subscription.
///
/// Whenever `url` is new or changed, the server sends a signed [`AppEventRequest::UrlVerification`]
/// challenge and saves the subscription only after the receiver echoes the exact challenge.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetEvents {
    /// The app to configure.
    pub app: BotAppId,
    /// Destination HTTPS URL that receives signed event callbacks.
    pub url: String,
    /// Non-empty list of event types to subscribe to; the app must hold each event's required scope.
    pub events: Vec<AppEventType>,
}
method!(SetEvents, "apps.setEvents" => SetEventsOutput);

/// Result of [`SetEvents`]. [`signing_secret`](Self::signing_secret) is shown once only when this
/// call generated the app's initial signing secret.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetEventsOutput {
    /// The saved event subscription.
    pub subscription: EventSubscription,
    /// Initial `rves_...` HMAC signing secret, returned once if none existed before this call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_secret: Option<Secret>,
}

/// Reads an app's event subscription, secret metadata, and recent delivery history.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GetEvents {
    /// The app to inspect.
    pub app: BotAppId,
    /// Maximum delivery history entries to return (default 25, max 100).
    #[serde(default)]
    pub delivery_limit: Option<u16>,
}
method!(GetEvents, "apps.getEvents" => GetEventsOutput);

/// Result of [`GetEvents`]. Never returns signing secrets or payload bodies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetEventsOutput {
    /// Active or paused subscription, or `None` when no subscription is configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription: Option<EventSubscription>,
    /// Whether the app currently has a provisioned signing secret.
    pub has_signing_secret: bool,
    /// When the signing secret was last created or rotated, if provisioned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_rotated_at: Option<Timestamp>,
    /// When the previous signing secret stops co-signing during a rotation window, if active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_secret_expires_at: Option<Timestamp>,
    /// Recent delivery attempts, newest first.
    pub deliveries: Vec<EventDeliveryRecord>,
}

/// Provisions or rotates an app's outgoing event signing secret.
///
/// Can be called before [`SetEvents`] so the receiver can verify the initial URL challenge, or
/// after [`SetEvents`] to rotate secrets without downtime while both old and new secrets sign
/// outgoing requests during the grace period.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RotateEventsSecret {
    /// The app whose signing secret to create or rotate.
    pub app: BotAppId,
}
method!(RotateEventsSecret, "apps.rotateEventsSecret" => RotatedEventsSecret);

/// Newly generated signing secret returned once by [`RotateEventsSecret`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RotatedEventsSecret {
    /// The new `rves_...` signing secret. Keep it secret; it cannot be read back later.
    pub secret: Secret,
    /// When this rotation took effect.
    pub rotated_at: Timestamp,
    /// When the previous signing secret stops co-signing requests, or `None` on initial creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_expires_at: Option<Timestamp>,
}

/// Sends one signed synthetic [`AppEventRequest::Test`] delivery to the app's configured URL and
/// records the result in its delivery history.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TestEvents {
    /// The app whose event URL to test.
    pub app: BotAppId,
}
method!(TestEvents, "apps.testEvents" => TestEventsOutput);

/// Outcome of one synthetic test delivery from [`TestEvents`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestEventsOutput {
    /// The [`AppEventId`] sent in the test request.
    pub event_id: AppEventId,
    /// Whether the receiver answered HTTP 2xx.
    pub ok: bool,
    /// HTTP status code returned by the receiver, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    /// Round-trip duration in milliseconds.
    pub duration_ms: u32,
    /// Static error label when `ok` is `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Pauses or resumes outgoing event delivery for an app.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetEventsPaused {
    /// The app whose event subscription to pause or resume.
    pub app: BotAppId,
    /// `true` to pause delivery, `false` to resume it.
    pub paused: bool,
}
method!(SetEventsPaused, "apps.setEventsPaused" => EventSubscription);

/// Permanently removes an app's outgoing event subscription, pending deliveries, and signing secret.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoveEvents {
    /// The app whose event subscription to remove.
    pub app: BotAppId,
}
method!(RemoveEvents, "apps.removeEvents" => Empty);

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

    /// Confirms every `AppEventType` round-trips through JSON, strings, canonical sorting, and scope mapping.
    #[test]
    fn app_event_types_round_trip_and_map_scopes() {
        for event_type in AppEventType::ALL {
            let json = serde_json::to_string(&event_type).unwrap();
            assert_eq!(json, format!("\"{}\"", event_type.as_str()));
            assert_eq!(serde_json::from_str::<AppEventType>(&json).unwrap(), event_type);
            assert_eq!(event_type.as_str().parse::<AppEventType>().unwrap(), event_type);
        }
        assert!("unknown.event".parse::<AppEventType>().is_err());
        assert_eq!(AppEventType::MessagePosted.required_scope(), BotScope::MessagesRead);
        assert_eq!(AppEventType::ChannelCreated.required_scope(), BotScope::ChannelsRead);
        assert_eq!(AppEventType::MemberJoinedWorkspace.required_scope(), BotScope::PeopleRead);

        let messy = [AppEventType::MemberJoinedWorkspace, AppEventType::MessagePosted, AppEventType::MessagePosted];
        assert_eq!(normalize_event_types(&messy), vec![AppEventType::MessagePosted, AppEventType::MemberJoinedWorkspace]);
    }

    /// Confirms versioned outgoing event requests and payloads serialize with the expected public JSON shape.
    #[test]
    fn outgoing_event_envelopes_round_trip() {
        let now = Timestamp::from_second(1_766_185_472).unwrap();
        let workspace_id = WorkspaceId::new();
        let app_id = BotAppId::new();
        let event_id = AppEventId::new();
        let msg = AppEventMessage {
            id: MessageId::new(),
            channel_id: ChannelId::new(),
            author_id: MemberId::new(),
            text: "Deploy v2".into(),
            blocks: Vec::new(),
            thread_id: None,
            broadcast: false,
            created_at: now,
            edited_at: None,
        };
        let envelope = AppEventRequest::Event {
            schema_version: APP_EVENT_SCHEMA_VERSION,
            event_id,
            workspace_id,
            app_id,
            occurred_at: now,
            event: AppEventPayload::MessagePosted { message: msg, mentions: vec![], mentions_everyone: false },
        };
        let json = serde_json::to_string(&envelope).unwrap();
        assert!(json.contains(r#""schema_version":1"#));
        assert!(json.contains(r#""type":"event""#));
        assert!(json.contains(r#""type":"message.posted""#));
        assert_eq!(serde_json::from_str::<AppEventRequest>(&json).unwrap(), envelope);

        let challenge =
            AppEventRequest::UrlVerification { schema_version: APP_EVENT_SCHEMA_VERSION, workspace_id, app_id, challenge: "abc123".into() };
        let challenge_json = serde_json::to_string(&challenge).unwrap();
        assert_eq!(serde_json::from_str::<AppEventRequest>(&challenge_json).unwrap(), challenge);
    }
}
