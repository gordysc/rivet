//! IDs that can't be mixed up, and the position of an event in a workspace's log.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Makes a type for each ID named, with its doc comment: `ids! { /// A channel. ChannelId }`.
///
/// Each one wraps a [`Uuid`], so it costs nothing, and the compiler refuses a channel's ID where a
/// member's is wanted.
macro_rules! ids {
    ($($(#[$doc:meta])* $name:ident),* $(,)?) => {$(
        $(#[$doc])*
        #[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        #[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(transparent))]
        pub struct $name(pub Uuid);

        impl $name {
            /// A new ID. They sort by when they were made, which keeps database indexes compact.
            #[must_use]
            #[expect(clippy::new_without_default, reason = "a default ID would be random, which surprises")]
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }

        impl FromStr for $name {
            type Err = uuid::Error;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                s.parse().map(Self)
            }
        }
    )*};
}

ids! {
    /// One person's login. It can belong to many workspaces.
    AccountId,
    /// One signed-in device for an account.
    SessionId,
    /// A company, which owns workspaces.
    OrgId,
    /// A place people work together.
    WorkspaceId,
    /// An account inside one workspace: what messages, mentions and channels refer to.
    MemberId,
    /// A channel or a direct message.
    ChannelId,
    /// A message, or a reply in a thread.
    MessageId,
    /// A link pinned to the top of a channel.
    BookmarkId,
    /// A custom sidebar section that belongs to one member.
    SectionId,
    /// A link that lets people join a workspace.
    InviteId,
    /// An uploaded file.
    FileId,
    /// A stored image copy fetched for a link preview.
    PreviewImageId,
    /// A custom emoji or alias in a workspace.
    EmojiId,
    /// One entry in a workspace's administrative audit log.
    AuditLogId,
    /// A mentionable group of members in a workspace, such as `@design`.
    GroupId,
    /// A personal reminder for one member.
    ReminderId,
    /// A message scheduled to be posted later.
    ScheduledMessageId,
    /// An app installed in a workspace, owning one bot member, tokens, and webhooks.
    BotAppId,
    /// One scoped bearer token issued for an app's bot.
    BotTokenId,
    /// One incoming webhook that posts into a fixed channel as an app's bot.
    WebhookId,
    /// One outgoing app event delivery, stable across retries so receivers can drop repeats.
    AppEventId,
    /// One slash command registered by a workspace app.
    AppCommandId,
    /// One short-lived response URL token issued for a slash command or interaction.
    AppResponseTokenId,
    /// One safely fetched external image stored for an app message or modal block.
    AppBlockImageId,
    /// One interactive modal view opened by an app for a single member.
    ModalId,
    /// One ephemeral message delivered only to a single member.
    EphemeralMessageId,
    /// A member status scheduled to start later.
    ScheduledStatusId,
    /// An organisation's OpenID Connect identity provider.
    SsoProviderId,
    /// A collaborative document belonging to a channel or standing alone.
    CanvasId,
    /// A block inside a canvas, stable across edits and moves.
    CanvasBlockId,
    /// A saved historical snapshot of a canvas.
    CanvasVersionId,
    /// A comment or reply attached to a block in a canvas.
    CanvasCommentId,
    /// A work-tracking list in a workspace or channel.
    ListId,
    /// One typed column in a work-tracking list.
    FieldId,
    /// One selectable choice on a choice field in a work-tracking list.
    OptionId,
    /// A saved table or board view on a work-tracking list.
    ListViewId,
    /// One row or subitem in a work-tracking list.
    ListItemId,
    /// One comment on an item in a work-tracking list.
    ListCommentId,
    /// A legal hold preserving content for a member or channel.
    LegalHoldId,
    /// One preserved message snapshot held under a legal hold.
    PreservedMessageId,
    /// One preserved file record held under a legal hold.
    PreservedFileId,
    /// One bearer token issued for an organisation's SCIM 2.0 provisioning client.
    ScimTokenId,
    /// A workspace data export job.
    ExportId,
    /// A workspace Slack import job.
    ImportId,
}

/// A position in a workspace's event log.
///
/// Every durable event takes the next number in its workspace, with no gaps and in the order the
/// changes were committed. Messages keep the number of the event that posted them, so it also
/// orders a channel's history and marks how far someone has read.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(transparent))]
pub struct EventSeq(pub i64);

impl EventSeq {
    /// Before every event.
    pub const ZERO: Self = Self(0);
}

impl fmt::Display for EventSeq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A position in one canvas's operation log.
///
/// Each collaborative edit batch applied to a canvas takes the next number in that canvas's log,
/// independent of the workspace's [`EventSeq`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(transparent))]
pub struct CanvasSeq(pub i64);

impl CanvasSeq {
    /// Before any edit operation on the canvas.
    pub const ZERO: Self = Self(0);
}

impl fmt::Display for CanvasSeq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
