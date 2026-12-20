//! Collaborative canvases: lifecycle, sharing, per-canvas CRDT log, history, comments, and live sync.
//!
//! Canvas metadata changes (create, rename, duplicate, share, restore, delete) run through [`Change`] so
//! workspace lists stay consistent in the workspace event log. High-frequency document edits,
//! history snapshots and block comments lock only their own row in `canvases`
//! (`for no key update`) and append to the per-canvas `canvas_ops` table, avoiding workspace lock
//! contention and event-log flooding.

/// Live WebSocket hub for real-time canvas ops, ephemeral cursors, viewer presence, and revocation.
pub mod live;

use std::collections::{HashMap, HashSet};

use axum::Router;
use axum::routing::get;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::{SignedDuration, Timestamp};
use rivet_core::canvas::{
    Apply, ApplyOutput, BlockKind, CanvasAccess, CanvasComment, CanvasCommentThread, CanvasShare, CanvasSummary, CanvasVersionSummary,
    CanvasVersionView, CanvasView, CommentAdd, CommentResolve, Comments, CommentsOutput, Create, DEFAULT_LIST_PAGE, DEFAULT_VERSIONS_PAGE,
    Delete, Duplicate, EmbedTarget, Get, GetForChannel, GetVersion, HiddenEmbedKind, List, ListOutput, MAX_BLOCK_TEXT, MAX_BLOCKS,
    MAX_CANVAS_CHARS, MAX_COMMENTS_PER_CANVAS, MAX_LIST_PAGE, MAX_OPS_PER_BATCH, MAX_SHARES, MAX_TITLE, MAX_VERSIONS_PAGE,
    MAX_VERSIONS_PER_CANVAS, NewBlock, Rename, RenderedBlockView, ResolveEmbeds, ResolveEmbedsOutput, ResolvedEmbed, RestoreVersion,
    RestoreVersionOutput, SaveVersion, Share, ShareAccess, ShareOutput, ShareTarget, Sync, SyncOutput, VersionBlock, Versions,
    VersionsOutput, check_comment_text, check_embed_target, check_language, check_title, check_version_label,
};
use rivet_core::canvas_crdt::{CanvasLogEntry, CanvasOp, CanvasSnapshot, CanvasState, CharId, PositionKey, Stamp};
use rivet_core::channel::ChannelKind;
use rivet_core::workspace::Role;
use rivet_core::{
    ApiError, CanvasBlockId, CanvasCommentId, CanvasId, CanvasSeq, CanvasVersionId, ChannelId, Empty, ErrorCode, Event, MemberId,
};
use sqlx::types::Json;
use sqlx::{PgConnection, Postgres, QueryBuilder};
use uuid::Uuid;

use crate::auth::Actor;
use crate::bus::Notice;
use crate::change::{Audience, Change};
use crate::channels::{Access, access, writable};
use crate::error::is_duplicate;
use crate::files::{self, FileRow};
use crate::messages::MessageRow;
use crate::reminders::pg_timestamp;
use crate::rpc::Rpc;
use crate::{App, Error, Result, members};

/// Compact old rows from `canvas_ops` once this many edits accumulate past `compacted_seq`.
pub(crate) const COMPACT_AFTER_OPS: i64 = 100;
/// Retain this many newest ops in `canvas_ops` after compaction so brief disconnects catch up incrementally.
pub(crate) const KEEP_TAIL_OPS: i64 = 50;
/// Most ops sent on incremental catch-up (`canvases.sync` or live WebSocket hello) before asking for a full reload.
pub(crate) const MAX_OP_REPLAY: i64 = 500;
/// Minimum elapsed time between automatic history snapshots during continuous editing.
const AUTO_VERSION_INTERVAL: SignedDuration = SignedDuration::from_secs(10 * 60);
/// Number of edit batches since the last history snapshot that also triggers an automatic snapshot.
const AUTO_VERSION_OPS: i64 = 50;
/// Quiet gap after which a change of author triggers an automatic history snapshot.
const AUTO_VERSION_AUTHOR_GAP: SignedDuration = SignedDuration::from_secs(60);
/// Maximum byte length of an encoded keyset cursor for `canvases.list`.
const MAX_CURSOR_BYTES: usize = 128;

/// Registers all RPC methods of [`rivet_core::canvas`]. Every method stays closed to bots.
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(create)
        .on(get_canvas)
        .on(get_for_channel)
        .on(list)
        .on(rename)
        .on(duplicate)
        .on(share)
        .on(delete)
        .on(apply)
        .on(sync)
        .on(resolve_embeds_rpc)
        .on(versions)
        .on(get_version)
        .on(save_version)
        .on(restore_version)
        .on(comments)
        .on(comment_add)
        .on(comment_resolve)
}

/// Plain HTTP/WebSocket routes for live canvas sessions (`GET /canvases/{id}/live`).
pub fn http_routes() -> Router<App> {
    Router::new().route("/canvases/{id}/live", get(live::connect))
}

/// Full row read from `canvases`.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct CanvasRow {
    /// Canvas identifier.
    pub(crate) id: CanvasId,
    /// Owning channel for a channel's main canvas, or `None` for a standalone canvas.
    pub(crate) channel_id: Option<ChannelId>,
    /// Member who created and owns a standalone canvas (or created a channel canvas).
    pub(crate) owner_id: MemberId,
    /// Canvas title.
    pub(crate) title: String,
    /// Current per-canvas operation sequence number.
    pub(crate) seq: CanvasSeq,
    /// Highest `seq` already compacted.
    pub(crate) compacted_seq: CanvasSeq,
    /// Lowest `seq` still replayable from `canvas_ops`.
    pub(crate) min_replay_seq: CanvasSeq,
    /// Materialized CRDT snapshot.
    pub(crate) state_json: Json<CanvasSnapshot>,
    /// Sequence at which the last history version was recorded.
    pub(crate) last_version_seq: CanvasSeq,
    /// Timestamp of the last history version, if any.
    pub(crate) last_version_at: Option<jiff_sqlx::Timestamp>,
    /// When the canvas was created.
    pub(crate) created_at: jiff_sqlx::Timestamp,
    /// When the canvas was last updated.
    pub(crate) updated_at: jiff_sqlx::Timestamp,
    /// Member who made the last update.
    pub(crate) updated_by: MemberId,
}

/// Summary-only row read from `canvases` (skips decoding `state_json` for list and search views).
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct CanvasSummaryRow {
    /// Canvas identifier.
    pub(crate) id: CanvasId,
    /// Owning channel, if any.
    pub(crate) channel_id: Option<ChannelId>,
    /// Owner member ID.
    pub(crate) owner_id: MemberId,
    /// Canvas title.
    pub(crate) title: String,
    /// Current per-canvas sequence number.
    pub(crate) seq: CanvasSeq,
    /// When the canvas was created.
    pub(crate) created_at: jiff_sqlx::Timestamp,
    /// When the canvas was last updated.
    pub(crate) updated_at: jiff_sqlx::Timestamp,
    /// Member who made the last update.
    pub(crate) updated_by: MemberId,
}

impl From<&CanvasRow> for CanvasSummary {
    fn from(row: &CanvasRow) -> Self {
        Self {
            id: row.id,
            channel: row.channel_id,
            owner: row.owner_id,
            title: row.title.clone(),
            seq: row.seq,
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
            updated_by: row.updated_by,
        }
    }
}

impl From<CanvasSummaryRow> for CanvasSummary {
    fn from(row: CanvasSummaryRow) -> Self {
        Self {
            id: row.id,
            channel: row.channel_id,
            owner: row.owner_id,
            title: row.title,
            seq: row.seq,
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
            updated_by: row.updated_by,
        }
    }
}

/// One row from `canvas_ops`.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct CanvasOpRow {
    /// Per-canvas sequence position.
    pub(crate) seq: CanvasSeq,
    /// Client-generated idempotency batch ID.
    pub(crate) op_id: Uuid,
    /// Member who submitted the batch.
    pub(crate) author_id: MemberId,
    /// Operations in the batch.
    pub(crate) ops_json: Json<Vec<CanvasOp>>,
    /// When the batch was committed.
    pub(crate) created_at: jiff_sqlx::Timestamp,
}

impl From<CanvasOpRow> for CanvasLogEntry {
    fn from(row: CanvasOpRow) -> Self {
        Self { seq: row.seq, op_id: row.op_id, author: row.author_id, ops: row.ops_json.0, created_at: row.created_at.to_jiff() }
    }
}

/// One row from `canvas_versions` (summary columns).
#[derive(Debug, sqlx::FromRow)]
struct VersionSummaryRow {
    /// Version ID.
    id: CanvasVersionId,
    /// Owning canvas ID.
    canvas_id: CanvasId,
    /// Sequence captured in this version.
    seq: CanvasSeq,
    /// Title captured in this version.
    title: String,
    /// Author member ID.
    author_id: MemberId,
    /// Optional label.
    label: String,
    /// Creation timestamp.
    created_at: jiff_sqlx::Timestamp,
}

impl From<VersionSummaryRow> for CanvasVersionSummary {
    fn from(row: VersionSummaryRow) -> Self {
        Self {
            id: row.id,
            canvas: row.canvas_id,
            seq: row.seq,
            title: row.title,
            author: row.author_id,
            label: row.label,
            created_at: row.created_at.to_jiff(),
        }
    }
}

/// One row from `canvas_versions` including its stored blocks.
#[derive(Debug, sqlx::FromRow)]
struct VersionFullRow {
    /// Summary columns.
    #[sqlx(flatten)]
    summary: VersionSummaryRow,
    /// Snapshotted blocks.
    blocks_json: Json<Vec<VersionBlock>>,
}

/// One row from `canvas_comments`.
#[derive(Debug, sqlx::FromRow)]
struct CommentRow {
    /// Comment ID.
    id: CanvasCommentId,
    /// Owning canvas ID.
    canvas_id: CanvasId,
    /// Anchored block ID.
    block_id: CanvasBlockId,
    /// Optional root comment ID when this row is a reply.
    parent_id: Option<CanvasCommentId>,
    /// Author member ID.
    author_id: MemberId,
    /// Comment body.
    text: String,
    /// When resolved, if resolved.
    resolved_at: Option<jiff_sqlx::Timestamp>,
    /// Who resolved it, if resolved.
    resolved_by: Option<MemberId>,
    /// Creation time.
    created_at: jiff_sqlx::Timestamp,
    /// Last update time.
    updated_at: jiff_sqlx::Timestamp,
}

impl From<CommentRow> for CanvasComment {
    fn from(row: CommentRow) -> Self {
        Self {
            id: row.id,
            canvas: row.canvas_id,
            block: row.block_id,
            parent: row.parent_id,
            author: row.author_id,
            text: row.text,
            resolved_at: row.resolved_at.map(|t| t.to_jiff()),
            resolved_by: row.resolved_by,
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
        }
    }
}

/// Standard "not found" error used whenever a canvas does not exist or the caller lacks read access.
pub(crate) fn not_found() -> ApiError {
    ApiError::not_found("That canvas doesn't exist.")
}

/// Appends the SQL `where` predicate restricting `alias` (a `canvases` table alias) to non-deleted
/// canvases in `actor.workspace` that `actor` may read.
///
/// Shared between `canvases.list` and `search.canvases` so visibility rules stay identical.
pub(crate) fn push_readable_canvas(qb: &mut QueryBuilder<Postgres>, actor: &Actor, alias: &'static str) {
    let sees_public = actor.can_read_public_channels();
    qb.push(alias)
        .push(".workspace_id = ")
        .push_bind(actor.workspace)
        .push(" and ")
        .push(alias)
        .push(".deleted_at is null and ((")
        .push(alias)
        .push(".channel_id is not null and exists (select 1 from channels ch where ch.id = ")
        .push(alias)
        .push(".channel_id and ch.workspace_id = ")
        .push_bind(actor.workspace)
        .push(" and (exists (select 1 from channel_members cm where cm.channel_id = ch.id and cm.member_id = ")
        .push_bind(actor.member)
        .push(") or (ch.kind = 'public' and ")
        .push_bind(sees_public)
        .push(")))) or (")
        .push(alias)
        .push(".channel_id is null and (")
        .push(alias)
        .push(".owner_id = ")
        .push_bind(actor.member)
        .push(" or exists (select 1 from canvas_member_shares cms where cms.canvas_id = ")
        .push(alias)
        .push(".id and cms.member_id = ")
        .push_bind(actor.member)
        .push(") or exists (select 1 from canvas_channel_shares ccs join channels ch on ch.id = ccs.channel_id and ch.workspace_id = ")
        .push_bind(actor.workspace)
        .push(" where ccs.canvas_id = ")
        .push(alias)
        .push(".id and (exists (select 1 from channel_members cm where cm.channel_id = ch.id and cm.member_id = ")
        .push_bind(actor.member)
        .push(") or (ch.kind = 'public' and ")
        .push_bind(sees_public)
        .push("))))))");
}

/// Returns the canvases among `ids` that `actor` may read now. The gateway uses it on replay,
/// because an event can name a canvas whose share has ended since.
///
/// # Errors
///
/// When the database query fails.
pub(crate) async fn readable_ids(db: &mut PgConnection, actor: &Actor, ids: &[CanvasId]) -> Result<HashSet<CanvasId>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let mut query = QueryBuilder::new("select cv.id from canvases cv where cv.id = any(");
    query.push_bind(ids).push(") and ");
    push_readable_canvas(&mut query, actor, "cv");
    let readable: Vec<CanvasId> = query.build_query_scalar().fetch_all(db).await?;
    Ok(readable.into_iter().collect())
}

/// Loads a non-deleted canvas in `actor.workspace`, optionally acquiring `for no key update`, and
/// resolves `actor`'s effective [`CanvasAccess`].
///
/// # Errors
///
/// Returns `NotFound` when the canvas does not exist, belongs to another workspace, was deleted,
/// or `actor` has no read access.
pub(crate) async fn load_access(
    db: &mut PgConnection,
    actor: &Actor,
    canvas_id: CanvasId,
    lock_row: bool,
) -> Result<(CanvasRow, CanvasAccess)> {
    let sql = if lock_row {
        "select id, channel_id, owner_id, title, seq, compacted_seq, min_replay_seq,
                state_json, last_version_seq, last_version_at, created_at, updated_at, updated_by
           from canvases
          where id = $1 and workspace_id = $2 and deleted_at is null
            for no key update"
    } else {
        "select id, channel_id, owner_id, title, seq, compacted_seq, min_replay_seq,
                state_json, last_version_seq, last_version_at, created_at, updated_at, updated_by
           from canvases
          where id = $1 and workspace_id = $2 and deleted_at is null"
    };
    let row: Option<CanvasRow> = sqlx::query_as(sql).bind(canvas_id).bind(actor.workspace).fetch_optional(&mut *db).await?;
    let row = row.ok_or_else(not_found)?;
    let access = resolve_access(db, actor, row.id, row.owner_id, row.channel_id).await?;
    Ok((row, access))
}

/// Computes `actor`'s effective [`CanvasAccess`] from the canvas identity, owner and channel.
///
/// # Errors
///
/// Returns `NotFound` if `actor` may not view this canvas.
async fn resolve_access(
    db: &mut PgConnection,
    actor: &Actor,
    canvas: CanvasId,
    owner: MemberId,
    channel_id: Option<ChannelId>,
) -> Result<CanvasAccess> {
    if let Some(channel_id) = channel_id {
        let Access { channel, joined } = match access(db, actor, channel_id).await {
            Ok(acc) => acc,
            Err(Error::Api(api)) if api.code == ErrorCode::NotFound => return Err(not_found().into()),
            Err(other) => return Err(other),
        };
        if joined && !channel.archived {
            if owner == actor.member || actor.role >= Role::Admin {
                return Ok(CanvasAccess::Manage);
            }
            return Ok(CanvasAccess::Edit);
        }
        return Ok(CanvasAccess::View);
    }

    if owner == actor.member {
        return Ok(CanvasAccess::Manage);
    }

    let sees_public = actor.can_read_public_channels();
    let (direct, channel_level): (Option<ShareAccess>, Option<i32>) = sqlx::query_as(
        "select
             (select access from canvas_member_shares where canvas_id = $1 and member_id = $2),
             (select max(
                  case
                      when ccs.access = 'edit'
                       and exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $2)
                       and c.archived_at is null
                      then 2
                      else 1
                  end
              )
                from canvas_channel_shares ccs
                join channels c on c.id = ccs.channel_id and c.workspace_id = $3
               where ccs.canvas_id = $1
                 and (
                     exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $2)
                     or (c.kind = 'public' and $4)
                 ))",
    )
    .bind(canvas)
    .bind(actor.member)
    .bind(actor.workspace)
    .bind(sees_public)
    .fetch_one(db)
    .await?;

    let direct_level = match direct {
        Some(ShareAccess::Edit) => 2,
        Some(ShareAccess::View) => 1,
        None => 0,
    };
    let effective = direct_level.max(channel_level.unwrap_or(0));
    match effective {
        2 => Ok(CanvasAccess::Edit),
        1 => Ok(CanvasAccess::View),
        _ => Err(not_found().into()),
    }
}

/// Checks only whether `actor` currently holds [`CanvasAccess`] on `canvas_id` without decoding
/// the CRDT snapshot. Live sockets use this check on open and when permissions change.
///
/// # Errors
///
/// Returns a database error or `NotFound` if the canvas is absent or inaccessible.
pub(crate) async fn check_live_access(db: &mut PgConnection, actor: &Actor, canvas_id: CanvasId) -> Result<CanvasAccess> {
    /// Minimal metadata row needed to compute access.
    #[derive(sqlx::FromRow)]
    struct AccessRow {
        /// Channel ID if this is a channel canvas.
        channel_id: Option<ChannelId>,
        /// Owner member ID.
        owner_id: MemberId,
    }
    let row: Option<AccessRow> =
        sqlx::query_as("select channel_id, owner_id from canvases where id = $1 and workspace_id = $2 and deleted_at is null")
            .bind(canvas_id)
            .bind(actor.workspace)
            .fetch_optional(&mut *db)
            .await?;
    let row = row.ok_or_else(not_found)?;
    resolve_access(db, actor, canvas_id, row.owner_id, row.channel_id).await
}

/// Ensures `access` grants edit permission, returning a clear `Forbidden` error otherwise.
fn require_edit(access: CanvasAccess, channel_id: Option<ChannelId>) -> Result<()> {
    if access.can_edit() {
        return Ok(());
    }
    if channel_id.is_some() {
        return Err(ApiError::forbidden("Join the channel first, or make sure it isn't archived, to edit this canvas.").into());
    }
    Err(ApiError::forbidden("You only have view access to this canvas.").into())
}

/// Ensures `access` grants management permission (sharing/deleting).
fn require_manage(access: CanvasAccess, channel_id: Option<ChannelId>) -> Result<()> {
    if access.can_manage() {
        return Ok(());
    }
    if channel_id.is_some() {
        return Err(ApiError::forbidden("Only the canvas creator or an admin can delete a channel canvas.").into());
    }
    Err(ApiError::forbidden("Only the owner can manage this canvas.").into())
}

/// Loads all share entries for a standalone canvas.
async fn load_shares(db: &mut PgConnection, canvas_id: CanvasId) -> Result<Vec<CanvasShare>> {
    /// One member-share row.
    #[derive(sqlx::FromRow)]
    struct MemberShareRow {
        /// Shared member.
        member_id: MemberId,
        /// Access level.
        access: ShareAccess,
        /// Who shared it.
        shared_by: MemberId,
        /// Last update time.
        updated_at: jiff_sqlx::Timestamp,
    }
    /// One channel-share row.
    #[derive(sqlx::FromRow)]
    struct ChannelShareRow {
        /// Shared channel.
        channel_id: ChannelId,
        /// Access level.
        access: ShareAccess,
        /// Who shared it.
        shared_by: MemberId,
        /// Last update time.
        updated_at: jiff_sqlx::Timestamp,
    }
    let member_rows: Vec<MemberShareRow> =
        sqlx::query_as("select member_id, access, shared_by, updated_at from canvas_member_shares where canvas_id = $1 order by member_id")
            .bind(canvas_id)
            .fetch_all(&mut *db)
            .await?;
    let channel_rows: Vec<ChannelShareRow> = sqlx::query_as(
        "select channel_id, access, shared_by, updated_at from canvas_channel_shares where canvas_id = $1 order by channel_id",
    )
    .bind(canvas_id)
    .fetch_all(&mut *db)
    .await?;

    let mut shares = Vec::with_capacity(member_rows.len() + channel_rows.len());
    for r in member_rows {
        shares.push(CanvasShare {
            target: ShareTarget::Member { member: r.member_id },
            access: r.access,
            shared_by: r.shared_by,
            updated_at: r.updated_at.to_jiff(),
        });
    }
    for r in channel_rows {
        shares.push(CanvasShare {
            target: ShareTarget::Channel { channel: r.channel_id },
            access: r.access,
            shared_by: r.shared_by,
            updated_at: r.updated_at.to_jiff(),
        });
    }
    Ok(shares)
}

/// Synchronizes grants for live file embeds in the same transaction as the document.
async fn update_files(
    db: &mut PgConnection,
    actor: &Actor,
    canvas: CanvasId,
    previous: Option<&CanvasSnapshot>,
    state: &CanvasState,
) -> Result<()> {
    // An unrelated edit by the uploader must never authorize a guessed ID from another editor.
    let mut old = HashMap::new();
    if let Some(snapshot) = previous {
        for block in &snapshot.blocks {
            if block.alive
                && block.kind == BlockKind::Embed
                && let Some(EmbedTarget::File { file }) = block.embed
            {
                old.insert(block.id, (file, block.embed_stamp));
            }
        }
    }
    let mut additions = Vec::new();
    for block in state.ordered_blocks() {
        if block.kind == BlockKind::Embed
            && let Some(EmbedTarget::File { file }) = block.embed
        {
            if old.get(&block.id) == Some(&(file, block.embed_stamp)) {
                old.remove(&block.id);
            } else {
                additions.push((file, block.id));
            }
        }
    }
    // Check all new targets before retiring old grants. Moving a file can rely on its current grant.
    let mut blocks = Vec::new();
    let mut files = Vec::new();
    if !additions.is_empty() {
        let ids: Vec<_> = additions.iter().map(|(file, _)| *file).collect();
        let readable: HashSet<_> = files::readable_files(db, actor, &ids, true).await?.into_iter().map(|f| f.id).collect();
        for (file, block) in additions {
            if readable.contains(&file) {
                blocks.push(block);
                files.push(file);
            }
        }
    }
    if previous.is_none() || !old.is_empty() {
        let blocks: Vec<_> = old.keys().map(|b| b.0).collect();
        sqlx::query("delete from canvas_files where canvas_id=$1 and ($2 or block_id=any($3))")
            .bind(canvas)
            .bind(previous.is_none())
            .bind(blocks)
            .execute(&mut *db)
            .await?;
    }
    if !files.is_empty() {
        // Parallel arrays keep all grants in one statement, even for a large restore.
        sqlx::query(
            "insert into canvas_files (canvas_id,block_id,file_id)
                     select $1,block_id,file_id from unnest($2::uuid[],$3::uuid[]) as grants(block_id,file_id)",
        )
        .bind(canvas)
        .bind(blocks)
        .bind(files)
        .execute(db)
        .await?;
    }
    Ok(())
}

/// Resolves one [`EmbedTarget`] against `actor`'s permissions on `db`.
async fn resolve_one_embed(db: &mut PgConnection, actor: &Actor, target: &EmbedTarget) -> Result<ResolvedEmbed> {
    match target {
        EmbedTarget::File { file } => match files::load_readable_in(db, actor, *file).await {
            Ok(_) => {
                let row: Option<FileRow> = sqlx::query_as(
                    "select id, name, size, media_type, kind, width, height,
                            thumbnail_key is not null as has_thumbnail, uploaded_by, created_at
                       from files where id = $1 and workspace_id = $2",
                )
                .bind(*file)
                .bind(actor.workspace)
                .fetch_optional(db)
                .await?;
                match row {
                    Some(f) => Ok(ResolvedEmbed::File { file: f.into() }),
                    None => Ok(ResolvedEmbed::Hidden { kind: HiddenEmbedKind::File }),
                }
            }
            Err(Error::Api(api)) if api.code == ErrorCode::NotFound => Ok(ResolvedEmbed::Hidden { kind: HiddenEmbedKind::File }),
            Err(other) => Err(other),
        },
        EmbedTarget::Message { message } => {
            let row: Option<MessageRow> = sqlx::query_as("select * from message_view where id = $1 and workspace_id = $2 and not deleted")
                .bind(*message)
                .bind(actor.workspace)
                .fetch_optional(&mut *db)
                .await?;
            let Some(row) = row else {
                return Ok(ResolvedEmbed::Hidden { kind: HiddenEmbedKind::Message });
            };
            let msg: rivet_core::message::Message = row.into();
            match access(db, actor, msg.channel).await {
                Ok(acc) => Ok(ResolvedEmbed::Message { message: msg, channel_name: acc.channel.name }),
                Err(Error::Api(api)) if api.code == ErrorCode::NotFound => Ok(ResolvedEmbed::Hidden { kind: HiddenEmbedKind::Message }),
                Err(other) => Err(other),
            }
        }
        EmbedTarget::Channel { channel } => match access(db, actor, *channel).await {
            Ok(acc) => Ok(ResolvedEmbed::Channel { channel: acc.channel }),
            Err(Error::Api(api)) if api.code == ErrorCode::NotFound => Ok(ResolvedEmbed::Hidden { kind: HiddenEmbedKind::Channel }),
            Err(other) => Err(other),
        },
        EmbedTarget::Link { url, title } => Ok(ResolvedEmbed::Link { url: url.clone(), title: title.clone() }),
    }
}

/// Renders `blocks` with every embed resolved for `actor`.
async fn render_version_blocks(db: &mut PgConnection, actor: &Actor, blocks: &[VersionBlock]) -> Result<Vec<RenderedBlockView>> {
    let mut out = Vec::with_capacity(blocks.len());
    for b in blocks {
        let embed = match (&b.kind, &b.embed) {
            (BlockKind::Embed, Some(target)) => Some(resolve_one_embed(db, actor, target).await?),
            _ => None,
        };
        out.push(RenderedBlockView {
            id: b.id,
            kind: b.kind,
            text: b.text.clone(),
            checked: b.checked,
            language: b.language.clone(),
            embed,
        });
    }
    Ok(out)
}

/// Builds a full [`CanvasView`] for `row`, resolving embeds for `actor` and attaching shares only
/// for standalone canvas owners.
async fn build_view(db: &mut PgConnection, actor: &Actor, row: &CanvasRow, access_level: CanvasAccess) -> Result<CanvasView> {
    let state = CanvasState::from_snapshot(&row.state_json.0);
    let version_blocks = state.to_version_blocks();
    let blocks = render_version_blocks(db, actor, &version_blocks).await?;
    let shares = if row.channel_id.is_none() && access_level.can_manage() { load_shares(db, row.id).await? } else { Vec::new() };
    Ok(CanvasView { canvas: CanvasSummary::from(row), access: access_level, snapshot: row.state_json.0.clone(), blocks, shares })
}

/// Builds an initial [`CanvasState`] from user-supplied [`NewBlock`] items, validating every limit.
fn build_initial_state(blocks: &[NewBlock], replica: Uuid) -> Result<CanvasState> {
    if blocks.len() > MAX_BLOCKS {
        return Err(ApiError::invalid(format!("A canvas can hold up to {MAX_BLOCKS} blocks.")).into());
    }
    let mut state = CanvasState::new();
    let mut clock: u64 = 1;
    let mut prev_pos: Option<PositionKey> = None;
    let mut total_chars = 0usize;

    for block in blocks {
        if block.text.contains('\0') {
            return Err(ApiError::invalid("Canvas text can't contain null bytes.").into());
        }
        let len = block.text.chars().count();
        if len > MAX_BLOCK_TEXT {
            return Err(ApiError::invalid(format!("A block can hold up to {MAX_BLOCK_TEXT} characters.")).into());
        }
        total_chars = total_chars.saturating_add(len);
        if total_chars > MAX_CANVAS_CHARS {
            return Err(ApiError::invalid(format!("A canvas can hold up to {MAX_CANVAS_CHARS} characters.")).into());
        }
        let language = match &block.language {
            Some(raw) if !raw.trim().is_empty() => Some(check_language(raw)?.to_owned()),
            _ => None,
        };
        if let Some(target) = &block.embed {
            check_embed_target(target)?;
        }
        let stamp = Stamp::new(clock, replica);
        clock = clock.saturating_add(1);
        let pos =
            PositionKey::between(prev_pos.as_ref(), None, stamp).ok_or_else(|| ApiError::invalid("Too many blocks to place in order."))?;
        let id = CanvasBlockId::new();
        state.apply_op(&CanvasOp::CreateBlock {
            block: id,
            kind: block.kind,
            position: pos.clone(),
            stamp,
            checked: block.checked,
            language,
            embed: block.embed.clone(),
        });
        if !block.text.is_empty() {
            let start = CharId::new(clock, replica);
            clock = clock.saturating_add(len as u64);
            state.apply_op(&CanvasOp::InsertText { block: id, start, origin: None, text: block.text.clone() });
        }
        prev_pos = Some(pos);
    }
    Ok(state)
}

/// Public channels also grant access to regular members who have not joined.
async fn log_channel(change: &mut Change, ch: ChannelId, event: &Event) -> Result<()> {
    let kind: Option<ChannelKind> =
        sqlx::query_scalar("select kind from channels where id = $1").bind(ch).fetch_optional(change.db()).await?;
    if kind == Some(ChannelKind::Public) {
        change.log(Audience::Regulars, event).await?;
        let has_guests: bool = sqlx::query_scalar(
            "select exists(select from channel_members cm join members m on m.id = cm.member_id
                  where cm.channel_id = $1 and m.role = 'guest')",
        )
        .bind(ch)
        .fetch_one(change.db())
        .await?;
        if has_guests {
            change.log(Audience::Channel(ch), event).await?;
        }
    } else {
        change.log(Audience::Channel(ch), event).await?;
    }
    Ok(())
}

/// Logs `event` to every audience that currently has visibility of `canvas`.
async fn log_canvas_event(
    change: &mut Change,
    canvas_id: CanvasId,
    channel_id: Option<ChannelId>,
    owner_id: MemberId,
    event: &Event,
) -> Result<()> {
    if let Some(ch) = channel_id {
        return log_channel(change, ch, event).await;
    }

    change.log(Audience::Member(owner_id), event).await?;
    let members: Vec<MemberId> = sqlx::query_scalar("select member_id from canvas_member_shares where canvas_id = $1 order by member_id")
        .bind(canvas_id)
        .fetch_all(change.db())
        .await?;
    for member in members {
        if member != owner_id {
            change.log(Audience::Member(member), event).await?;
        }
    }
    let channels: Vec<ChannelId> =
        sqlx::query_scalar("select channel_id from canvas_channel_shares where canvas_id = $1 order by channel_id")
            .bind(canvas_id)
            .fetch_all(change.db())
            .await?;
    for ch in channels {
        log_channel(change, ch, event).await?;
    }
    Ok(())
}

/// Parameters for recording one snapshot row in `canvas_versions`.
struct NewVersion<'a> {
    /// Owning canvas ID.
    canvas_id: CanvasId,
    /// Per-canvas operation sequence captured in this snapshot.
    seq: CanvasSeq,
    /// Canvas title at this snapshot.
    title: &'a str,
    /// Ordered live blocks captured in this snapshot.
    blocks: &'a [VersionBlock],
    /// Member credited as author of this version.
    author: MemberId,
    /// Optional human-readable label.
    label: &'a str,
    /// Timestamp recorded on the version row.
    now: Timestamp,
}

/// Inserts a version row and prunes older versions past [`MAX_VERSIONS_PER_CANVAS`].
async fn insert_version(db: &mut PgConnection, version: NewVersion<'_>) -> Result<CanvasVersionSummary> {
    let now_sql = jiff_sqlx::Timestamp::from(pg_timestamp(version.now)?);
    let id = CanvasVersionId::new();
    let row: VersionSummaryRow = sqlx::query_as(
        "insert into canvas_versions (id, canvas_id, seq, title, blocks_json, author_id, label, created_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8)
         returning id, canvas_id, seq, title, author_id, label, created_at",
    )
    .bind(id)
    .bind(version.canvas_id)
    .bind(version.seq)
    .bind(version.title)
    .bind(Json(version.blocks))
    .bind(version.author)
    .bind(version.label)
    .bind(now_sql)
    .fetch_one(&mut *db)
    .await?;

    // Keep at most `MAX_VERSIONS_PER_CANVAS` newest versions so history storage stays bounded.
    sqlx::query(
        "delete from canvas_versions
          where canvas_id = $1
            and id in (
                select id from canvas_versions
                 where canvas_id = $1
                 order by id desc
                 offset $2
            )",
    )
    .bind(version.canvas_id)
    .bind(MAX_VERSIONS_PER_CANVAS as i64)
    .execute(db)
    .await?;

    Ok(row.into())
}

/// Handles `canvases.create`, creating a channel's main canvas or a private standalone canvas.
async fn create(app: App, actor: Actor, req: Create) -> Result<CanvasView> {
    let title = check_title(&req.title)?;
    let state = build_initial_state(&req.blocks, actor.member.0)?;
    let snapshot = state.to_snapshot();
    let plain_text = state.plain_search_text();
    let initial_blocks = state.to_version_blocks();

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    if let Some(channel_id) = req.channel {
        writable(change.db(), &actor, channel_id).await?;
    }

    let id = CanvasId::new();
    let inserted: std::result::Result<CanvasRow, sqlx::Error> = sqlx::query_as(
        "insert into canvases (id, workspace_id, channel_id, owner_id, title, seq, compacted_seq, min_replay_seq,
                               state_json, plain_text, last_version_seq, last_version_at, created_at, updated_at, updated_by)
         values ($1, $2, $3, $4, $5, 0, 0, 0, $6, $7, 0, $8, $8, $8, $4)
         returning id, channel_id, owner_id, title, seq, compacted_seq, min_replay_seq,
                   state_json, last_version_seq, last_version_at, created_at, updated_at, updated_by",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(req.channel)
    .bind(actor.member)
    .bind(title)
    .bind(Json(&snapshot))
    .bind(&plain_text)
    .bind(now_sql)
    .fetch_one(change.db())
    .await;

    let row = match inserted {
        Ok(row) => row,
        Err(error) if is_duplicate(&error, "canvases_channel_active") => {
            return Err(ApiError::conflict("That channel already has a main canvas.").into());
        }
        Err(error) => return Err(error.into()),
    };

    update_files(change.db(), &actor, id, None, &state).await?;
    insert_version(
        change.db(),
        NewVersion { canvas_id: id, seq: CanvasSeq::ZERO, title, blocks: &initial_blocks, author: actor.member, label: "", now },
    )
    .await?;
    let summary = CanvasSummary::from(&row);
    log_canvas_event(&mut change, id, row.channel_id, row.owner_id, &Event::CanvasUpdated { canvas: summary }).await?;
    let view = build_view(change.db(), &actor, &row, CanvasAccess::Manage).await?;
    change.commit().await?;
    Ok(view)
}

/// Handles `canvases.get`, loading one canvas with reader-resolved embeds in a repeatable-read snapshot.
async fn get_canvas(app: App, actor: Actor, req: Get) -> Result<CanvasView> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let (row, access_level) = load_access(&mut tx, &actor, req.canvas, false).await?;
    let view = build_view(&mut tx, &actor, &row, access_level).await?;
    tx.commit().await?;
    Ok(view)
}

/// Handles `canvases.getForChannel`, returning a channel's main canvas or `None` if it has none yet.
async fn get_for_channel(app: App, actor: Actor, req: GetForChannel) -> Result<Option<CanvasView>> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let Access { channel, joined } = access(&mut tx, &actor, req.channel).await?;
    let row: Option<CanvasRow> = sqlx::query_as(
        "select id, channel_id, owner_id, title, seq, compacted_seq, min_replay_seq,
                state_json, last_version_seq, last_version_at, created_at, updated_at, updated_by
           from canvases
          where workspace_id = $1 and channel_id = $2 and deleted_at is null",
    )
    .bind(actor.workspace)
    .bind(channel.id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        tx.commit().await?;
        return Ok(None);
    };
    let access_level = if joined && !channel.archived {
        if row.owner_id == actor.member || actor.role >= Role::Admin { CanvasAccess::Manage } else { CanvasAccess::Edit }
    } else {
        CanvasAccess::View
    };
    let view = build_view(&mut tx, &actor, &row, access_level).await?;
    tx.commit().await?;
    Ok(Some(view))
}

/// Keyset cursor for `canvases.list` (`(updated_at_micros, id)`).
#[derive(Clone, Copy, Debug)]
struct ListCursor {
    /// Microseconds since Unix epoch of `updated_at`.
    updated_micros: i64,
    /// Canvas ID breaking equal-timestamp ties.
    id: CanvasId,
}

impl ListCursor {
    /// Encodes this cursor as URL-safe base64.
    fn encode(self) -> String {
        URL_SAFE_NO_PAD.encode(format!("c:{}:{}", self.updated_micros, self.id).as_bytes())
    }

    /// Decodes a cursor token from [`List::after`].
    fn decode(encoded: &str) -> Result<Self> {
        let bad = || Error::from(ApiError::invalid("That page cursor isn't valid."));
        if encoded.len() > MAX_CURSOR_BYTES {
            return Err(bad());
        }
        let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| bad())?;
        let raw = String::from_utf8(bytes).map_err(|_| bad())?;
        let rest = raw.strip_prefix("c:").ok_or_else(bad)?;
        let (micros_str, id_str) = rest.split_once(':').ok_or_else(bad)?;
        let updated_micros = micros_str.parse::<i64>().map_err(|_| bad())?;
        let id = id_str.parse::<CanvasId>().map_err(|_| bad())?;
        Ok(Self { updated_micros, id })
    }
}

/// Handles `canvases.list`, paging every canvas the caller may see by `(updated_at desc, id desc)`.
async fn list(app: App, actor: Actor, req: List) -> Result<ListOutput> {
    let cursor = req.after.as_deref().map(ListCursor::decode).transpose()?;
    let limit = usize::from(req.limit.unwrap_or(DEFAULT_LIST_PAGE).clamp(1, MAX_LIST_PAGE));

    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    if let Some(channel_id) = req.channel {
        access(&mut tx, &actor, channel_id).await?;
    }

    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "select c.id, c.channel_id, c.owner_id, c.title, c.seq, c.created_at, c.updated_at, c.updated_by
           from canvases c where ",
    );
    push_readable_canvas(&mut qb, &actor, "c");
    if req.standalone_only {
        qb.push(" and c.channel_id is null");
    }
    if let Some(channel_id) = req.channel {
        qb.push(" and (c.channel_id = ")
            .push_bind(channel_id)
            .push(" or exists (select 1 from canvas_channel_shares ccs where ccs.canvas_id = c.id and ccs.channel_id = ")
            .push_bind(channel_id)
            .push("))");
    }
    if let Some(cur) = cursor {
        let ts = Timestamp::from_microsecond(cur.updated_micros).map_err(|_| ApiError::invalid("That page cursor isn't valid."))?;
        qb.push(" and (c.updated_at, c.id) < (").push_bind(jiff_sqlx::Timestamp::from(ts)).push(", ").push_bind(cur.id).push(")");
    }
    let fetch = i64::try_from(limit + 1).unwrap_or(i64::from(MAX_LIST_PAGE) + 1);
    qb.push(" order by c.updated_at desc, c.id desc limit ").push_bind(fetch);

    let mut rows: Vec<CanvasSummaryRow> = qb.build_query_as().fetch_all(&mut *tx).await?;
    tx.commit().await?;

    let more = rows.len() > limit;
    rows.truncate(limit);
    let next = rows
        .last()
        .filter(|_| more)
        .map(|last| ListCursor { updated_micros: last.updated_at.to_jiff().as_microsecond(), id: last.id }.encode());
    let canvases = rows.into_iter().map(Into::into).collect();
    Ok(ListOutput { canvases, next })
}

/// Handles `canvases.rename`, updating a canvas's title inside a workspace [`Change`].
async fn rename(app: App, actor: Actor, req: Rename) -> Result<CanvasSummary> {
    let title = check_title(&req.title)?;
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let (row, access_level) = load_access(change.db(), &actor, req.canvas, true).await?;
    require_edit(access_level, row.channel_id)?;
    if row.title == title {
        return Ok(CanvasSummary::from(&row));
    }
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let updated: CanvasSummaryRow = sqlx::query_as(
        "update canvases set title = $2, updated_at = $3, updated_by = $4 where id = $1
         returning id, channel_id, owner_id, title, seq, created_at, updated_at, updated_by",
    )
    .bind(row.id)
    .bind(title)
    .bind(now_sql)
    .bind(actor.member)
    .fetch_one(change.db())
    .await?;
    let summary: CanvasSummary = updated.into();
    log_canvas_event(&mut change, row.id, row.channel_id, row.owner_id, &Event::CanvasUpdated { canvas: summary.clone() }).await?;
    change.commit().await?;
    Ok(summary)
}

/// Handles `canvases.duplicate`, making a private standalone copy of a readable canvas.
///
/// Embeds that the duplicating caller cannot read are omitted so private target IDs never copy.
async fn duplicate(app: App, actor: Actor, req: Duplicate) -> Result<CanvasView> {
    let custom_title = req.title.as_deref().map(check_title).transpose()?;
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let (source, _access) = load_access(change.db(), &actor, req.canvas, false).await?;
    let source_state = CanvasState::from_snapshot(&source.state_json.0);
    let source_blocks = source_state.to_version_blocks();

    let mut copied_blocks = Vec::with_capacity(source_blocks.len());
    for b in source_blocks {
        let embed = match (&b.kind, &b.embed) {
            (BlockKind::Embed, Some(target)) => {
                // Only preserve embeds this caller may read; drop hidden references cleanly.
                let resolved = resolve_one_embed(change.db(), &actor, target).await?;
                if matches!(resolved, ResolvedEmbed::Hidden { .. }) { None } else { Some(target.clone()) }
            }
            _ => None,
        };
        if b.kind == BlockKind::Embed && embed.is_none() {
            continue;
        }
        copied_blocks.push(NewBlock { kind: b.kind, text: b.text, checked: b.checked, language: b.language, embed });
    }

    let title = match custom_title {
        Some(t) => t.to_owned(),
        None if source.title.is_empty() => "Untitled copy".to_owned(),
        None => {
            let mut candidate = format!("Copy of {}", source.title);
            if candidate.chars().count() > MAX_TITLE {
                candidate = candidate.chars().take(MAX_TITLE).collect();
            }
            candidate
        }
    };

    let copy_state = build_initial_state(&copied_blocks, actor.member.0)?;
    let snapshot = copy_state.to_snapshot();
    let plain_text = copy_state.plain_search_text();
    let version_blocks = copy_state.to_version_blocks();
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let id = CanvasId::new();

    let row: CanvasRow = sqlx::query_as(
        "insert into canvases (id, workspace_id, channel_id, owner_id, title, seq, compacted_seq, min_replay_seq,
                               state_json, plain_text, last_version_seq, last_version_at, created_at, updated_at, updated_by)
         values ($1, $2, null, $3, $4, 0, 0, 0, $5, $6, 0, $7, $7, $7, $3)
         returning id, channel_id, owner_id, title, seq, compacted_seq, min_replay_seq,
                   state_json, last_version_seq, last_version_at, created_at, updated_at, updated_by",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(&title)
    .bind(Json(&snapshot))
    .bind(&plain_text)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    update_files(change.db(), &actor, id, None, &copy_state).await?;
    insert_version(
        change.db(),
        NewVersion { canvas_id: id, seq: CanvasSeq::ZERO, title: &title, blocks: &version_blocks, author: actor.member, label: "", now },
    )
    .await?;
    let summary = CanvasSummary::from(&row);
    change.log(Audience::Member(actor.member), &Event::CanvasUpdated { canvas: summary }).await?;
    let view = build_view(change.db(), &actor, &row, CanvasAccess::Manage).await?;
    change.commit().await?;
    Ok(view)
}

/// Handles `canvases.share`, granting, updating, or revoking access on a standalone canvas.
async fn share(app: App, actor: Actor, req: Share) -> Result<ShareOutput> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let (row, access_level) = load_access(change.db(), &actor, req.canvas, true).await?;
    if row.channel_id.is_some() {
        return Err(ApiError::invalid("Channel canvases follow their channel's access and can't be shared separately.").into());
    }
    require_manage(access_level, None)?;

    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let summary = CanvasSummary::from(&row);

    match (req.target, req.access) {
        (ShareTarget::Member { member }, Some(level)) => {
            if member == row.owner_id {
                return Err(ApiError::invalid("The owner already has full access to this canvas.").into());
            }
            if !members::all_visible(change.db(), &actor, &[member]).await? {
                return Err(ApiError::not_found("That person isn't an active member of this workspace.").into());
            }
            let is_bot: bool = sqlx::query_scalar("select is_bot from members where id = $1").bind(member).fetch_one(change.db()).await?;
            if is_bot {
                return Err(ApiError::invalid("Canvases can't be shared with bots.").into());
            }
            let exists: bool =
                sqlx::query_scalar("select exists(select from canvas_member_shares where canvas_id = $1 and member_id = $2)")
                    .bind(row.id)
                    .bind(member)
                    .fetch_one(change.db())
                    .await?;
            if !exists {
                check_share_limit(change.db(), row.id).await?;
            }
            sqlx::query(
                "insert into canvas_member_shares (canvas_id, member_id, access, shared_by, created_at, updated_at)
                 values ($1, $2, $3, $4, $5, $5)
                 on conflict (canvas_id, member_id) do update
                    set access = excluded.access, shared_by = excluded.shared_by, updated_at = excluded.updated_at",
            )
            .bind(row.id)
            .bind(member)
            .bind(level)
            .bind(actor.member)
            .bind(now_sql)
            .execute(change.db())
            .await?;
            change.log(Audience::Member(member), &Event::CanvasUpdated { canvas: summary }).await?;
        }
        (ShareTarget::Member { member }, None) => {
            let deleted = sqlx::query("delete from canvas_member_shares where canvas_id = $1 and member_id = $2")
                .bind(row.id)
                .bind(member)
                .execute(change.db())
                .await?;
            if deleted.rows_affected() > 0 {
                change.log(Audience::Member(member), &Event::CanvasAccessChanged { canvas: row.id }).await?;
            }
        }
        (ShareTarget::Channel { channel }, Some(level)) => {
            access(change.db(), &actor, channel).await?;
            let exists: bool =
                sqlx::query_scalar("select exists(select from canvas_channel_shares where canvas_id = $1 and channel_id = $2)")
                    .bind(row.id)
                    .bind(channel)
                    .fetch_one(change.db())
                    .await?;
            if !exists {
                check_share_limit(change.db(), row.id).await?;
            }
            sqlx::query(
                "insert into canvas_channel_shares (canvas_id, channel_id, access, shared_by, created_at, updated_at)
                 values ($1, $2, $3, $4, $5, $5)
                 on conflict (canvas_id, channel_id) do update
                    set access = excluded.access, shared_by = excluded.shared_by, updated_at = excluded.updated_at",
            )
            .bind(row.id)
            .bind(channel)
            .bind(level)
            .bind(actor.member)
            .bind(now_sql)
            .execute(change.db())
            .await?;
            log_channel(&mut change, channel, &Event::CanvasUpdated { canvas: summary }).await?;
        }
        (ShareTarget::Channel { channel }, None) => {
            let deleted = sqlx::query("delete from canvas_channel_shares where canvas_id = $1 and channel_id = $2")
                .bind(row.id)
                .bind(channel)
                .execute(change.db())
                .await?;
            if deleted.rows_affected() > 0 {
                log_channel(&mut change, channel, &Event::CanvasAccessChanged { canvas: row.id }).await?;
            }
        }
    }

    let shares = load_shares(change.db(), row.id).await?;
    change.commit().await?;
    app.bus.publish(Notice::CanvasAccessChanged { workspace: actor.workspace, canvas: row.id }).await;
    Ok(ShareOutput { shares })
}

/// Enforces [`MAX_SHARES`] combined across member and channel shares on `canvas_id`.
async fn check_share_limit(db: &mut PgConnection, canvas_id: CanvasId) -> Result<()> {
    let total: i64 = sqlx::query_scalar(
        "select (select count(*) from canvas_member_shares where canvas_id = $1)
              + (select count(*) from canvas_channel_shares where canvas_id = $1)",
    )
    .bind(canvas_id)
    .fetch_one(db)
    .await?;
    if total >= MAX_SHARES as i64 {
        return Err(ApiError::invalid(format!("A canvas can be shared with up to {MAX_SHARES} people and channels.")).into());
    }
    Ok(())
}

/// Handles `canvases.delete`, soft-deleting the canvas and disconnecting open live sessions.
async fn delete(app: App, actor: Actor, req: Delete) -> Result<Empty> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let (row, access_level) = load_access(change.db(), &actor, req.canvas, true).await?;
    require_manage(access_level, row.channel_id)?;

    let now_sql = jiff_sqlx::Timestamp::from(pg_timestamp(app.now())?);
    sqlx::query("update canvases set deleted_at = $2, updated_at = $2, updated_by = $3 where id = $1")
        .bind(row.id)
        .bind(now_sql)
        .bind(actor.member)
        .execute(change.db())
        .await?;

    sqlx::query("delete from canvas_files where canvas_id=$1").bind(row.id).execute(change.db()).await?;
    log_canvas_event(&mut change, row.id, row.channel_id, row.owner_id, &Event::CanvasDeleted { canvas: row.id }).await?;
    change.commit().await?;
    app.bus.publish(Notice::CanvasAccessChanged { workspace: actor.workspace, canvas: row.id }).await;
    Ok(Empty {})
}

/// Folds the log for edits and restores. Returns the last fold and the oldest replayable sequence.
async fn fold_log(
    db: &mut PgConnection,
    row: &CanvasRow,
    seq: CanvasSeq,
    state: &mut CanvasState,
    limits: (usize, usize),
) -> Result<(CanvasSeq, CanvasSeq)> {
    let cleaned = state.compact_tombstones_if_needed(limits.0, limits.1);
    state.check_bounds()?;
    if cleaned {
        // Keep a marker even when no newer edit follows. An empty batch cannot come from a client.
        sqlx::query("update canvas_ops set ops_json = '[]'::jsonb where canvas_id=$1 and seq=$2")
            .bind(row.id)
            .bind(seq)
            .execute(&mut *db)
            .await?;
        sqlx::query("delete from canvas_ops where canvas_id=$1 and seq<$2").bind(row.id).bind(seq).execute(db).await?;
        return Ok((seq, seq));
    }
    if seq.0 - row.compacted_seq.0 >= COMPACT_AFTER_OPS {
        let cutoff = CanvasSeq(seq.0 - KEEP_TAIL_OPS);
        sqlx::query("delete from canvas_ops where canvas_id=$1 and seq<=$2").bind(row.id).bind(cutoff).execute(db).await?;
        return Ok((seq, cutoff.max(row.min_replay_seq)));
    }
    Ok((row.compacted_seq, row.min_replay_seq))
}

/// Applies an idempotent batch of CRDT operations under a per-canvas row lock (no workspace lock,
/// no workspace event log write). Shared by HTTP `canvases.apply` and WebSocket `Apply` frames.
///
/// # Errors
///
/// Returns `NotFound` for missing access, `Forbidden` for viewers and `Invalid` for excessive edits.
/// A missing dependency returns `Conflict` so the client can reload.
pub(crate) async fn apply_batch(app: &App, actor: Actor, canvas_id: CanvasId, op_id: Uuid, ops: Vec<CanvasOp>) -> Result<ApplyOutput> {
    let mut tx = app.begin_db().await?;
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let actor = actor.refresh(&mut tx, now).await?;
    let (row, access_level) = load_access(&mut tx, &actor, canvas_id, true).await?;
    require_edit(access_level, row.channel_id)?;

    // Idempotent retry check: if `op_id` already committed, return its assigned sequence at once.
    let already: Option<CanvasSeq> = sqlx::query_scalar("select seq from canvas_receipts where canvas_id = $1 and op_id = $2")
        .bind(canvas_id)
        .bind(op_id)
        .fetch_optional(&mut *tx)
        .await?;
    if let Some(seq) = already {
        tx.commit().await?;
        return Ok(ApplyOutput { seq, compacted: false, replayed: true });
    }

    let mut state = CanvasState::from_snapshot(&row.state_json.0);
    let changed = state.apply_validated_batch(&ops)?;
    let next_seq = CanvasSeq(row.seq.0 + i64::from(changed));
    // Even an edit that lost a register comparison must stay a no-op on a later retry.
    sqlx::query("insert into canvas_receipts (canvas_id,op_id,seq) values ($1,$2,$3)")
        .bind(canvas_id)
        .bind(op_id)
        .bind(next_seq)
        .execute(&mut *tx)
        .await?;
    if !changed {
        tx.commit().await?;
        return Ok(ApplyOutput { seq: row.seq, compacted: false, replayed: false });
    }

    sqlx::query(
        "insert into canvas_ops (canvas_id, seq, op_id, author_id, ops_json, created_at)
         values ($1, $2, $3, $4, $5, $6)",
    )
    .bind(canvas_id)
    .bind(next_seq)
    .bind(op_id)
    .bind(actor.member)
    .bind(Json(&ops))
    .bind(now_sql)
    .execute(&mut *tx)
    .await?;

    let (compacted_seq, min_replay_seq) = fold_log(&mut tx, &row, next_seq, &mut state, app.canvas_cleanup).await?;
    let compacted = compacted_seq != row.compacted_seq;
    update_files(&mut tx, &actor, canvas_id, Some(&row.state_json.0), &state).await?;

    let mut last_version_seq = row.last_version_seq;
    let mut last_version_at = row.last_version_at;
    let should_snapshot = match row.last_version_at {
        None => true,
        Some(prev) => {
            let elapsed = now.duration_since(prev.to_jiff());
            elapsed >= AUTO_VERSION_INTERVAL
                || (next_seq.0 - row.last_version_seq.0) >= AUTO_VERSION_OPS
                || (row.updated_by != actor.member && elapsed >= AUTO_VERSION_AUTHOR_GAP)
        }
    };
    if should_snapshot {
        let version_blocks = state.to_version_blocks();
        insert_version(
            &mut tx,
            NewVersion { canvas_id, seq: next_seq, title: &row.title, blocks: &version_blocks, author: actor.member, label: "", now },
        )
        .await?;
        last_version_seq = next_seq;
        last_version_at = Some(now_sql);
    }

    let snapshot = state.to_snapshot();
    let plain_text = state.plain_search_text();
    sqlx::query(
        "update canvases
            set seq = $2,
                compacted_seq = $3,
                min_replay_seq = $4,
                state_json = $5,
                plain_text = $6,
                last_version_seq = $7,
                last_version_at = $8,
                updated_at = $9,
                updated_by = $10
          where id = $1",
    )
    .bind(canvas_id)
    .bind(next_seq)
    .bind(compacted_seq)
    .bind(min_replay_seq)
    .bind(Json(&snapshot))
    .bind(&plain_text)
    .bind(last_version_seq)
    .bind(last_version_at)
    .bind(now_sql)
    .bind(actor.member)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    app.bus.publish(Notice::CanvasGrew { workspace: actor.workspace, canvas: canvas_id }).await;
    Ok(ApplyOutput { seq: next_seq, compacted, replayed: false })
}

/// Handles `canvases.apply`.
async fn apply(app: App, actor: Actor, req: Apply) -> Result<ApplyOutput> {
    apply_batch(&app, actor, req.canvas, req.op_id, req.ops).await
}

/// Handles `canvases.sync`, returning missed operations since `req.since` or a full reload snapshot.
async fn sync(app: App, actor: Actor, req: Sync) -> Result<SyncOutput> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let (row, _access) = load_access(&mut tx, &actor, req.canvas, false).await?;

    let behind_compaction = req.since < row.min_replay_seq;
    let ahead_of_server = req.since > row.seq;
    let too_many = row.seq.0.saturating_sub(req.since.0) > MAX_OP_REPLAY;

    if behind_compaction || ahead_of_server || too_many {
        let state = CanvasState::from_snapshot(&row.state_json.0);
        let version_blocks = state.to_version_blocks();
        let blocks = render_version_blocks(&mut tx, &actor, &version_blocks).await?;
        tx.commit().await?;
        return Ok(SyncOutput::Reload { seq: row.seq, snapshot: row.state_json.0, blocks });
    }

    let op_rows: Vec<CanvasOpRow> = sqlx::query_as(
        "select seq, op_id, author_id, ops_json, created_at
           from canvas_ops
          where canvas_id = $1 and seq > $2 and seq <= $3
          order by seq",
    )
    .bind(row.id)
    .bind(req.since)
    .bind(row.seq)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let expected = usize::try_from(row.seq.0.saturating_sub(req.since.0)).unwrap_or(usize::MAX);
    if op_rows.len() != expected {
        // A gap means older rows were compacted; reload cleanly.
        let mut tx = app.snapshot().await?;
        let actor = actor.refresh(&mut tx, app.now()).await?;
        let (row, _access) = load_access(&mut tx, &actor, req.canvas, false).await?;
        let state = CanvasState::from_snapshot(&row.state_json.0);
        let blocks = render_version_blocks(&mut tx, &actor, &state.to_version_blocks()).await?;
        tx.commit().await?;
        return Ok(SyncOutput::Reload { seq: row.seq, snapshot: row.state_json.0, blocks });
    }

    let ops = op_rows.into_iter().map(Into::into).collect();
    Ok(SyncOutput::Ops { seq: row.seq, ops })
}

/// Handles `canvases.resolveEmbeds`, resolving embed targets for the calling reader.
async fn resolve_embeds_rpc(app: App, actor: Actor, req: ResolveEmbeds) -> Result<ResolveEmbedsOutput> {
    if req.targets.len() > MAX_BLOCKS {
        return Err(ApiError::invalid(format!("You can resolve up to {MAX_BLOCKS} embeds at once.")).into());
    }
    for target in &req.targets {
        check_embed_target(target)?;
    }
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let (_row, _access) = load_access(&mut tx, &actor, req.canvas, false).await?;
    let mut embeds = Vec::with_capacity(req.targets.len());
    for target in &req.targets {
        embeds.push(resolve_one_embed(&mut tx, &actor, target).await?);
    }
    tx.commit().await?;
    Ok(ResolveEmbedsOutput { embeds })
}

/// Handles `canvases.versions`, listing saved history versions newest first.
async fn versions(app: App, actor: Actor, req: Versions) -> Result<VersionsOutput> {
    let limit = usize::from(req.limit.unwrap_or(DEFAULT_VERSIONS_PAGE).clamp(1, MAX_VERSIONS_PAGE));
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let (row, _access) = load_access(&mut tx, &actor, req.canvas, false).await?;

    let mut rows: Vec<VersionSummaryRow> = sqlx::query_as(
        "select id, canvas_id, seq, title, author_id, label, created_at
           from canvas_versions
          where canvas_id = $1 and ($2::uuid is null or id < $2)
          order by id desc
          limit $3",
    )
    .bind(row.id)
    .bind(req.after)
    .bind(i64::try_from(limit + 1).unwrap_or(i64::from(MAX_VERSIONS_PAGE) + 1))
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let more = rows.len() > limit;
    rows.truncate(limit);
    let next = rows.last().filter(|_| more).map(|r| r.id);
    Ok(VersionsOutput { versions: rows.into_iter().map(Into::into).collect(), next })
}

/// Handles `canvases.getVersion`, reading one saved history snapshot with reader-resolved embeds.
async fn get_version(app: App, actor: Actor, req: GetVersion) -> Result<CanvasVersionView> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let (row, _access) = load_access(&mut tx, &actor, req.canvas, false).await?;

    let found: Option<VersionFullRow> = sqlx::query_as(
        "select id, canvas_id, seq, title, author_id, label, created_at, blocks_json
           from canvas_versions
          where id = $1 and canvas_id = $2",
    )
    .bind(req.version)
    .bind(row.id)
    .fetch_optional(&mut *tx)
    .await?;
    let found = found.ok_or_else(|| ApiError::not_found("That canvas version doesn't exist."))?;
    let blocks = render_version_blocks(&mut tx, &actor, &found.blocks_json.0).await?;
    tx.commit().await?;
    Ok(CanvasVersionView { version: found.summary.into(), blocks })
}

/// Handles `canvases.saveVersion`, recording a manual checkpoint under the per-canvas row lock.
async fn save_version(app: App, actor: Actor, req: SaveVersion) -> Result<CanvasVersionSummary> {
    let label = check_version_label(&req.label)?;
    let mut tx = app.begin_db().await?;
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let actor = actor.refresh(&mut tx, now).await?;
    let (row, access_level) = load_access(&mut tx, &actor, req.canvas, true).await?;
    require_edit(access_level, row.channel_id)?;

    let state = CanvasState::from_snapshot(&row.state_json.0);
    let blocks = state.to_version_blocks();
    let summary = insert_version(
        &mut tx,
        NewVersion { canvas_id: row.id, seq: row.seq, title: &row.title, blocks: &blocks, author: actor.member, label, now },
    )
    .await?;
    sqlx::query("update canvases set last_version_seq = $2, last_version_at = $3 where id = $1")
        .bind(row.id)
        .bind(row.seq)
        .bind(now_sql)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(summary)
}

/// Handles `canvases.restoreVersion`, applying CRDT ops to restore an earlier version as a new
/// version so nothing before or after the restore is ever lost.
async fn restore_version(app: App, actor: Actor, req: RestoreVersion) -> Result<RestoreVersionOutput> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let (row, access_level) = load_access(change.db(), &actor, req.canvas, true).await?;
    require_edit(access_level, row.channel_id)?;

    let target: Option<VersionFullRow> = sqlx::query_as(
        "select id, canvas_id, seq, title, author_id, label, created_at, blocks_json
           from canvas_versions
          where id = $1 and canvas_id = $2",
    )
    .bind(req.version)
    .bind(row.id)
    .fetch_optional(change.db())
    .await?;
    let target = target.ok_or_else(|| ApiError::not_found("That canvas version doesn't exist."))?;

    let mut state = CanvasState::from_snapshot(&row.state_json.0);

    // Save a pre-restore checkpoint whenever live edits exist past the last saved version so
    // nothing is ever lost by restoring.
    if row.seq > row.last_version_seq {
        let before_blocks = state.to_version_blocks();
        insert_version(
            change.db(),
            NewVersion {
                canvas_id: row.id,
                seq: row.seq,
                title: &row.title,
                blocks: &before_blocks,
                author: row.updated_by,
                label: "Before restore",
                now,
            },
        )
        .await?;
    }

    let restore_ops = state.diff_to_restore(&target.blocks_json.0, actor.member.0);
    let mut next_seq = row.seq;
    // Chunk restore ops to `MAX_OPS_PER_BATCH` so every broadcast frame stays bounded in size.
    for chunk in restore_ops.chunks(MAX_OPS_PER_BATCH) {
        if state.apply_ops(chunk) {
            next_seq = CanvasSeq(next_seq.0 + 1);
            sqlx::query(
                "insert into canvas_ops (canvas_id, seq, op_id, author_id, ops_json, created_at)
                 values ($1, $2, $3, $4, $5, $6)",
            )
            .bind(row.id)
            .bind(next_seq)
            .bind(Uuid::now_v7())
            .bind(actor.member)
            .bind(Json(chunk))
            .bind(now_sql)
            .execute(change.db())
            .await?;
        }
    }
    let (compacted_seq, min_replay_seq) = fold_log(change.db(), &row, next_seq, &mut state, app.canvas_cleanup).await?;
    update_files(change.db(), &actor, row.id, None, &state).await?;

    let restored_blocks = state.to_version_blocks();
    let new_title = target.summary.title.clone();
    let version = insert_version(
        change.db(),
        NewVersion {
            canvas_id: row.id,
            seq: next_seq,
            title: &new_title,
            blocks: &restored_blocks,
            author: actor.member,
            label: "Restored",
            now,
        },
    )
    .await?;

    let snapshot = state.to_snapshot();
    let plain_text = state.plain_search_text();
    let updated: CanvasRow = sqlx::query_as(
        "update canvases
            set title = $2,
                seq = $3,
                state_json = $4,
                plain_text = $5,
                last_version_seq = $3,
                last_version_at = $6,
                updated_at = $6,
                updated_by = $7, compacted_seq=$8, min_replay_seq=$9
          where id = $1
         returning id, channel_id, owner_id, title, seq, compacted_seq, min_replay_seq,
                   state_json, last_version_seq, last_version_at, created_at, updated_at, updated_by",
    )
    .bind(row.id)
    .bind(&new_title)
    .bind(next_seq)
    .bind(Json(&snapshot))
    .bind(&plain_text)
    .bind(now_sql)
    .bind(actor.member)
    .bind(compacted_seq)
    .bind(min_replay_seq)
    .fetch_one(change.db())
    .await?;

    let view = build_view(change.db(), &actor, &updated, access_level).await?;
    log_canvas_event(&mut change, row.id, row.channel_id, row.owner_id, &Event::CanvasUpdated { canvas: view.canvas.clone() }).await?;
    change.commit().await?;
    app.bus.publish(Notice::CanvasGrew { workspace: actor.workspace, canvas: row.id }).await;
    Ok(RestoreVersionOutput { version, view })
}

/// Handles `canvases.comments`, listing root comment threads and their chronological replies.
async fn comments(app: App, actor: Actor, req: Comments) -> Result<CommentsOutput> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let (row, _access) = load_access(&mut tx, &actor, req.canvas, false).await?;

    let rows: Vec<CommentRow> = sqlx::query_as(
        "select id, canvas_id, block_id, parent_id, author_id, text, resolved_at, resolved_by, created_at, updated_at
           from canvas_comments
          where canvas_id = $1 and deleted_at is null
            and ($2::uuid is null or block_id = $2)
          order by created_at asc, id asc",
    )
    .bind(row.id)
    .bind(req.block)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut roots: Vec<CanvasComment> = Vec::new();
    let mut replies_by_parent: HashMap<CanvasCommentId, Vec<CanvasComment>> = HashMap::new();
    for r in rows {
        let comment: CanvasComment = r.into();
        match comment.parent {
            None => {
                if req.include_resolved || comment.resolved_at.is_none() {
                    roots.push(comment);
                }
            }
            Some(parent) => replies_by_parent.entry(parent).or_default().push(comment),
        }
    }

    let threads = roots
        .into_iter()
        .map(|root| {
            let replies = replies_by_parent.remove(&root.id).unwrap_or_default();
            CanvasCommentThread { root, replies }
        })
        .collect();
    Ok(CommentsOutput { threads })
}

/// Handles `canvases.commentAdd`, adding a root comment on a block or replying to a root comment.
async fn comment_add(app: App, actor: Actor, req: CommentAdd) -> Result<CanvasComment> {
    let text = check_comment_text(&req.text)?;
    let mut tx = app.begin_db().await?;
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let actor = actor.refresh(&mut tx, now).await?;
    let (row, access_level) = load_access(&mut tx, &actor, req.canvas, true).await?;
    require_edit(access_level, row.channel_id)?;

    let count: i64 = sqlx::query_scalar("select count(*) from canvas_comments where canvas_id = $1 and deleted_at is null")
        .bind(row.id)
        .fetch_one(&mut *tx)
        .await?;
    if count >= MAX_COMMENTS_PER_CANVAS as i64 {
        return Err(ApiError::invalid(format!("A canvas can hold up to {MAX_COMMENTS_PER_CANVAS} comments.")).into());
    }

    let block_id = if let Some(parent_id) = req.parent {
        let parent: Option<(CanvasBlockId, Option<CanvasCommentId>)> =
            sqlx::query_as("select block_id, parent_id from canvas_comments where id = $1 and canvas_id = $2 and deleted_at is null")
                .bind(parent_id)
                .bind(row.id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some((parent_block, parent_of_parent)) = parent else {
            return Err(ApiError::not_found("That comment doesn't exist any more.").into());
        };
        if parent_of_parent.is_some() {
            return Err(ApiError::invalid("Reply to the root comment instead of a reply.").into());
        }
        if parent_block != req.block {
            return Err(ApiError::invalid("That comment belongs to a different block.").into());
        }
        parent_block
    } else {
        let state = CanvasState::from_snapshot(&row.state_json.0);
        if !state.block(req.block).is_some_and(|b| b.alive) {
            return Err(ApiError::not_found("That block doesn't exist in this canvas.").into());
        }
        req.block
    };

    let id = CanvasCommentId::new();
    let saved: CommentRow = sqlx::query_as(
        "insert into canvas_comments (id, canvas_id, block_id, parent_id, author_id, text, created_at, updated_at)
         values ($1, $2, $3, $4, $5, $6, $7, $7)
         returning id, canvas_id, block_id, parent_id, author_id, text, resolved_at, resolved_by, created_at, updated_at",
    )
    .bind(id)
    .bind(row.id)
    .bind(block_id)
    .bind(req.parent)
    .bind(actor.member)
    .bind(text)
    .bind(now_sql)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    app.bus.publish(Notice::CanvasCommentsChanged { workspace: actor.workspace, canvas: row.id }).await;
    Ok(saved.into())
}

/// Handles `canvases.commentResolve`, resolving or reopening a root comment thread.
async fn comment_resolve(app: App, actor: Actor, req: CommentResolve) -> Result<CanvasComment> {
    let mut tx = app.begin_db().await?;
    let now = pg_timestamp(app.now())?;
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let actor = actor.refresh(&mut tx, now).await?;
    let (row, access_level) = load_access(&mut tx, &actor, req.canvas, true).await?;
    require_edit(access_level, row.channel_id)?;

    let target: Option<Option<CanvasCommentId>> =
        sqlx::query_scalar("select parent_id from canvas_comments where id = $1 and canvas_id = $2 and deleted_at is null")
            .bind(req.comment)
            .bind(row.id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(parent_id) = target else {
        return Err(ApiError::not_found("That comment doesn't exist any more.").into());
    };
    if parent_id.is_some() {
        return Err(ApiError::invalid("Only a root comment thread can be resolved.").into());
    }

    let (resolved_at, resolved_by) = if req.resolved { (Some(now_sql), Some(actor.member)) } else { (None, None) };
    let saved: CommentRow = sqlx::query_as(
        "update canvas_comments
            set resolved_at = $2, resolved_by = $3, updated_at = $4
          where id = $1
         returning id, canvas_id, block_id, parent_id, author_id, text, resolved_at, resolved_by, created_at, updated_at",
    )
    .bind(req.comment)
    .bind(resolved_at)
    .bind(resolved_by)
    .bind(now_sql)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    app.bus.publish(Notice::CanvasCommentsChanged { workspace: actor.workspace, canvas: row.id }).await;
    Ok(saved.into())
}

/// Fetches a batch of `CanvasOpRow`s strictly after `after` for a live canvas feed.
pub(crate) async fn read_ops(db: &sqlx::PgPool, canvas_id: CanvasId, after: CanvasSeq, limit: i64) -> sqlx::Result<Vec<CanvasOpRow>> {
    sqlx::query_as(
        "select seq, op_id, author_id, ops_json, created_at
           from canvas_ops
          where canvas_id = $1 and seq > $2
          order by seq
          limit $3",
    )
    .bind(canvas_id)
    .bind(after)
    .bind(limit)
    .fetch_all(db)
    .await
}
