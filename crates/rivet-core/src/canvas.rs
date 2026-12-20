//! Collaborative documents (canvases) belonging to a channel or standing alone.
//!
//! A channel can hold one main canvas (including direct messages and group messages) that follows
//! the channel's access rules. A standalone canvas is private to its owner until shared with
//! specific members or channels, each with [`ShareAccess::View`] or [`ShareAccess::Edit`].

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::bookmarks;
use crate::canvas_crdt::{CanvasLogEntry, CanvasOp, CanvasSnapshot, CharId};
use crate::channel::Channel;
use crate::file::File;
use crate::message::Message;
use crate::{
    ApiError, CanvasBlockId, CanvasCommentId, CanvasId, CanvasSeq, CanvasVersionId, ChannelId, Empty, FileId, MemberId, MessageId, method,
};

/// Longest canvas title, in characters. Matches bookmarks and fits single-line headers.
pub const MAX_TITLE: usize = 200;
/// Most live blocks allowed in one canvas, bounding layout work and snapshot payload size.
pub const MAX_BLOCKS: usize = 500;
/// Longest visible text inside one block, in characters, bounding per-block editing and parsing.
pub const MAX_BLOCK_TEXT: usize = 8_000;
/// Most visible characters across all live blocks in one canvas, keeping search and sync bounded.
pub const MAX_CANVAS_CHARS: usize = 200_000;
/// Longest code-block language tag, in characters.
pub const MAX_LANGUAGE: usize = 40;
/// Longest URL accepted in a link embed, in characters.
pub const MAX_URL: usize = bookmarks::MAX_URL;
/// Longest link-embed title, in characters.
pub const MAX_EMBED_TITLE: usize = 200;
/// Longest fractional [`PositionKey`](crate::canvas_crdt::PositionKey), in bytes, preventing pathological growth.
pub const MAX_POSITION_KEY: usize = 256;
/// Most CRDT operations in one client edit batch, bounding per-request lock time and frame size.
pub const MAX_OPS_PER_BATCH: usize = 64;
/// Most characters inserted by one [`CanvasOp::InsertText`] operation.
pub const MAX_INSERT_CHARS: usize = 8_000;
/// Most character ranges deleted by one [`CanvasOp::DeleteText`] operation.
pub const MAX_DELETE_RANGES: usize = 256;
/// Longest comment or reply body, in characters.
pub const MAX_COMMENT_TEXT: usize = 4_000;
/// Most active comments (including replies) on one canvas, bounding list queries and memory.
pub const MAX_COMMENTS_PER_CANVAS: usize = 500;
/// Most direct member and channel shares combined on one standalone canvas.
pub const MAX_SHARES: usize = 100;
/// Longest manual version label, in characters.
pub const MAX_VERSION_LABEL: usize = 120;
/// Most saved history versions retained per canvas before oldest snapshots are pruned.
pub const MAX_VERSIONS_PER_CANVAS: usize = 200;
/// Default page size for [`List`].
pub const DEFAULT_LIST_PAGE: u16 = 50;
/// Maximum page size for [`List`].
pub const MAX_LIST_PAGE: u16 = 100;
/// Default page size for [`Versions`].
pub const DEFAULT_VERSIONS_PAGE: u16 = 25;
/// Maximum page size for [`Versions`].
pub const MAX_VERSIONS_PAGE: u16 = 100;
/// Largest WebSocket frame accepted on `/canvases/{id}/live`, in bytes (64 KiB).
pub const MAX_LIVE_FRAME: usize = 64 * 1024;

/// Access level granted when sharing a standalone canvas.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum ShareAccess {
    /// May read the canvas, history, and comments.
    View,
    /// May also edit content, rename, restore versions, and comment.
    Edit,
}

/// Effective access level the calling member currently holds on a canvas.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CanvasAccess {
    /// Read-only access.
    View,
    /// Read and edit access (content, title, versions, comments).
    Edit,
    /// Full management access (share standalone canvases and delete).
    Manage,
}

impl CanvasAccess {
    /// Whether this access level permits editing content, renaming, restoring, and commenting.
    #[must_use]
    pub const fn can_edit(self) -> bool {
        matches!(self, Self::Edit | Self::Manage)
    }

    /// Whether this access level permits managing shares and deleting the canvas.
    #[must_use]
    pub const fn can_manage(self) -> bool {
        matches!(self, Self::Manage)
    }
}

/// Structural kind of one block inside a canvas.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    /// Ordinary mrkdwn paragraph.
    #[default]
    Paragraph,
    /// Level-1 heading.
    Heading1,
    /// Level-2 heading.
    Heading2,
    /// Level-3 heading.
    Heading3,
    /// Unordered bullet list item.
    Bullet,
    /// Ordered numbered list item.
    Number,
    /// Interactive checklist item whose completion lives in `checked`.
    Checklist,
    /// Quoted text block.
    Quote,
    /// Monospaced code block with an optional `language` tag.
    Code,
    /// Horizontal divider line with no text.
    Divider,
    /// Embedded file, message, channel, or external web link.
    Embed,
}

/// Target stored inside an [`BlockKind::Embed`] block in the CRDT document.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EmbedTarget {
    /// An uploaded file in this workspace.
    File {
        /// File identifier.
        file: FileId,
    },
    /// A message posted in this workspace.
    Message {
        /// Message identifier.
        message: MessageId,
    },
    /// A channel in this workspace.
    Channel {
        /// Channel identifier.
        channel: ChannelId,
    },
    /// An external `http://` or `https://` web link.
    Link {
        /// Validated URL.
        url: String,
        /// Optional display title supplied by the author.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
}

/// Which kind of embedded resource a [`ResolvedEmbed::Hidden`] placeholder stands in for.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HiddenEmbedKind {
    /// A file that was deleted or that the reader may not access.
    File,
    /// A message that was deleted or lives in a channel the reader may not access.
    Message,
    /// A channel that was deleted or that the reader may not access.
    Channel,
}

/// An [`EmbedTarget`] resolved for the specific reader requesting the canvas.
///
/// Targets that the reader may not see (or that no longer exist) always resolve to [`Self::Hidden`]
/// so private text, file names, and channel names are never exposed.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ResolvedEmbed {
    /// A file the reader may download.
    File {
        /// Resolved file metadata.
        file: File,
    },
    /// A non-deleted message in a channel the reader may read.
    Message {
        /// Resolved message.
        message: Message,
        /// Name of the channel carrying the message (empty for direct messages).
        channel_name: String,
    },
    /// A channel the reader may see.
    Channel {
        /// Resolved channel metadata.
        channel: Channel,
    },
    /// An external web link.
    Link {
        /// Validated URL.
        url: String,
        /// Optional author-supplied display title.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// Placeholder shown when the reader lacks access or the target is gone.
    Hidden {
        /// Which kind of target is hidden.
        kind: HiddenEmbedKind,
    },
}

/// Who a standalone canvas share applies to.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ShareTarget {
    /// One workspace member.
    Member {
        /// Target member ID.
        member: MemberId,
    },
    /// A workspace channel.
    Channel {
        /// Target channel ID.
        channel: ChannelId,
    },
}

/// One share entry on a standalone canvas.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasShare {
    /// Who receives access.
    pub target: ShareTarget,
    /// Granted level (`view` or `edit`).
    pub access: ShareAccess,
    /// Member who granted or last updated the share.
    pub shared_by: MemberId,
    /// When the share was last updated.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub updated_at: Timestamp,
}

/// Summary metadata of a canvas, carried in lists, search hits, and workspace events.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasSummary {
    /// Its ID.
    pub id: CanvasId,
    /// Owning channel for a channel's main canvas, or `None` for a standalone canvas.
    #[serde(default)]
    pub channel: Option<ChannelId>,
    /// Member who created and owns a standalone canvas (or created a channel canvas).
    pub owner: MemberId,
    /// Canvas title (may be empty for an untitled canvas).
    pub title: String,
    /// Current per-canvas operation sequence number.
    pub seq: CanvasSeq,
    /// When the canvas was created.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// When the canvas metadata or content was last updated.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub updated_at: Timestamp,
    /// Member who made the most recent update.
    pub updated_by: MemberId,
}

/// One live block rendered for a reader, with embeds resolved against that reader's permissions.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RenderedBlockView {
    /// Stable block identifier.
    pub id: CanvasBlockId,
    /// Structural kind.
    pub kind: BlockKind,
    /// Raw mrkdwn (or literal code for [`BlockKind::Code`]).
    pub text: String,
    /// Checklist completion state.
    #[serde(default)]
    pub checked: bool,
    /// Optional code-block language tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Reader-resolved embed when [`kind`](Self::kind) is [`BlockKind::Embed`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embed: Option<ResolvedEmbed>,
}

/// Stored block representation captured inside a [`CanvasVersion`](CanvasVersionView) snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionBlock {
    /// Stable block identifier.
    pub id: CanvasBlockId,
    /// Structural kind.
    pub kind: BlockKind,
    /// Block text at the time of the snapshot.
    pub text: String,
    /// Checklist completion state.
    #[serde(default)]
    pub checked: bool,
    /// Optional code-block language tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Unresolved embed target (resolved per reader whenever the version is viewed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embed: Option<EmbedTarget>,
}

/// Initial block supplied when creating a canvas with [`Create`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewBlock {
    /// Structural kind.
    #[serde(default)]
    pub kind: BlockKind,
    /// Initial block text.
    #[serde(default)]
    pub text: String,
    /// Initial checklist state.
    #[serde(default)]
    pub checked: bool,
    /// Optional code-block language tag.
    #[serde(default)]
    pub language: Option<String>,
    /// Optional embed target.
    #[serde(default)]
    pub embed: Option<EmbedTarget>,
}

/// Full view of a canvas returned by [`Create`], [`Get`], [`GetForChannel`], and [`Duplicate`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanvasView {
    /// Canvas metadata.
    pub canvas: CanvasSummary,
    /// Effective access the caller currently holds on this canvas.
    pub access: CanvasAccess,
    /// Full CRDT state used to initialise [`CanvasDocument`](crate::canvas_crdt::CanvasState) on a client.
    pub snapshot: CanvasSnapshot,
    /// Ordered live blocks with embeds resolved for the calling reader.
    pub blocks: Vec<RenderedBlockView>,
    /// Share entries when the caller has [`CanvasAccess::Manage`] on a standalone canvas; empty otherwise.
    #[serde(default)]
    pub shares: Vec<CanvasShare>,
}

/// Metadata for one saved history version of a canvas.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasVersionSummary {
    /// Version identifier (UUIDv7, ordered chronologically).
    pub id: CanvasVersionId,
    /// Canvas this version belongs to.
    pub canvas: CanvasId,
    /// Canvas operation sequence captured in this version.
    pub seq: CanvasSeq,
    /// Canvas title at this version.
    pub title: String,
    /// Member whose edit or action produced this version.
    pub author: MemberId,
    /// Optional label describing the version.
    pub label: String,
    /// When this version was recorded.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
}

/// Full contents of one saved history version, with embeds resolved for the calling reader.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanvasVersionView {
    /// Version metadata.
    pub version: CanvasVersionSummary,
    /// Ordered blocks at this version, with reader-resolved embeds.
    pub blocks: Vec<RenderedBlockView>,
}

/// One comment or reply attached to a canvas block.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasComment {
    /// Comment identifier.
    pub id: CanvasCommentId,
    /// Canvas this comment belongs to.
    pub canvas: CanvasId,
    /// Stable block identifier this comment thread anchors to.
    pub block: CanvasBlockId,
    /// Parent root comment ID for a reply, or `None` for a root comment.
    #[serde(default)]
    pub parent: Option<CanvasCommentId>,
    /// Member who wrote the comment.
    pub author: MemberId,
    /// Comment body in Rivet mrkdwn.
    pub text: String,
    /// When a root comment thread was resolved, or `None` while open.
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(with = "Option<String>"))]
    pub resolved_at: Option<Timestamp>,
    /// Member who resolved the thread, if resolved.
    #[serde(default)]
    pub resolved_by: Option<MemberId>,
    /// When the comment was created.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// When the comment was last updated.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub updated_at: Timestamp,
}

/// One root comment thread on a canvas block together with its chronological replies.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasCommentThread {
    /// Root comment anchored to a block.
    pub root: CanvasComment,
    /// Replies to [`root`](Self::root), oldest first.
    pub replies: Vec<CanvasComment>,
}

/// Ephemeral cursor or selection position of one active collaborator inside a canvas.
///
/// Anchored to [`CharId`]s when inside text so concurrent edits by other users do not shift the
/// cursor unexpectedly. Never stored in the database.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasCursor {
    /// Block containing the selection anchor.
    pub block: CanvasBlockId,
    /// Optional RGA character ID for the selection anchor (`None` means start of block).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<CharId>,
    /// Optional RGA character ID for the selection head (`None` means start of block). A cursor
    /// without a selection repeats `anchor` here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<CharId>,
}

/// Frames sent by a client over the live canvas WebSocket (`GET /canvases/{id}/live`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CanvasClientFrame {
    /// First frame on the connection: request every op committed after `since`.
    Hello {
        /// Last canvas sequence already applied by this client.
        since: CanvasSeq,
    },
    /// Submit an idempotent CRDT edit batch on this open canvas.
    Apply {
        /// Client-generated batch UUID preventing duplicate application on retry.
        op_id: Uuid,
        /// Operations in this batch (up to [`MAX_OPS_PER_BATCH`]).
        ops: Vec<CanvasOp>,
    },
    /// Broadcast this member's ephemeral cursor position (or `None` to clear it).
    Cursor {
        /// Current cursor position, or `None` when focus leaves the canvas.
        cursor: Option<CanvasCursor>,
    },
    /// Keepalive ping.
    Ping,
}

/// Frames sent by the server over the live canvas WebSocket (`GET /canvases/{id}/live`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CanvasServerFrame {
    /// Catch-up finished; the socket is now live at `seq`.
    Ready {
        /// Current canvas operation sequence.
        seq: CanvasSeq,
        /// Caller's current access level on this canvas.
        access: CanvasAccess,
        /// Members currently viewing this canvas across all servers.
        viewers: Vec<MemberId>,
    },
    /// One committed edit batch appended to the canvas log.
    Ops {
        /// The committed log entry.
        entry: CanvasLogEntry,
    },
    /// Confirmation that an [`CanvasClientFrame::Apply`] batch committed (or matched an earlier send).
    Ack {
        /// Client batch ID that was accepted.
        op_id: Uuid,
        /// Assigned canvas sequence.
        seq: CanvasSeq,
    },
    /// Replace the local base and rebase pending edits after cleanup, a missing dependency or a retry.
    Reload {
        /// Canvas sequence represented by `snapshot`.
        seq: CanvasSeq,
        /// Full CRDT state at `seq`.
        snapshot: CanvasSnapshot,
    },
    /// Ephemeral cursor update from another collaborator.
    Cursor {
        /// Collaborator who moved their cursor.
        member: MemberId,
        /// New cursor position, or `None` when cleared.
        cursor: Option<CanvasCursor>,
    },
    /// Ephemeral notification that a collaborator opened or closed this canvas.
    Viewer {
        /// Collaborator who arrived or departed.
        member: MemberId,
        /// `true` when present on the canvas, `false` when they left.
        present: bool,
    },
    /// Caller's live access level changed without losing read access (for example `edit` -> `view`).
    Access {
        /// Updated access level.
        access: CanvasAccess,
    },
    /// Comments on this canvas were added or updated.
    CommentsChanged,
    /// Non-fatal error answering one client frame (for example an invalid or forbidden edit).
    Error {
        /// Batch ID that failed, when answering [`CanvasClientFrame::Apply`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        op_id: Option<Uuid>,
        /// Why the frame was refused.
        error: ApiError,
    },
    /// Answer to [`CanvasClientFrame::Ping`].
    Pong,
    /// Connection is closing because access was revoked, the canvas was deleted, or the session ended.
    Closing {
        /// Reason for closing.
        error: ApiError,
    },
}

/// Validates and trims a canvas title (empty titles are permitted for untitled canvases).
///
/// # Errors
///
/// Returns [`ApiError`] if the title exceeds [`MAX_TITLE`] characters or contains control characters.
pub fn check_title(input: &str) -> Result<&str, ApiError> {
    let title = input.trim();
    if title.chars().count() > MAX_TITLE {
        return Err(ApiError::invalid(format!("Canvas titles can be up to {MAX_TITLE} characters.")));
    }
    if title.chars().any(char::is_control) {
        return Err(ApiError::invalid("Canvas titles must stay on one line."));
    }
    Ok(title)
}

/// Validates a code-block language label.
///
/// # Errors
///
/// Returns [`ApiError`] if the label is longer than [`MAX_LANGUAGE`] characters or contains
/// disallowed characters.
pub fn check_language(input: &str) -> Result<&str, ApiError> {
    let lang = input.trim();
    if input.chars().count() > MAX_LANGUAGE {
        return Err(ApiError::invalid(format!("Code language names can be up to {MAX_LANGUAGE} characters.")));
    }
    if !lang.chars().all(|c| c.is_alphanumeric() || "+-#._/ ".contains(c)) {
        return Err(ApiError::invalid("That code language name isn't valid."));
    }
    Ok(lang)
}

/// Validates an [`EmbedTarget`], checking URL syntax and optional title bounds on link embeds.
///
/// # Errors
///
/// Returns [`ApiError`] if a link embed has an invalid URL or overlong title.
pub fn check_embed_target(target: &EmbedTarget) -> Result<(), ApiError> {
    if let EmbedTarget::Link { url, title } = target {
        if url.chars().count() > MAX_URL {
            return Err(ApiError::invalid(format!("Use a link with at most {MAX_URL} characters.")));
        }
        bookmarks::check_url(url)?;
        if let Some(title) = title {
            if title.chars().count() > MAX_EMBED_TITLE {
                return Err(ApiError::invalid(format!("Link embed titles can be up to {MAX_EMBED_TITLE} characters.")));
            }
            if title.chars().any(char::is_control) {
                return Err(ApiError::invalid("Link embed titles must stay on one line."));
            }
        }
    }
    Ok(())
}

/// Validates and trims a canvas comment body.
///
/// # Errors
///
/// Returns [`ApiError`] if the comment is empty, contains null bytes, or exceeds [`MAX_COMMENT_TEXT`].
pub fn check_comment_text(input: &str) -> Result<&str, ApiError> {
    let text = input.trim();
    if text.is_empty() {
        return Err(ApiError::invalid("Write a comment first."));
    }
    if text.contains('\0') {
        return Err(ApiError::invalid("Comments can't contain null bytes."));
    }
    if text.chars().count() > MAX_COMMENT_TEXT {
        return Err(ApiError::invalid(format!("Comments can be up to {MAX_COMMENT_TEXT} characters.")));
    }
    Ok(text)
}

/// Validates and trims an optional manual version label.
///
/// # Errors
///
/// Returns [`ApiError`] if the label exceeds [`MAX_VERSION_LABEL`] characters or has control characters.
pub fn check_version_label(input: &str) -> Result<&str, ApiError> {
    let label = input.trim();
    if label.chars().count() > MAX_VERSION_LABEL {
        return Err(ApiError::invalid(format!("Version labels can be up to {MAX_VERSION_LABEL} characters.")));
    }
    if label.chars().any(char::is_control) {
        return Err(ApiError::invalid("Version labels must stay on one line."));
    }
    Ok(label)
}

/// Creates a channel's main canvas (when `channel` is set) or a private standalone canvas.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Create {
    /// Channel to attach this main canvas to, or `None` for a standalone canvas.
    #[serde(default)]
    pub channel: Option<ChannelId>,
    /// Initial title, up to [`MAX_TITLE`] characters.
    #[serde(default)]
    pub title: String,
    /// Optional initial blocks to populate the new canvas.
    #[serde(default)]
    pub blocks: Vec<NewBlock>,
}
method!(Create, "canvases.create" => CanvasView);

/// Fetches one canvas by ID with its CRDT snapshot and reader-resolved embeds.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Get {
    /// Canvas to open.
    pub canvas: CanvasId,
}
method!(Get, "canvases.get" => CanvasView);

/// Fetches a channel's main canvas, or `None` when the channel has no canvas yet.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GetForChannel {
    /// Channel whose main canvas to fetch.
    pub channel: ChannelId,
}
method!(GetForChannel, "canvases.getForChannel" => Option<CanvasView>);

/// Lists canvases the caller may see, ordered by most recently updated with keyset pagination.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct List {
    /// Optional channel filter (returns that channel's canvas and standalone canvases shared with it).
    #[serde(default)]
    pub channel: Option<ChannelId>,
    /// When `true`, return only standalone canvases.
    #[serde(default)]
    pub standalone_only: bool,
    /// Keyset cursor from [`ListOutput::next`] on the previous page.
    #[serde(default)]
    pub after: Option<String>,
    /// Page size, up to [`MAX_LIST_PAGE`]. Defaults to [`DEFAULT_LIST_PAGE`].
    #[serde(default)]
    pub limit: Option<u16>,
}
method!(List, "canvases.list" => ListOutput);

/// One page of visible canvases.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListOutput {
    /// Canvases on this page, newest update first.
    pub canvases: Vec<CanvasSummary>,
    /// Pass as [`List::after`] for the next page, or `None` at the end.
    pub next: Option<String>,
}

/// Renames a canvas.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Rename {
    /// Canvas to rename.
    pub canvas: CanvasId,
    /// New title, up to [`MAX_TITLE`] characters.
    pub title: String,
}
method!(Rename, "canvases.rename" => CanvasSummary);

/// Creates a new private standalone canvas copying a readable canvas's visible blocks.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Duplicate {
    /// Source canvas to copy.
    pub canvas: CanvasId,
    /// Optional title for the copy; defaults to `"Copy of <title>"` when omitted.
    #[serde(default)]
    pub title: Option<String>,
}
method!(Duplicate, "canvases.duplicate" => CanvasView);

/// Grants, updates, or revokes a share on a standalone canvas.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Share {
    /// Standalone canvas to share.
    pub canvas: CanvasId,
    /// Member or channel to update.
    pub target: ShareTarget,
    /// Granted level, or `None` to revoke access for `target`.
    #[serde(default)]
    pub access: Option<ShareAccess>,
}
method!(Share, "canvases.share" => ShareOutput);

/// Current share list of a standalone canvas after [`Share`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareOutput {
    /// All active shares on this canvas.
    pub shares: Vec<CanvasShare>,
}

/// Deletes a canvas.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Delete {
    /// Canvas to delete.
    pub canvas: CanvasId,
}
method!(Delete, "canvases.delete" => Empty);

/// Applies one idempotent batch of CRDT edit operations to a canvas over HTTP.
///
/// On a conflict, fetch the current snapshot and rebase the pending queue before retrying.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Apply {
    /// Target canvas.
    pub canvas: CanvasId,
    /// Client-generated batch ID preventing duplicate application on retries.
    pub op_id: Uuid,
    /// Operations to apply (up to [`MAX_OPS_PER_BATCH`]).
    pub ops: Vec<CanvasOp>,
}
method!(Apply, "canvases.apply" => ApplyOutput);

/// Server acknowledgement for [`Apply`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyOutput {
    /// Assigned per-canvas operation sequence.
    pub seq: CanvasSeq,
    /// `true` if the server compacted old entries from the operation log during this write.
    pub compacted: bool,
    /// A previous request committed this ID. Drop the pending batch and fetch a fresh snapshot.
    pub replayed: bool,
}

/// Catches up a canvas client from `since`, returning missed ops or a full reload snapshot.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Sync {
    /// Target canvas.
    pub canvas: CanvasId,
    /// Last per-canvas sequence already applied by the client.
    pub since: CanvasSeq,
}
method!(Sync, "canvases.sync" => SyncOutput);

/// Incremental ops or a full snapshot returned by [`Sync`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SyncOutput {
    /// Every operation committed after `since`, in sequence order.
    Ops {
        /// Latest sequence included.
        seq: CanvasSeq,
        /// Ordered log entries.
        ops: Vec<CanvasLogEntry>,
    },
    /// Client is behind the compacted log tail and must replace its state with `snapshot`.
    Reload {
        /// Sequence represented by `snapshot`.
        seq: CanvasSeq,
        /// Full CRDT state at `seq`.
        snapshot: CanvasSnapshot,
        /// Ordered live blocks with reader-resolved embeds.
        blocks: Vec<RenderedBlockView>,
    },
}

/// Resolves embed targets for the calling reader within a readable canvas.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResolveEmbeds {
    /// Readable canvas context.
    pub canvas: CanvasId,
    /// Embed targets to resolve (up to [`MAX_BLOCKS`]).
    pub targets: Vec<EmbedTarget>,
}
method!(ResolveEmbeds, "canvases.resolveEmbeds" => ResolveEmbedsOutput);

/// Resolved embeds in the same order as [`ResolveEmbeds::targets`].
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolveEmbedsOutput {
    /// Resolved embeds or [`ResolvedEmbed::Hidden`] placeholders.
    pub embeds: Vec<ResolvedEmbed>,
}

/// Lists saved history versions of a canvas, newest first, with keyset pagination.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Versions {
    /// Target canvas.
    pub canvas: CanvasId,
    /// Version ID from [`VersionsOutput::next`] on the previous page.
    #[serde(default)]
    pub after: Option<CanvasVersionId>,
    /// Page size, up to [`MAX_VERSIONS_PAGE`]. Defaults to [`DEFAULT_VERSIONS_PAGE`].
    #[serde(default)]
    pub limit: Option<u16>,
}
method!(Versions, "canvases.versions" => VersionsOutput);

/// One page of saved history versions.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionsOutput {
    /// Version summaries, newest first.
    pub versions: Vec<CanvasVersionSummary>,
    /// Pass as [`Versions::after`] for the next page, or `None` at the end.
    pub next: Option<CanvasVersionId>,
}

/// Reads the full blocks of one saved history version, with embeds resolved for the caller.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GetVersion {
    /// Target canvas.
    pub canvas: CanvasId,
    /// Version to read.
    pub version: CanvasVersionId,
}
method!(GetVersion, "canvases.getVersion" => CanvasVersionView);

/// Records a manual history snapshot of the canvas's current state.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SaveVersion {
    /// Target canvas.
    pub canvas: CanvasId,
    /// Optional short label for this checkpoint.
    #[serde(default)]
    pub label: String,
}
method!(SaveVersion, "canvases.saveVersion" => CanvasVersionSummary);

/// Restores a canvas to an earlier saved version, recording a new version so nothing is lost.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RestoreVersion {
    /// Target canvas.
    pub canvas: CanvasId,
    /// Historical version to restore.
    pub version: CanvasVersionId,
}
method!(RestoreVersion, "canvases.restoreVersion" => RestoreVersionOutput);

/// Result of [`RestoreVersion`], including the new restored version and updated canvas view.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RestoreVersionOutput {
    /// The newly recorded version representing the restored state.
    pub version: CanvasVersionSummary,
    /// The updated canvas after restoration.
    pub view: CanvasView,
}

/// Lists comment threads on a canvas, optionally filtered to one block or open threads only.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Comments {
    /// Target canvas.
    pub canvas: CanvasId,
    /// Optional block filter.
    #[serde(default)]
    pub block: Option<CanvasBlockId>,
    /// When `false`, omit resolved comment threads.
    #[serde(default = "default_true")]
    pub include_resolved: bool,
}
method!(Comments, "canvases.comments" => CommentsOutput);

/// Serde default helper returning `true`.
fn default_true() -> bool {
    true
}

/// Comment threads on a canvas.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentsOutput {
    /// Root threads with their chronological replies.
    pub threads: Vec<CanvasCommentThread>,
}

/// Adds a root comment to a block or a reply to an existing root comment.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommentAdd {
    /// Target canvas.
    pub canvas: CanvasId,
    /// Block the comment thread is anchored to.
    pub block: CanvasBlockId,
    /// Root comment ID when replying, or `None` to start a new thread on `block`.
    #[serde(default)]
    pub parent: Option<CanvasCommentId>,
    /// Comment body in mrkdwn, up to [`MAX_COMMENT_TEXT`] characters.
    pub text: String,
}
method!(CommentAdd, "canvases.commentAdd" => CanvasComment);

/// Marks a root comment thread as resolved or reopens it.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommentResolve {
    /// Target canvas.
    pub canvas: CanvasId,
    /// Root comment to resolve or reopen.
    pub comment: CanvasCommentId,
    /// `true` to resolve, `false` to reopen.
    pub resolved: bool,
}
method!(CommentResolve, "canvases.commentResolve" => CanvasComment);

#[cfg(test)]
mod tests {
    use super::*;

    /// Confirms validation rejects control characters, bad embed links, and overlong text without
    /// echoing user input in error messages.
    #[test]
    fn validation_checks_titles_languages_links_and_comments() {
        assert_eq!(check_title("  Project plan  ").unwrap(), "Project plan");
        assert_eq!(check_title("   ").unwrap(), "");
        assert!(check_title("line1\nline2").is_err());
        assert!(check_title(&"a".repeat(MAX_TITLE + 1)).is_err());

        assert_eq!(check_language("rust").unwrap(), "rust");
        assert!(check_language("rust\njs").is_err());

        assert!(check_embed_target(&EmbedTarget::Link { url: "https://example.com".into(), title: Some("Docs".into()) }).is_ok());
        let bad = check_embed_target(&EmbedTarget::Link { url: "javascript:alert(1)".into(), title: None }).unwrap_err();
        assert!(!bad.message.contains("javascript"));

        assert_eq!(check_comment_text("  Looks good  ").unwrap(), "Looks good");
        assert!(check_comment_text("   ").is_err());
        assert!(check_comment_text("a\0b").is_err());
    }
}
