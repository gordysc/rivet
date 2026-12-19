//! Custom workspace emoji, aliases, image processing, and authorised serving.
//!
//! Each workspace may define up to [`MAX_CUSTOM_EMOJI`] custom emoji or aliases. Picture uploads
//! reuse `POST /files` and are decoded on a blocking thread with strict dimension and memory
//! limits, resized to at most 128x128 pixels, and capped at 256 KB. Animated GIFs with at most
//! [`MAX_GIF_FRAMES`] frames (whose re-encoded output fits within 256 KB) stay animated; larger or
//! longer GIFs are stored as their static first frame.

use std::fmt::Write as _;
use std::io::Cursor;

use anyhow::Context as _;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::get;
use image::codecs::gif::{GifDecoder, GifEncoder, Repeat};
use image::codecs::jpeg::JpegEncoder;
use image::metadata::{LoopCount, Orientation};
use image::{AnimationDecoder as _, DynamicImage, Frame, ImageDecoder as _, ImageError, ImageFormat, ImageReader, Limits};
use rivet_core::apps::BotScope;
use rivet_core::emoji::{
    Add, Alias, CustomEmoji, EmojiImage, EmojiSource, List, ListOutput, MAX_ALIAS_DEPTH, MAX_CUSTOM_EMOJI, MAX_GIF_FRAMES, MAX_IMAGE_BYTES,
    MAX_IMAGE_SIDE, Remove, Rename, check_custom_name, check_name, is_builtin_name,
};
use rivet_core::workspace::{Role, WhoCan};
use rivet_core::{ApiError, EmojiId, Empty, Event, EventSeq, FileId, MemberId, MessageId, WorkspaceId};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use sqlx::PgConnection;
use tokio::task;

use crate::admin::record_audit;
use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::rpc::Rpc;
use crate::storage::Storage;
use crate::{App, Result, files, workspaces};

/// Largest uploaded source file read into memory before decoding a custom emoji (10 MiB).
const MAX_SOURCE_BYTES: u64 = 10 * 1024 * 1024;
/// Maximum decoded source image width or height, in pixels, to block decompression bombs.
const MAX_DECODE_SIDE: u32 = 4_096;
/// Maximum decoded source pixel allocation, in bytes (64 MiB), to block decompression bombs.
const MAX_DECODE_BYTES: u64 = 64 * 1024 * 1024;
/// JPEG quality used when encoding opaque JPEG custom emoji.
const JPEG_QUALITY: u8 = 85;
/// Quantizer speed passed to [`GifEncoder::new_with_speed`] (1 = slowest/best, 30 = fastest).
const GIF_ENCODE_SPEED: i32 = 10;

/// The RPC methods of [`rivet_core::emoji`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(list).on(add).on(alias).on(rename).on(remove)
}

/// The plain HTTP routes for fetching processed custom emoji pictures.
pub fn http_routes() -> Router<App> {
    Router::new().route("/emoji/{id}", get(download))
}

/// One joined row from `custom_emoji` shaped for [`CustomEmoji`].
#[derive(Debug, sqlx::FromRow)]
struct EmojiRow {
    /// Custom emoji ID.
    id: EmojiId,
    /// Short name without colons.
    name: String,
    /// Stored picture MIME type, or `None` for an alias.
    media_type: Option<String>,
    /// Stored picture size in bytes, or `None` for an alias.
    size: Option<i64>,
    /// Stored picture width in pixels, or `None` for an alias.
    width: Option<i32>,
    /// Stored picture height in pixels, or `None` for an alias.
    height: Option<i32>,
    /// Whether the stored picture is an animated GIF.
    animated: bool,
    /// Resolved target short name for an alias, or `None` for a picture.
    alias_target: Option<String>,
    /// Member who added the emoji.
    created_by: MemberId,
    /// When the emoji was added.
    created_at: jiff_sqlx::Timestamp,
}

impl EmojiRow {
    /// Converts this database row into a wire [`CustomEmoji`].
    ///
    /// # Errors
    ///
    /// Returns an internal error if the row violates the database picture/alias invariant.
    fn into_emoji(self) -> Result<CustomEmoji> {
        let source = match (self.media_type, self.size, self.width, self.height, self.alias_target) {
            (Some(media_type), Some(size), Some(width), Some(height), None) => {
                EmojiSource::Image(EmojiImage { media_type, size, width, height, animated: self.animated })
            }
            (None, None, None, None, Some(target)) => EmojiSource::Alias { target },
            _ => return Err(anyhow::anyhow!("custom_emoji row {} has inconsistent image/alias columns", self.id).into()),
        };
        Ok(CustomEmoji { id: self.id, name: self.name, source, created_by: self.created_by, created_at: self.created_at.to_jiff() })
    }
}

/// Source upload row checked before reading or committing an emoji picture.
#[derive(Debug, sqlx::FromRow)]
struct SourceFileRow {
    /// Member who uploaded the file.
    uploaded_by: MemberId,
    /// Message carrying the file, or `None` while unshared.
    message_id: Option<MessageId>,
    /// File size in bytes.
    size: i64,
    /// Object storage key for the uploaded bytes.
    storage_key: String,
}

/// Row loaded when serving a custom emoji picture over HTTP.
#[derive(Debug, sqlx::FromRow)]
struct StoredEmoji {
    /// Short name used in `Content-Disposition`.
    name: String,
    /// Object storage key for the processed picture.
    storage_key: String,
    /// MIME type of the processed picture.
    media_type: String,
    /// Encoded size of the processed picture, in bytes.
    size: i64,
}

/// Row returned when deleting a custom emoji and its cascading aliases.
#[derive(Debug, sqlx::FromRow)]
struct RemovedEmojiRow {
    /// Removed emoji ID.
    id: EmojiId,
    /// Removed short name.
    name: String,
    /// Storage key to purge when this row was a picture emoji.
    storage_key: Option<String>,
}

/// Output of [`process_emoji_image`], ready to write to object storage.
#[derive(Debug)]
struct ProcessedEmoji {
    /// Encoded image bytes, at most [`MAX_IMAGE_BYTES`].
    bytes: Bytes,
    /// Sniffed and re-encoded MIME type (`image/png`, `image/jpeg`, or `image/gif`).
    media_type: &'static str,
    /// Final width in pixels, at most [`MAX_IMAGE_SIDE`].
    width: i32,
    /// Final height in pixels, at most [`MAX_IMAGE_SIDE`].
    height: i32,
    /// Whether `bytes` is a multi-frame animated GIF.
    animated: bool,
}

/// Lists every custom emoji and alias in `workspace`, ordered by name.
///
/// Called by both `emoji.list` and `workspaces.boot` inside a repeatable-read snapshot.
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn list_in(db: &mut PgConnection, workspace: WorkspaceId) -> Result<Vec<CustomEmoji>> {
    let rows: Vec<EmojiRow> = sqlx::query_as(
        "select e.id, e.name, e.media_type, e.size, e.width, e.height, e.animated,
                coalesce(t.name, e.alias_builtin) as alias_target,
                e.created_by, e.created_at
           from custom_emoji e
           left join custom_emoji t on t.id = e.alias_target_id
          where e.workspace_id = $1
          order by e.name asc, e.id asc",
    )
    .bind(workspace)
    .fetch_all(db)
    .await?;
    rows.into_iter().map(EmojiRow::into_emoji).collect()
}

/// Loads one custom emoji in `workspace`, returning `None` if absent.
async fn fetch_one(db: &mut PgConnection, workspace: WorkspaceId, id: EmojiId) -> Result<Option<CustomEmoji>> {
    let row: Option<EmojiRow> = sqlx::query_as(
        "select e.id, e.name, e.media_type, e.size, e.width, e.height, e.animated,
                coalesce(t.name, e.alias_builtin) as alias_target,
                e.created_by, e.created_at
           from custom_emoji e
           left join custom_emoji t on t.id = e.alias_target_id
          where e.workspace_id = $1 and e.id = $2",
    )
    .bind(workspace)
    .bind(id)
    .fetch_optional(db)
    .await?;
    row.map(EmojiRow::into_emoji).transpose()
}

/// Checks that `actor` may add custom emoji or aliases under the workspace's policy.
///
/// Guests are always refused, regardless of workspace settings.
async fn require_can_add(db: &mut PgConnection, actor: &Actor) -> Result<()> {
    if actor.role == Role::Guest {
        return Err(ApiError::forbidden("Guests can't add custom emoji.").into());
    }
    let policy = workspaces::fetch_settings(db, actor.workspace).await?.add_emoji;
    if !policy.allows(actor.role) {
        let msg = match policy {
            WhoCan::Owners => "Only workspace owners can add custom emoji.",
            WhoCan::Admins => "Only workspace admins can add custom emoji.",
            WhoCan::Members => "You aren't allowed to add custom emoji.",
        };
        return Err(ApiError::forbidden(msg).into());
    }
    Ok(())
}

/// Checks that `file_id` is a freshly uploaded, unshared file owned by `actor` in `actor.workspace`
/// and within [`MAX_SOURCE_BYTES`].
async fn load_source_file(db: &mut PgConnection, actor: &Actor, file_id: FileId) -> Result<SourceFileRow> {
    let row: Option<SourceFileRow> =
        sqlx::query_as("select uploaded_by, message_id, size, storage_key from files where id = $1 and workspace_id = $2")
            .bind(file_id)
            .bind(actor.workspace)
            .fetch_optional(db)
            .await?;
    let Some(file) = row else {
        return Err(ApiError::not_found("That file doesn't exist.").into());
    };
    // Unshared uploads belong only to their uploader; answer "not found" so callers cannot probe
    // another member's unshared files.
    if file.message_id.is_none() && file.uploaded_by != actor.member {
        return Err(ApiError::not_found("That file doesn't exist.").into());
    }
    if file.uploaded_by != actor.member || file.message_id.is_some() {
        return Err(ApiError::invalid("Upload a fresh image file to use as a custom emoji.").into());
    }
    if !u64::try_from(file.size).is_ok_and(|size| size <= MAX_SOURCE_BYTES) {
        return Err(ApiError::invalid("That image is too large for an emoji. Use an image under 10 MB.").into());
    }
    Ok(file)
}

/// Verifies `workspace` has room for another custom emoji and does not already use `name`.
async fn check_name_and_capacity(db: &mut PgConnection, workspace: WorkspaceId, name: &str) -> Result<()> {
    let taken: bool = sqlx::query_scalar("select exists(select from custom_emoji where workspace_id = $1 and name = $2)")
        .bind(workspace)
        .bind(name)
        .fetch_one(&mut *db)
        .await?;
    if taken {
        return Err(ApiError::conflict("A custom emoji with that name already exists. Choose another name.").into());
    }
    let count: i64 = sqlx::query_scalar("select count(*) from custom_emoji where workspace_id = $1").bind(workspace).fetch_one(db).await?;
    let limit = i64::try_from(MAX_CUSTOM_EMOJI).unwrap_or(5_000);
    if count >= limit {
        return Err(ApiError::invalid(format!("A workspace can have up to {MAX_CUSTOM_EMOJI} custom emoji.")).into());
    }
    Ok(())
}

/// Handles `emoji.list`: returns all custom emoji in the workspace and the log cursor.
async fn list(app: App, actor: Actor, _: List) -> Result<ListOutput> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let seq: EventSeq =
        sqlx::query_scalar("select event_seq from workspaces where id = $1").bind(actor.workspace).fetch_one(&mut *tx).await?;
    let emoji = list_in(&mut tx, actor.workspace).await?;
    tx.commit().await?;
    Ok(ListOutput { emoji, seq })
}

/// Handles `emoji.add`: decodes and resizes an uploaded image outside any workspace lock, stores
/// the processed picture, then records the emoji inside a [`Change`].
async fn add(app: App, actor: Actor, req: Add) -> Result<CustomEmoji> {
    let name = check_custom_name(&req.name)?;

    // Check permissions, source upload, name availability, and capacity before reading bytes or
    // spending CPU decoding. All checks are repeated under the workspace lock before committing.
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    require_can_add(&mut tx, &actor).await?;
    let source = load_source_file(&mut tx, &actor, req.file).await?;
    check_name_and_capacity(&mut tx, actor.workspace, name).await?;
    tx.commit().await?;

    // Acquire a decode permit before reading source bytes from storage so many concurrent
    // requests referencing the same upload cannot each buffer up to 10 MiB while waiting for a
    // decode slot. Both `raw_bytes` and `permit` drop as soon as decoding finishes, before writing
    // to storage or taking the workspace lock.
    let processed = {
        let permit = app.thumbnail_slots.acquire().await.context("image decode semaphore closed")?;
        let Some(raw_bytes) = app.storage.get_bytes(&source.storage_key).await? else {
            return Err(ApiError::not_found("That file doesn't exist.").into());
        };
        if raw_bytes.len() as u64 > MAX_SOURCE_BYTES {
            return Err(ApiError::invalid("That image is too large for an emoji. Use an image under 10 MB.").into());
        }
        // Move `raw_bytes` into the blocking task so CPU-heavy decoding stays off Tokio workers
        // and the raw upload buffer is freed as soon as the task returns.
        let processed = task::spawn_blocking(move || process_emoji_image(&raw_bytes)).await.context("the emoji image task stopped")??;
        drop(permit);
        processed
    };

    let emoji_key = Storage::new_key("emoji");
    files::claim_key(&app, &emoji_key).await?;
    let saved = match app.storage.put(&emoji_key, processed.bytes.clone()).await {
        Ok(()) => save_image_emoji(&app, actor, name, req.file, &emoji_key, &processed).await,
        Err(error) => Err(error.into()),
    };
    if saved.is_err() {
        files::release_key(&app, &emoji_key).await;
    }
    saved
}

/// Writes a processed picture emoji row inside a workspace [`Change`], re-checking permissions,
/// source file ownership, capacity, and name uniqueness under the workspace lock.
async fn save_image_emoji(
    app: &App,
    actor: Actor,
    name: &str,
    source_file: FileId,
    storage_key: &str,
    processed: &ProcessedEmoji,
) -> Result<CustomEmoji> {
    let now = app.now();
    let size = i64::try_from(processed.bytes.len()).context("processed emoji size overflow")?;
    let (mut change, actor) = Change::begin(app, actor).await?;
    require_can_add(change.db(), &actor).await?;
    load_source_file(change.db(), &actor, source_file).await?;
    check_name_and_capacity(change.db(), actor.workspace, name).await?;

    let id = EmojiId::new();
    sqlx::query(
        "insert into custom_emoji
            (id, workspace_id, name, storage_key, media_type, size, width, height, animated, created_by, created_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(name)
    .bind(storage_key)
    .bind(processed.media_type)
    .bind(size)
    .bind(processed.width)
    .bind(processed.height)
    .bind(processed.animated)
    .bind(actor.member)
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(change.db())
    .await?;

    if !files::keep_key(change.db(), storage_key).await? {
        return Err(ApiError::invalid("The upload took too long. Try again.").into());
    }

    let emoji = fetch_one(change.db(), actor.workspace, id).await?.context("inserted custom emoji disappeared")?;
    change.log(Audience::Workspace, &Event::EmojiAdded { emoji: emoji.clone() }).await?;
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "emoji.added",
        "emoji",
        Some(id.0),
        json!({ "name": emoji.name, "kind": "image" }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(emoji)
}

/// Handles `emoji.alias`: adds an alias pointing to a built-in emoji or an existing custom emoji.
async fn alias(app: App, actor: Actor, req: Alias) -> Result<CustomEmoji> {
    let name = check_custom_name(&req.name)?;
    let target = check_name(&req.target)?;
    if name == target {
        return Err(ApiError::invalid("An emoji alias can't point to itself.").into());
    }

    let now = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_can_add(change.db(), &actor).await?;
    check_name_and_capacity(change.db(), actor.workspace, name).await?;

    let (alias_target_id, alias_builtin): (Option<EmojiId>, Option<&str>) = if is_builtin_name(target) {
        (None, Some(target))
    } else {
        let target_id: Option<EmojiId> = sqlx::query_scalar("select id from custom_emoji where workspace_id = $1 and name = $2")
            .bind(actor.workspace)
            .bind(target)
            .fetch_optional(change.db())
            .await?;
        let Some(target_id) = target_id else {
            return Err(ApiError::not_found("That target emoji doesn't exist.").into());
        };
        // Count how many alias hops `target_id` already takes to reach a picture or built-in so
        // adding this new alias stays within `MAX_ALIAS_DEPTH`.
        let existing_hops: i64 = sqlx::query_scalar(
            "with recursive hops as (
                 select id, alias_target_id, alias_builtin, 0::bigint as depth
                   from custom_emoji
                  where id = $1 and workspace_id = $2
                 union all
                 select e.id, e.alias_target_id, e.alias_builtin, h.depth + 1
                   from custom_emoji e
                   join hops h on e.id = h.alias_target_id
                  where e.workspace_id = $2
                    and h.depth <= $3
             )
             select coalesce(max(depth), 0::bigint)
                  + case when exists(select from hops where alias_builtin is not null) then 1::bigint else 0::bigint end
               from hops",
        )
        .bind(target_id)
        .bind(actor.workspace)
        .bind(i64::try_from(MAX_ALIAS_DEPTH).unwrap_or(10))
        .fetch_one(change.db())
        .await?;
        if existing_hops >= i64::try_from(MAX_ALIAS_DEPTH).unwrap_or(10) {
            return Err(ApiError::invalid(format!("Emoji aliases can be chained at most {MAX_ALIAS_DEPTH} levels deep.")).into());
        }
        (Some(target_id), None)
    };

    let id = EmojiId::new();
    sqlx::query(
        "insert into custom_emoji (id, workspace_id, name, alias_target_id, alias_builtin, created_by, created_at)
         values ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(name)
    .bind(alias_target_id)
    .bind(alias_builtin)
    .bind(actor.member)
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(change.db())
    .await?;

    let emoji = fetch_one(change.db(), actor.workspace, id).await?.context("inserted custom emoji alias disappeared")?;
    change.log(Audience::Workspace, &Event::EmojiAdded { emoji: emoji.clone() }).await?;
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "emoji.added",
        "emoji",
        Some(id.0),
        json!({ "name": emoji.name, "kind": "alias", "target": target }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(emoji)
}

/// Handles `emoji.rename`: renames a custom emoji or alias and notifies the workspace of the
/// renamed emoji and any direct aliases whose target name changed.
async fn rename(app: App, actor: Actor, req: Rename) -> Result<CustomEmoji> {
    let new_name = check_custom_name(&req.name)?;

    let now = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    if actor.role == Role::Guest {
        return Err(ApiError::forbidden("Guests can't rename custom emoji.").into());
    }
    let before =
        fetch_one(change.db(), actor.workspace, req.emoji).await?.ok_or_else(|| ApiError::not_found("That emoji doesn't exist."))?;
    if before.created_by != actor.member && actor.role < Role::Admin {
        return Err(ApiError::forbidden("You can only rename custom emoji you added.").into());
    }
    if before.name == new_name {
        return Ok(before);
    }

    let taken: bool = sqlx::query_scalar("select exists(select from custom_emoji where workspace_id = $1 and name = $2)")
        .bind(actor.workspace)
        .bind(new_name)
        .fetch_one(change.db())
        .await?;
    if taken {
        return Err(ApiError::conflict("A custom emoji with that name already exists. Choose another name.").into());
    }

    sqlx::query("update custom_emoji set name = $3 where id = $1 and workspace_id = $2")
        .bind(req.emoji)
        .bind(actor.workspace)
        .bind(new_name)
        .execute(change.db())
        .await?;

    let updated = fetch_one(change.db(), actor.workspace, req.emoji).await?.context("renamed custom emoji disappeared")?;
    let dependents: Vec<EmojiRow> = sqlx::query_as(
        "select e.id, e.name, e.media_type, e.size, e.width, e.height, e.animated,
                coalesce(t.name, e.alias_builtin) as alias_target,
                e.created_by, e.created_at
           from custom_emoji e
           left join custom_emoji t on t.id = e.alias_target_id
          where e.workspace_id = $1 and e.alias_target_id = $2
          order by e.name asc, e.id asc",
    )
    .bind(actor.workspace)
    .bind(req.emoji)
    .fetch_all(change.db())
    .await?;

    change.log(Audience::Workspace, &Event::EmojiUpdated { emoji: updated.clone() }).await?;
    for row in dependents {
        let alias = row.into_emoji()?;
        change.log(Audience::Workspace, &Event::EmojiUpdated { emoji: alias }).await?;
    }
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "emoji.renamed",
        "emoji",
        Some(updated.id.0),
        json!({ "from": before.name, "to": updated.name }),
        now,
    )
    .await?;
    change.commit().await?;
    Ok(updated)
}

/// Handles `emoji.remove`: deletes the emoji and every transitive alias pointing to it in one
/// [`Change`], then purges any removed picture bytes from storage after commit.
async fn remove(app: App, actor: Actor, req: Remove) -> Result<Empty> {
    let now = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    if actor.role == Role::Guest {
        return Err(ApiError::forbidden("Guests can't remove custom emoji.").into());
    }

    let owner: Option<(String, MemberId)> = sqlx::query_as("select name, created_by from custom_emoji where id = $1 and workspace_id = $2")
        .bind(req.emoji)
        .bind(actor.workspace)
        .fetch_optional(change.db())
        .await?;
    let Some((root_name, created_by)) = owner else {
        return Err(ApiError::not_found("That emoji doesn't exist.").into());
    };
    if created_by != actor.member && actor.role < Role::Admin {
        return Err(ApiError::forbidden("You can only remove custom emoji you added.").into());
    }

    // Collect the emoji and every transitive alias first, because Postgres `ON DELETE CASCADE`
    // deletes child rows in an internal trigger rather than returning them from `DELETE ... RETURNING`.
    // The workspace row lock held by `Change` prevents concurrent modifications between the read
    // and the cascading delete below.
    let removed: Vec<RemovedEmojiRow> = sqlx::query_as(
        "with recursive chain as (
             select id, name, storage_key
               from custom_emoji
              where id = $1 and workspace_id = $2
             union all
             select e.id, e.name, e.storage_key
               from custom_emoji e
               join chain c on e.alias_target_id = c.id
              where e.workspace_id = $2
         )
         select id, name, storage_key
           from chain
          order by (id <> $1), name asc, id asc",
    )
    .bind(req.emoji)
    .bind(actor.workspace)
    .fetch_all(change.db())
    .await?;

    // Deleting the root cascades to every alias in `chain`, and `custom_emoji_queue_deletions`
    // queues any picture storage key in `storage_deletions`.
    sqlx::query("delete from custom_emoji where id = $1 and workspace_id = $2")
        .bind(req.emoji)
        .bind(actor.workspace)
        .execute(change.db())
        .await?;

    let mut keys = Vec::new();
    let mut removed_aliases = Vec::new();
    for row in removed {
        if let Some(key) = row.storage_key {
            keys.push(key);
        }
        if row.id != req.emoji {
            removed_aliases.push(row.name.clone());
        }
        change.log(Audience::Workspace, &Event::EmojiRemoved { emoji: row.id, name: row.name }).await?;
    }

    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "emoji.removed",
        "emoji",
        Some(req.emoji.0),
        json!({ "name": root_name, "removed_aliases": removed_aliases }),
        now,
    )
    .await?;
    change.commit().await?;

    files::purge_keys(&app, keys).await;
    Ok(Empty {})
}

/// Serves a custom emoji picture from `GET /emoji/{id}` to any active member of its workspace
/// (or a bot holding [`BotScope::MessagesRead`]).
///
/// Aliases have no stored picture and answer `404 NotFound`; clients resolve aliases to the target
/// emoji's ID or built-in glyph.
async fn download(State(app): State<App>, mut actor: Actor, Path(id): Path<EmojiId>, headers: HeaderMap) -> Result<Response> {
    actor.require_scope_for(BotScope::MessagesRead, "download custom emoji")?;
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let row: Option<StoredEmoji> = sqlx::query_as(
        "select name, storage_key, media_type, size
           from custom_emoji
          where id = $1 and workspace_id = $2 and storage_key is not null",
    )
    .bind(id)
    .bind(actor.workspace)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let Some(emoji) = row else {
        return Err(ApiError::not_found("That emoji doesn't exist.").into());
    };
    let size = u64::try_from(emoji.size).unwrap_or_default();
    let ext = match emoji.media_type.as_str() {
        "image/gif" => "gif",
        "image/jpeg" => "jpg",
        _ => "png",
    };
    let disposition = files::content_disposition(&format!("{}.{ext}", emoji.name), true);
    let etag = emoji_etag(id);
    files::serve_object(&app.storage, &emoji.storage_key, size, &emoji.media_type, &disposition, &etag, &headers).await
}

/// Builds an opaque quoted ETag from `id` (emoji picture bytes are immutable) without exposing
/// internal storage keys.
fn emoji_etag(id: EmojiId) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"emoji:");
    hasher.update(id.0.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(34);
    hex.push('"');
    for byte in &digest[..16] {
        let _ = write!(hex, "{byte:02x}");
    }
    hex.push('"');
    hex
}

/// Error returned when uploaded bytes are not a readable raster image.
fn bad_image() -> ApiError {
    ApiError::invalid("Couldn't read that image. Upload a valid PNG, GIF, JPEG, or WebP file.")
}

/// Error returned when an image exceeds decode dimension or memory limits.
fn too_large_image() -> ApiError {
    ApiError::invalid("That image is too large to process. Use a smaller image.")
}

/// Sniffs, decodes, resizes, and re-encodes an uploaded custom emoji picture.
///
/// Checks content magic bytes (never claimed MIME types), accepting only PNG, GIF, JPEG, and WebP
/// and rejecting SVG or other formats. Applies strict pixel and allocation limits, honours EXIF
/// orientation on static images, scales to fit within 128x128 pixels, and caps output at 256 KB.
/// Animated GIFs with at most [`MAX_GIF_FRAMES`] frames stay animated when the re-encoded GIF fits
/// within 256 KB; longer or larger GIFs fall back to their static first frame as PNG.
fn process_emoji_image(bytes: &[u8]) -> std::result::Result<ProcessedEmoji, ApiError> {
    let Some(kind) = infer::get(bytes) else {
        return Err(ApiError::invalid("Custom emoji must be a PNG, GIF, JPEG, or WebP image."));
    };
    let format = match kind.mime_type() {
        "image/png" => ImageFormat::Png,
        "image/gif" => ImageFormat::Gif,
        "image/jpeg" => ImageFormat::Jpeg,
        "image/webp" => ImageFormat::WebP,
        _ => return Err(ApiError::invalid("Custom emoji must be a PNG, GIF, JPEG, or WebP image.")),
    };

    let mut limits = Limits::no_limits();
    limits.max_image_width = Some(MAX_DECODE_SIDE);
    limits.max_image_height = Some(MAX_DECODE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_BYTES);

    if format == ImageFormat::Gif {
        return process_gif(bytes, limits);
    }

    let mut reader = ImageReader::new(Cursor::new(bytes));
    reader.set_format(format);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(map_decode_error)?;
    let (raw_w, raw_h) = decoder.dimensions();
    if raw_w == 0 || raw_h == 0 {
        return Err(bad_image());
    }
    if raw_w > MAX_DECODE_SIDE || raw_h > MAX_DECODE_SIDE || decoder.total_bytes() > MAX_DECODE_BYTES {
        return Err(too_large_image());
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).map_err(map_decode_error)?;
    image.apply_orientation(orientation);

    let resized = resize_to_emoji(image);
    encode_static_image(resized, format == ImageFormat::Jpeg)
}

/// Decodes a GIF with strict limits, keeping animation only when it has 2..=[`MAX_GIF_FRAMES`]
/// frames and re-encodes within [`MAX_IMAGE_BYTES`]; otherwise stores the first frame as PNG.
fn process_gif(bytes: &[u8], limits: Limits) -> std::result::Result<ProcessedEmoji, ApiError> {
    let mut decoder = GifDecoder::new(Cursor::new(bytes)).map_err(map_decode_error)?;
    decoder.set_limits(limits).map_err(map_decode_error)?;
    let (raw_w, raw_h) = decoder.dimensions();
    if raw_w == 0 || raw_h == 0 {
        return Err(bad_image());
    }
    if raw_w > MAX_DECODE_SIDE || raw_h > MAX_DECODE_SIDE || decoder.total_bytes() > MAX_DECODE_BYTES {
        return Err(too_large_image());
    }
    let loop_count = decoder.loop_count();

    // Resize each frame as it arrives so we never hold more than one full-size frame in memory.
    let mut resized_frames: Vec<Frame> = Vec::new();
    let mut exceeded_frames = false;
    for frame_res in decoder.into_frames() {
        if resized_frames.len() >= MAX_GIF_FRAMES {
            exceeded_frames = true;
            break;
        }
        let frame = frame_res.map_err(map_decode_error)?;
        let delay = frame.delay();
        let buffer = frame.into_buffer();
        let resized = if buffer.width() > MAX_IMAGE_SIDE || buffer.height() > MAX_IMAGE_SIDE {
            DynamicImage::ImageRgba8(buffer).thumbnail(MAX_IMAGE_SIDE, MAX_IMAGE_SIDE).into_rgba8()
        } else {
            buffer
        };
        resized_frames.push(Frame::from_parts(resized, 0, 0, delay));
    }

    if resized_frames.is_empty() {
        return Err(bad_image());
    }

    if !exceeded_frames && resized_frames.len() > 1 {
        let (width, height) = resized_frames[0].buffer().dimensions();
        let mut out = Vec::new();
        let encoded = {
            let mut encoder = GifEncoder::new_with_speed(&mut out, GIF_ENCODE_SPEED);
            let repeat = match loop_count {
                LoopCount::Infinite => Repeat::Infinite,
                LoopCount::Finite(n) => Repeat::Finite(u16::try_from(n.get()).unwrap_or(u16::MAX)),
            };
            encoder.set_repeat(repeat).and_then(|()| encoder.encode_frames(resized_frames.iter().cloned()))
        };
        if encoded.is_ok() && out.len() <= MAX_IMAGE_BYTES {
            let width = i32::try_from(width).map_err(|_| bad_image())?;
            let height = i32::try_from(height).map_err(|_| bad_image())?;
            return Ok(ProcessedEmoji { bytes: Bytes::from(out), media_type: "image/gif", width, height, animated: true });
        }
    }

    // Single-frame GIF, over-limit frame count, or animated output > 256 KB: store the first frame.
    let first = resized_frames.into_iter().next().expect("checked non-empty above").into_buffer();
    encode_static_image(DynamicImage::ImageRgba8(first), false)
}

/// Scales `image` proportionally to fit inside `MAX_IMAGE_SIDE x MAX_IMAGE_SIDE` if larger.
fn resize_to_emoji(image: DynamicImage) -> DynamicImage {
    if image.width() > MAX_IMAGE_SIDE || image.height() > MAX_IMAGE_SIDE { image.thumbnail(MAX_IMAGE_SIDE, MAX_IMAGE_SIDE) } else { image }
}

/// Encodes a static resized emoji image as JPEG (when opaque JPEG input) or PNG, enforcing
/// [`MAX_IMAGE_BYTES`].
fn encode_static_image(image: DynamicImage, prefer_jpeg: bool) -> std::result::Result<ProcessedEmoji, ApiError> {
    let width = i32::try_from(image.width()).ok().filter(|&w| w > 0).ok_or_else(bad_image)?;
    let height = i32::try_from(image.height()).ok().filter(|&h| h > 0).ok_or_else(bad_image)?;
    let has_alpha = image.color().has_alpha();

    let mut out = Vec::new();
    let mut media_type = if prefer_jpeg && !has_alpha {
        let rgb = image.to_rgb8();
        let mut encoder = JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY);
        encoder.encode_image(&rgb).map_err(|_| bad_image())?;
        "image/jpeg"
    } else {
        image.write_to(&mut Cursor::new(&mut out), ImageFormat::Png).map_err(|_| bad_image())?;
        "image/png"
    };

    if out.len() > MAX_IMAGE_BYTES && media_type == "image/png" && !has_alpha {
        out.clear();
        let rgb = image.to_rgb8();
        let mut encoder = JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY);
        encoder.encode_image(&rgb).map_err(|_| bad_image())?;
        media_type = "image/jpeg";
    }

    if out.len() > MAX_IMAGE_BYTES {
        return Err(ApiError::invalid("That image is still over 256 KB after resizing. Use a simpler image."));
    }

    Ok(ProcessedEmoji { bytes: Bytes::from(out), media_type, width, height, animated: false })
}

/// Maps `image` decoding errors to a user-facing [`ApiError`].
fn map_decode_error(err: ImageError) -> ApiError {
    match err {
        ImageError::Limits(_) => too_large_image(),
        _ => bad_image(),
    }
}

/// Unit tests for emoji picture validation, resizing, GIF animation bounds, and bomb protection.
#[cfg(test)]
mod tests {
    use image::{Delay, ImageEncoder as _, Rgb, RgbImage, Rgba, RgbaImage};
    use rivet_core::ErrorCode;

    use super::*;

    /// Encodes a solid-color PNG of the given dimensions.
    fn make_png(width: u32, height: u32, color: Rgba<u8>) -> Vec<u8> {
        let img = RgbaImage::from_pixel(width, height, color);
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png).unwrap();
        out
    }

    /// Encodes an animated GIF with `frames` frames of the given dimensions.
    fn make_gif(width: u32, height: u32, frames: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = GifEncoder::new_with_speed(&mut out, 30);
        encoder.set_repeat(Repeat::Infinite).unwrap();
        for i in 0..frames {
            let shade = u8::try_from((i * 37) % 255).unwrap_or(0);
            let buf = RgbaImage::from_pixel(width, height, Rgba([shade, 120, 200, 255]));
            encoder.encode_frame(Frame::from_parts(buf, 0, 0, Delay::from_numer_denom_ms(100, 1))).unwrap();
        }
        drop(encoder);
        out
    }

    /// Builds a valid-CRC PNG header claiming huge dimensions without allocating gigabytes.
    fn make_png_bomb(width: u32, height: u32) -> Vec<u8> {
        /// Computes the IEEE CRC-32 checksum required at the end of every PNG chunk.
        fn crc32(data: &[u8]) -> u32 {
            let mut crc: u32 = 0xFFFF_FFFF;
            for &byte in data {
                crc ^= u32::from(byte);
                for _ in 0..8 {
                    crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
                }
            }
            !crc
        }
        /// Appends one length-prefixed, CRC-checked PNG chunk to `out`.
        fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            let start = out.len();
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&crc32(&out[start..]).to_be_bytes());
        }
        let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        chunk(&mut out, b"IHDR", &ihdr);
        chunk(&mut out, b"IDAT", &[0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]);
        chunk(&mut out, b"IEND", &[]);
        out
    }

    /// Static PNG and JPEG images resize to at most 128x128 while honouring EXIF rotation.
    #[test]
    fn static_png_and_rotated_jpeg_resize_within_bounds() {
        let png = make_png(256, 128, Rgba([10, 200, 80, 180]));
        let processed = process_emoji_image(&png).unwrap();
        assert_eq!(processed.media_type, "image/png");
        assert_eq!((processed.width, processed.height), (128, 64));
        assert!(!processed.animated);
        assert!(processed.bytes.len() <= MAX_IMAGE_BYTES);

        // 400x200 JPEG tagged with EXIF Orientation=6 (Rotate 90 CW) becomes 64x128.
        let img = RgbImage::from_pixel(400, 200, Rgb([20, 40, 220]));
        let exif = vec![
            b'M', b'M', 0x00, 0x2A, 0x00, 0x00, 0x00, 0x08, 0x00, 0x01, 0x01, 0x12, 0x00, 0x03, 0x00, 0x00, 0x00, 0x01, 0x00, 0x06, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let mut jpeg = Vec::new();
        let mut enc = JpegEncoder::new_with_quality(&mut jpeg, 90);
        enc.set_exif_metadata(exif).unwrap();
        enc.encode_image(&img).unwrap();

        let rotated = process_emoji_image(&jpeg).unwrap();
        assert_eq!(rotated.media_type, "image/jpeg");
        assert_eq!((rotated.width, rotated.height), (64, 128));
        assert!(!rotated.animated);

        // Lossless WebP input decodes and resizes cleanly to PNG.
        let webp_img = RgbaImage::from_pixel(200, 200, Rgba([80, 140, 220, 255]));
        let mut webp = Vec::new();
        webp_img.write_to(&mut Cursor::new(&mut webp), ImageFormat::WebP).unwrap();
        let from_webp = process_emoji_image(&webp).unwrap();
        assert_eq!(from_webp.media_type, "image/png");
        assert_eq!((from_webp.width, from_webp.height), (128, 128));
        assert!(!from_webp.animated);
    }

    /// Bounded animated GIFs stay animated; GIFs past [`MAX_GIF_FRAMES`] flatten to frame one.
    #[test]
    fn gif_animation_is_kept_when_bounded_and_flattened_when_too_long() {
        let small = make_gif(200, 100, 4);
        let kept = process_emoji_image(&small).unwrap();
        assert_eq!(kept.media_type, "image/gif");
        assert_eq!((kept.width, kept.height), (128, 64));
        assert!(kept.animated);
        assert!(kept.bytes.len() <= MAX_IMAGE_BYTES);

        let long = make_gif(32, 32, MAX_GIF_FRAMES + 5);
        let flattened = process_emoji_image(&long).unwrap();
        assert_eq!(flattened.media_type, "image/png");
        assert_eq!((flattened.width, flattened.height), (32, 32));
        assert!(!flattened.animated);
    }

    /// SVG, text, corrupt PNGs, and decompression bombs are all refused.
    #[test]
    fn svg_fake_images_corrupt_files_and_bombs_are_refused() {
        let cases: [&[u8]; 5] = [
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>",
            b"<?xml version=\"1.0\"?><svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
            b"not an image at all",
            b"\x89PNG\r\n\x1a\ncorrupt",
            &make_png_bomb(20_000, 20_000),
        ];
        for bytes in cases {
            assert_eq!(process_emoji_image(bytes).unwrap_err().code, ErrorCode::Invalid);
        }
        assert_eq!(process_emoji_image(&make_png_bomb(5_000, 5_000)).unwrap_err().code, ErrorCode::Invalid);
    }
}
