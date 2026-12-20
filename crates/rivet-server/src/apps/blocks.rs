//! Server-side validation, safe external image proxying, workspace file binding, and authorized
//! serving for interactive message and modal blocks.
//!
//! External `image_url` fields are fetched server-side through [`crate::links::fetch::fetch_image`]
//! (SSRF-protected, DNS-pinned, re-encoded to PNG or JPEG), stored in object storage under
//! `app_block_images`, and rewritten to internal `/apps/images/{id}` paths before any block is
//! stored or delivered. A reader's computer never contacts a foreign image host.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::time::Duration;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::get;
use jiff::{SignedDuration, Timestamp};
use rivet_core::apps::BotScope;
use rivet_core::blocks::{
    Block, BlockImage, ContextElement, SectionAccessory, normalize_block_ids, validate_message_blocks, validate_modal_blocks,
};
use rivet_core::channel::ChannelKind;
use rivet_core::file::FileKind;
use rivet_core::{ApiError, AppBlockImageId, ChannelId, FileId, MemberId, MessageId, WorkspaceId};
use sha2::{Digest as _, Sha256};
use sqlx::PgConnection;

use crate::auth::Actor;
use crate::links::fetch::{ProcessedImage, fetch_image};
use crate::storage::Storage;
use crate::{App, Result, files};

/// Orphan TTL for fetched block images waiting to be attached to a newly created channel message.
///
/// Cleared as soon as [`bind_to_message`] links the image inside the message's `Change`.
const PENDING_MESSAGE_IMAGE_TTL: Duration = Duration::from_secs(10 * 60);

/// Mounts `GET /apps/images/{id}` for authorized inline delivery of fetched block images.
pub(super) fn http_routes() -> Router<App> {
    Router::new().route("/apps/images/{id}", get(serve_image))
}

/// Where resolved blocks will be stored or delivered.
#[derive(Clone, Copy, Debug)]
pub(crate) enum BlockTarget {
    /// A persistent message in `channel` (optional `existing_message` when editing).
    ChannelMessage {
        /// Target channel ID.
        channel: ChannelId,
        /// Existing message ID when editing in place, or `None` for a new message.
        existing_message: Option<MessageId>,
    },
    /// An ephemeral message or modal visible only to `recipient`.
    Private {
        /// Sole member allowed to view any fetched block images.
        recipient: MemberId,
        /// Whether blocks are validated with modal rules (`true`) or message rules (`false`).
        is_modal: bool,
    },
}

/// Validated blocks with all external images fetched into Rivet storage and all internal paths checked.
#[derive(Clone, Debug, Default)]
pub(crate) struct ResolvedBlocks {
    /// Blocks ready to store or deliver (never contains raw `image_url`).
    pub blocks: Vec<Block>,
    /// Newly created `app_block_images` rows to bind to a message inside `Change`.
    pub new_image_ids: Vec<AppBlockImageId>,
    /// Existing `app_block_images` rows kept across an edit so they are not deleted.
    pub kept_image_ids: Vec<AppBlockImageId>,
    /// Deduplicated workspace image `file_id`s referenced inside these blocks.
    pub file_ids: Vec<FileId>,
}

/// Validates `blocks`, assigns deterministic `block_id` values, safely fetches any external
/// `image_url` outside any database transaction, and verifies any workspace `file_id` or internal
/// image path.
///
/// Must NEVER be called while holding a [`Change`](crate::change::Change) or database transaction.
///
/// # Errors
///
/// Returns [`ApiError`] naming the offending block index when validation, safe image fetching, or
/// workspace file verification fails.
pub(crate) async fn resolve_blocks(
    app: &App,
    workspace: WorkspaceId,
    bot_member: MemberId,
    target: BlockTarget,
    mut blocks: Vec<Block>,
) -> Result<ResolvedBlocks> {
    let is_modal = matches!(target, BlockTarget::Private { is_modal: true, .. });
    if is_modal {
        validate_modal_blocks(&blocks)?;
    } else {
        validate_message_blocks(&blocks)?;
    }
    normalize_block_ids(&mut blocks);

    let mut fetched_urls: HashMap<String, AppBlockImageId> = HashMap::new();
    let mut new_image_ids = Vec::new();
    let mut kept_image_ids = Vec::new();
    let mut file_ids = Vec::new();
    let mut seen_files: HashSet<FileId> = HashSet::new();

    for (idx, block) in blocks.iter_mut().enumerate() {
        match block {
            Block::Image { image, .. } => {
                resolve_one_image(
                    app,
                    workspace,
                    bot_member,
                    target,
                    idx,
                    image,
                    &mut fetched_urls,
                    &mut new_image_ids,
                    &mut kept_image_ids,
                    &mut file_ids,
                    &mut seen_files,
                )
                .await?;
            }
            Block::Section { accessory: Some(SectionAccessory::Image(image)), .. } => {
                resolve_one_image(
                    app,
                    workspace,
                    bot_member,
                    target,
                    idx,
                    image,
                    &mut fetched_urls,
                    &mut new_image_ids,
                    &mut kept_image_ids,
                    &mut file_ids,
                    &mut seen_files,
                )
                .await?;
            }
            Block::Context { elements, .. } => {
                for elem in elements.iter_mut() {
                    if let ContextElement::Image(image) = elem {
                        resolve_one_image(
                            app,
                            workspace,
                            bot_member,
                            target,
                            idx,
                            image,
                            &mut fetched_urls,
                            &mut new_image_ids,
                            &mut kept_image_ids,
                            &mut file_ids,
                            &mut seen_files,
                        )
                        .await?;
                    }
                }
            }
            _ => {}
        }
    }

    Ok(ResolvedBlocks { blocks, new_image_ids, kept_image_ids, file_ids })
}

/// Resolves one [`BlockImage`] in place, replacing any external `image_url` with a stored
/// `/apps/images/{id}` path and verifying any workspace `file_id` or existing internal path.
#[expect(clippy::too_many_arguments, reason = "shares per-request dedup maps across block traversal")]
async fn resolve_one_image(
    app: &App,
    workspace: WorkspaceId,
    bot_member: MemberId,
    target: BlockTarget,
    block_idx: usize,
    img: &mut BlockImage,
    fetched_urls: &mut HashMap<String, AppBlockImageId>,
    new_image_ids: &mut Vec<AppBlockImageId>,
    kept_image_ids: &mut Vec<AppBlockImageId>,
    file_ids: &mut Vec<FileId>,
    seen_files: &mut HashSet<FileId>,
) -> Result<()> {
    if let Some(raw_url) = img.image_url.take() {
        let id = if let Some(&cached) = fetched_urls.get(&raw_url) {
            cached
        } else {
            let config = app.links.image_fetch_config(&app.app_events.options().allowed_loopback_targets);
            let processed = fetch_image(&raw_url, app.app_events.tls(), &config).await.map_err(|reason| {
                tracing::debug!(%workspace, block_idx, reason = reason.as_str(), "app block image fetch failed");
                ApiError::invalid(format!("Block {block_idx} image could not be fetched from that URL."))
            })?;
            let stored = store_block_image(app, workspace, target, processed).await?;
            fetched_urls.insert(raw_url, stored);
            new_image_ids.push(stored);
            stored
        };
        img.image = Some(format!("/apps/images/{id}"));
        return Ok(());
    }

    if let Some(fid) = img.file_id {
        let info = verify_workspace_image_file(app, workspace, bot_member, target, fid)
            .await?
            .ok_or_else(|| ApiError::invalid(format!("Block {block_idx} image file does not exist or is not an accessible image.")))?;
        if let BlockTarget::Private { .. } = target
            && info.channel_id.is_none()
        {
            // An unshared upload owned by the bot isn't readable by the human recipient via `/files/{id}`;
            // copy its bytes into a short-lived recipient-scoped `app_block_images` entry if safe.
            if !matches!(info.media_type.as_str(), "image/jpeg" | "image/png") {
                return Err(ApiError::invalid(format!("Block {block_idx} image file must be a PNG or JPEG image when unshared.")).into());
            }
            let Some(bytes) = app.storage.get_bytes(&info.storage_key).await? else {
                return Err(ApiError::invalid(format!("Block {block_idx} image file is no longer available.")).into());
            };
            let processed = ProcessedImage {
                width: info.width.unwrap_or(1).max(1),
                height: info.height.unwrap_or(1).max(1),
                bytes,
                media_type: if info.media_type == "image/png" { "image/png" } else { "image/jpeg" },
            };
            let stored = store_block_image(app, workspace, target, processed).await?;
            new_image_ids.push(stored);
            img.file_id = None;
            img.image = Some(format!("/apps/images/{stored}"));
            return Ok(());
        }
        img.image = Some(format!("/files/{fid}"));
        if seen_files.insert(fid) {
            file_ids.push(fid);
        }
        return Ok(());
    }

    if let Some(path) = img.image.as_deref() {
        if let Some(raw_id) = path.strip_prefix("/apps/images/") {
            let id: AppBlockImageId =
                raw_id.parse().map_err(|_| ApiError::invalid(format!("Block {block_idx} has an invalid internal image path.")))?;
            let valid = verify_existing_block_image(app, workspace, target, id).await?;
            if !valid {
                return Err(ApiError::invalid(format!("Block {block_idx} references an image that is not available here.")).into());
            }
            kept_image_ids.push(id);
            return Ok(());
        }
        if let Some(raw_id) = path.strip_prefix("/files/") {
            let fid: FileId =
                raw_id.parse().map_err(|_| ApiError::invalid(format!("Block {block_idx} has an invalid file image path.")))?;
            if verify_workspace_image_file(app, workspace, bot_member, target, fid).await?.is_none() {
                return Err(ApiError::invalid(format!("Block {block_idx} references a file that is not an accessible image.")).into());
            }
            img.file_id = Some(fid);
            if seen_files.insert(fid) {
                file_ids.push(fid);
            }
            return Ok(());
        }
        return Err(ApiError::invalid(format!("Block {block_idx} has an unsupported image path.")).into());
    }

    Err(ApiError::invalid(format!("Block {block_idx} image must specify image_url or file_id.")).into())
}

/// Metadata for a verified workspace image file.
#[derive(sqlx::FromRow)]
struct VerifiedFile {
    /// Owning channel if already shared, or `None` for an unshared upload.
    channel_id: Option<ChannelId>,
    /// Sniffed MIME type.
    media_type: String,
    /// Object storage key.
    storage_key: String,
    /// Image width, if known.
    width: Option<i32>,
    /// Image height, if known.
    height: Option<i32>,
}

/// Checks that `file_id` exists in `workspace`, is an image, and may be embedded by `bot_member`
/// into `target` without leaking files from unrelated private channels.
async fn verify_workspace_image_file(
    app: &App,
    workspace: WorkspaceId,
    bot_member: MemberId,
    target: BlockTarget,
    file_id: FileId,
) -> Result<Option<VerifiedFile>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        /// An edit may keep a file after its original channel disappears.
        already_linked: bool,
        /// File uploader.
        uploaded_by: MemberId,
        /// Owning channel if shared.
        channel_id: Option<ChannelId>,
        /// Owning channel kind if shared.
        channel_kind: Option<ChannelKind>,
        /// Sniffed file category.
        kind: FileKind,
        /// Sniffed MIME type.
        media_type: String,
        /// Object storage key.
        storage_key: String,
        /// Image width.
        width: Option<i32>,
        /// Image height.
        height: Option<i32>,
    }
    let existing = match target {
        BlockTarget::ChannelMessage { existing_message, .. } => existing_message,
        BlockTarget::Private { .. } => None,
    };
    let row: Option<Row> = sqlx::query_as(
        "select exists(select from message_block_files l where l.file_id = f.id and l.message_id = $3 and not l.forwarded) as already_linked,
                f.uploaded_by, f.channel_id, c.kind as channel_kind, f.kind, f.media_type, f.storage_key, f.width, f.height
           from files f
           left join channels c on c.id = f.channel_id
          where f.id = $1 and f.workspace_id = $2",
    )
    .bind(file_id)
    .bind(workspace)
    .bind(existing)
    .fetch_optional(&app.db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.kind != FileKind::Image {
        return Ok(None);
    }
    let allowed = match (row.channel_id, row.channel_kind) {
        // Detached files can still belong to a live message through a block link.
        (None, _) => row.uploaded_by == bot_member || row.already_linked,
        // Public channel files can be embedded in any channel or modal in the workspace.
        (Some(_), Some(ChannelKind::Public)) => true,
        // Private/DM channel files may only be embedded back into the same channel.
        (Some(file_channel), _) => matches!(target, BlockTarget::ChannelMessage { channel, .. } if channel == file_channel),
    };
    if !allowed {
        return Ok(None);
    }
    Ok(Some(VerifiedFile {
        channel_id: row.channel_id,
        media_type: row.media_type,
        storage_key: row.storage_key,
        width: row.width,
        height: row.height,
    }))
}

/// Checks that an existing `/apps/images/{id}` path belongs to `workspace` and matches `target`.
async fn verify_existing_block_image(app: &App, workspace: WorkspaceId, target: BlockTarget, id: AppBlockImageId) -> Result<bool> {
    let (message, recipient) = match target {
        BlockTarget::ChannelMessage { existing_message, .. } => (existing_message, None),
        BlockTarget::Private { recipient, .. } => (None, Some(recipient)),
    };
    Ok(sqlx::query_scalar(
        "select exists(
             select from app_block_images i where i.id = $1 and i.workspace_id = $2
                and (i.expires_at is null or i.expires_at > $3)
                and (i.recipient_id = $4 or exists (
                    select from message_block_images where image_id = i.id and message_id = $5 and not forwarded
                ))
         )",
    )
    .bind(id)
    .bind(workspace)
    .bind(jiff_sqlx::Timestamp::from(app.now()))
    .bind(recipient)
    .bind(message)
    .fetch_one(&app.db)
    .await?)
}

/// Writes a re-encoded PNG/JPEG block image into object storage and inserts its `app_block_images`
/// row using the `storage_deletions` claim/keep/release protocol.
async fn store_block_image(app: &App, workspace: WorkspaceId, target: BlockTarget, img: ProcessedImage) -> Result<AppBlockImageId> {
    let size = i64::try_from(img.bytes.len()).map_err(|_| ApiError::invalid("That block image is too large."))?;
    let key = Storage::new_key("app_blocks");
    files::claim_key(app, &key).await?;
    if let Err(error) = app.storage.put(&key, img.bytes).await {
        files::release_key(app, &key).await;
        return Err(error.into());
    }

    let now = app.now();
    let (recipient_id, expires_at) = match target {
        BlockTarget::ChannelMessage { .. } => (None, add_duration(now, PENDING_MESSAGE_IMAGE_TTL)),
        BlockTarget::Private { recipient, .. } => (Some(recipient), add_duration(now, app.app_events.options().ephemeral_image_ttl)),
    };

    let id = AppBlockImageId::new();
    let mut tx = app.db.begin().await?;
    let inserted = sqlx::query(
        "insert into app_block_images (id, workspace_id, recipient_id, storage_key, media_type, size, width, height, expires_at, created_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(id)
    .bind(workspace)
    .bind(recipient_id)
    .bind(&key)
    .bind(img.media_type)
    .bind(size)
    .bind(img.width)
    .bind(img.height)
    .bind(jiff_sqlx::Timestamp::from(expires_at))
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(&mut *tx)
    .await;
    if let Err(error) = inserted {
        drop(tx);
        files::release_key(app, &key).await;
        return Err(error.into());
    }
    if !files::keep_key(&mut tx, &key).await? {
        drop(tx);
        files::release_key(app, &key).await;
        return Err(ApiError::invalid("Storing the block image took too long. Try again.").into());
    }
    tx.commit().await?;
    Ok(id)
}

/// Binds newly fetched `app_block_images` and referenced workspace `file_ids` to `message_id` inside
/// its [`Change`](crate::change::Change), removing any previously attached block images dropped by
/// an edit.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn bind_to_message(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    channel: ChannelId,
    message_id: MessageId,
    resolved: &ResolvedBlocks,
) -> Result<()> {
    if !resolved.new_image_ids.is_empty() {
        sqlx::query(
            "with bound as (
                 update app_block_images set expires_at = null
                  where id = any($1) and workspace_id = $3 and recipient_id is null
                 returning id
             )
             insert into message_block_images (message_id, image_id) select $2, id from bound",
        )
        .bind(&resolved.new_image_ids)
        .bind(message_id)
        .bind(workspace)
        .execute(&mut *db)
        .await?;
    }

    // Removing the last link releases the proxy. Keep unchanged links through the edit.
    sqlx::query(
        "delete from message_block_images where message_id = $1 and not forwarded and not (image_id = any($2) or image_id = any($3))",
    )
    .bind(message_id)
    .bind(&resolved.new_image_ids)
    .bind(&resolved.kept_image_ids)
    .execute(&mut *db)
    .await?;

    sqlx::query("delete from message_block_files where message_id = $1 and not forwarded").bind(message_id).execute(&mut *db).await?;
    for &fid in &resolved.file_ids {
        sqlx::query(
            "insert into message_block_files (workspace_id, message_id, channel_id, file_id)
             values ($1, $2, $3, $4)
             on conflict do nothing",
        )
        .bind(workspace)
        .bind(message_id)
        .bind(channel)
        .bind(fid)
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

/// Copies the links from the visible source, which may itself be a forward.
///
/// # Errors
///
/// Returns an error if the database cannot link the images.
pub(crate) async fn forward_images(
    db: &mut PgConnection,
    source: MessageId,
    destination: MessageId,
    channel: ChannelId,
    from_forward: bool,
) -> Result<()> {
    sqlx::query(
        "insert into message_block_images (message_id, image_id, forwarded)
         select $2, image_id, true from message_block_images where message_id = $1 and forwarded = $3",
    )
    .bind(source)
    .bind(destination)
    .bind(from_forward)
    .execute(&mut *db)
    .await?;
    sqlx::query(
        "insert into message_block_files (workspace_id, message_id, channel_id, file_id, forwarded)
         select workspace_id, $2, $3, file_id, true from message_block_files where message_id = $1 and forwarded = $4",
    )
    .bind(source)
    .bind(destination)
    .bind(channel)
    .bind(from_forward)
    .execute(db)
    .await?;
    Ok(())
}

/// Removes all proxy and file links for `message_ids` during message
/// deletion or retention purging, returning any workspace file IDs whose block links were removed.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn clear_for_messages(db: &mut PgConnection, message_ids: &[MessageId]) -> Result<Vec<FileId>> {
    if message_ids.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query("delete from message_block_images where message_id = any($1)").bind(message_ids).execute(&mut *db).await?;
    let released: Vec<FileId> = sqlx::query_scalar("delete from message_block_files where message_id = any($1) returning file_id")
        .bind(message_ids)
        .fetch_all(&mut *db)
        .await?;
    Ok(released)
}

/// Stored block image metadata read for `GET /apps/images/{id}`.
#[derive(sqlx::FromRow)]
struct StoredBlockImage {
    /// Image ID.
    id: AppBlockImageId,
    /// Object storage key.
    storage_key: String,
    /// Verified MIME type (`image/jpeg` or `image/png`).
    media_type: String,
    /// Byte length in storage.
    size: i64,
}

/// Handles `GET /apps/images/{id}`, enforcing either recipient-only ownership (for ephemeral
/// messages and modals) or readable-channel access (for persistent messages).
async fn serve_image(State(app): State<App>, mut actor: Actor, Path(id): Path<AppBlockImageId>, headers: HeaderMap) -> Result<Response> {
    actor.require_scope_for(BotScope::MessagesRead, "read app block images")?;
    let gone = || ApiError::not_found("That block image doesn't exist.");
    let now = app.now();
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, now).await?;
    let sees_public = actor.can_read_public_channels();

    let row: Option<StoredBlockImage> = sqlx::query_as(
        "select img.id, img.storage_key, img.media_type, img.size
           from app_block_images img
          where img.id = $1
            and img.workspace_id = $2
            and (img.expires_at is null or img.expires_at > $5)
            and (
                img.recipient_id = $3
                or exists (
                        select 1
                          from message_block_images l
                          join messages m on m.id = l.message_id
                          join channels c on c.id = m.channel_id
                         where l.image_id = img.id
                           and m.workspace_id = img.workspace_id
                           and m.deleted_at is null
                           and (
                               exists (select from channel_members cm where cm.channel_id = c.id and cm.member_id = $3)
                               or (c.kind = 'public' and $4)
                           )
                    )
            )",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(sees_public)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;

    let img = row.ok_or_else(gone)?;
    if !matches!(img.media_type.as_str(), "image/jpeg" | "image/png") {
        return Err(gone().into());
    }
    let size = u64::try_from(img.size).unwrap_or_default();
    let etag = image_etag(img.id);
    files::serve_object(&app.storage, &img.storage_key, size, &img.media_type, "inline", &etag, &headers).await
}

/// Computes a quoted ETag for a stored block image without exposing its object storage key.
fn image_etag(id: AppBlockImageId) -> String {
    let digest = Sha256::digest(id.0.as_bytes());
    let mut hex = String::with_capacity(34);
    hex.push('"');
    for byte in &digest[..16] {
        let _ = write!(hex, "{byte:02x}");
    }
    hex.push('"');
    hex
}

/// Adds `duration` to `ts`, saturating cleanly on extreme inputs.
fn add_duration(ts: Timestamp, duration: Duration) -> Timestamp {
    let span = SignedDuration::try_from(duration).unwrap_or(SignedDuration::from_secs(60));
    ts.checked_add(span).unwrap_or(ts)
}
