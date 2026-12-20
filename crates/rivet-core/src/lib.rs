//! What Rivet's server and client agree on. This crate does no IO.
//!
//! - Each feature has one module holding its types and its API [`Method`]s.
//! - [`event`] holds what the gateway pushes to clients.
//! - [`markup`] reads the text of a message.
//!
//! The server implements each method, the client calls it, and the demo fakes it, all from the one
//! definition here.

pub mod account;
pub mod activity;
pub mod admin;
pub mod apps;
pub mod blocks;
pub mod bookmarks;
pub mod canvas;
pub mod canvas_crdt;
pub mod channel;
pub mod commands;
pub mod compliance;
pub mod drafts;
pub mod emoji;
pub mod error;
pub mod event;
pub mod file;
pub mod group;
pub mod id;
pub mod imports;
pub mod links;
pub mod lists;
pub mod markup;
pub mod member;
pub mod message;
pub mod method;
pub mod notify;
pub mod pins;
pub mod presence;
pub mod reminders;
#[cfg(feature = "samples")]
pub mod samples;
pub mod saved;
pub mod scheduled;
pub mod scim;
pub mod search;
pub mod sections;
pub mod sso;
pub mod thread;
pub mod workspace;

pub use error::{ApiError, ErrorCode};
pub use event::Event;
pub use id::{
    AccountId, AppBlockImageId, AppCommandId, AppEventId, AppResponseTokenId, AuditLogId, BookmarkId, BotAppId, BotTokenId, CanvasBlockId,
    CanvasCommentId, CanvasId, CanvasSeq, CanvasVersionId, ChannelId, EmojiId, EphemeralMessageId, EventSeq, ExportId, FieldId, FileId,
    GroupId, ImportId, InviteId, LegalHoldId, ListCommentId, ListId, ListItemId, ListViewId, MemberId, MessageId, ModalId, OptionId, OrgId,
    PreservedFileId, PreservedMessageId, PreviewImageId, ReminderId, ScheduledMessageId, ScheduledStatusId, ScimTokenId, SectionId,
    SessionId, SsoProviderId, WebhookId, WorkspaceId,
};
pub use method::{Empty, Method};
