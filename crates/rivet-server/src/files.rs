//! Uploading, sharing, downloading, thumbnailing and cleaning up files.

use std::fmt::Write as _;
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG,
    IF_NONE_MATCH, RANGE, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use futures_util::StreamExt as _;
use image::codecs::jpeg::JpegEncoder;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder as _, ImageFormat, ImageReader, Limits};
use rivet_core::apps::BotScope;
use rivet_core::file::{Delete, File, FileKind, FileShare, List, ListOutput, MAX_NAME, Rename, clean_name};
use rivet_core::workspace::Role;
use rivet_core::{ApiError, ChannelId, Empty, Event, EventSeq, FileId, MemberId, MessageId, WorkspaceId};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use sqlx::{PgConnection, PgPool};
use tokio::sync::oneshot;
use tokio::task;
use tokio::time::{self, MissedTickBehavior};
use tracing::Instrument as _;

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::channels::access;
use crate::metrics::{Metrics, Worker};
use crate::ops::Drain;
use crate::rpc::Rpc;
use crate::storage::Storage;
use crate::{App, Result, compliance, messages, reminders, scheduled};

/// Files returned on one page of `files.list`.
const PAGE: usize = 50;
/// Leading bytes inspected to sniff a file's type.
pub(crate) const SNIFF_BYTES: usize = 8 * 1024;
/// Largest image (in encoded bytes) we read into memory to build a thumbnail.
pub(crate) const MAX_THUMBNAIL_INPUT: u64 = 50 * 1024 * 1024;
/// Maximum decoded image side in pixels, to block decompression bombs.
const MAX_IMAGE_SIDE: u32 = 16_384;
/// Maximum decoded pixel allocation in bytes (200 MiB), covering 48 MP phone photos while
/// blocking decompression bombs.
const MAX_DECODE_BYTES: u64 = 200 * 1024 * 1024;
/// Longer side of a generated thumbnail, in pixels.
const THUMBNAIL_MAX_SIDE: u32 = 720;
/// How long an upload waits for its thumbnail before returning without it.
pub(crate) const THUMBNAIL_WAIT: Duration = Duration::from_secs(5);
/// How many thumbnails may decode at once on this server.
pub const MAX_THUMBNAIL_JOBS: usize = 2;
/// How long unshared uploads survive before the sweep removes them.
pub(crate) const UNSHARED_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// How long stored bytes may wait for the row that holds them before the sweep removes them. Longer
/// than any upload should take.
const CLAIM_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// How often the background sweep runs.
const SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Rows processed per batch during a sweep.
const SWEEP_BATCH: i64 = 100;

/// The RPC methods of [`rivet_core::file`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(list).on(delete).on(rename)
}

/// The plain HTTP routes for streaming uploads and downloads.
pub fn http_routes() -> Router<App> {
    Router::new()
        // Streaming upload enforces `app.max_file_bytes` itself, not Axum's 2 MiB default.
        .route("/files", post(upload).layer(DefaultBodyLimit::disable()))
        .route("/files/{id}", get(download))
        .route("/files/{id}/thumbnail", get(thumbnail))
}

/// A file row shaped for [`File`].
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct FileRow {
    /// File identifier.
    id: FileId,
    /// Display name chosen by the uploader.
    name: String,
    /// Size in bytes.
    size: i64,
    /// MIME type sniffed from the file's bytes.
    media_type: String,
    /// Coarse category derived from `media_type`.
    kind: FileKind,
    /// Image width after EXIF rotation, in pixels.
    width: Option<i32>,
    /// Image height after EXIF rotation, in pixels.
    height: Option<i32>,
    /// Whether a thumbnail is ready in storage.
    has_thumbnail: bool,
    /// Member who uploaded the file.
    uploaded_by: MemberId,
    /// When the upload completed.
    created_at: jiff_sqlx::Timestamp,
}

impl From<FileRow> for File {
    fn from(row: FileRow) -> Self {
        Self {
            id: row.id,
            name: row.name,
            size: row.size,
            media_type: row.media_type,
            kind: row.kind,
            width: row.width,
            height: row.height,
            has_thumbnail: row.has_thumbnail,
            uploaded_by: row.uploaded_by,
            created_at: row.created_at.to_jiff(),
        }
    }
}

/// A file row with its storage keys and sharing state.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredFile {
    /// File identifier.
    pub(crate) id: FileId,
    /// Member who uploaded the file.
    uploaded_by: MemberId,
    /// Message that carries this file, or `None` while unshared.
    message_id: Option<MessageId>,
    /// Channel the file is shared in, or `None` while unshared.
    channel_id: Option<ChannelId>,
    /// Display name used in `Content-Disposition`.
    name: String,
    /// Size of the original bytes.
    size: i64,
    /// Sniffed MIME type of the original bytes.
    media_type: String,
    /// Random object-storage key for the original bytes.
    storage_key: String,
    /// Random object-storage key for the generated thumbnail, if one exists.
    thumbnail_key: Option<String>,
    /// MIME type of the generated thumbnail, if one exists.
    thumbnail_media_type: Option<String>,
    /// Size in bytes of the generated thumbnail, if one exists.
    thumbnail_size: Option<i64>,
}

/// Query string on `POST /files`.
#[derive(Debug, Deserialize)]
struct UploadQuery {
    /// Optional filename; defaults to `"file"` when omitted.
    name: Option<String>,
}

/// Streams a file upload straight to storage, sniffs its type, and makes a thumbnail if it's an
/// image.
async fn upload(State(app): State<App>, mut actor: Actor, Query(query): Query<UploadQuery>, body: Body) -> Result<Json<File>> {
    actor.require_scope_for(BotScope::FilesWrite, "upload files")?;
    let name = match query.name {
        Some(raw) => clean_name(&raw)?,
        None => "file".to_owned(),
    };

    let key = Storage::new_key("blobs");
    claim_key(&app, &key).await?;
    let saved = match receive(&app, &key, body).await {
        Ok(received) => save(&app, &actor, &name, &key, &received).await,
        Err(error) => Err(error),
    };
    let file = match saved {
        Ok(file) => file,
        Err(error) => {
            release_key(&app, &key).await;
            return Err(error);
        }
    };

    if is_thumbnailable(&file.media_type) && u64::try_from(file.size).is_ok_and(|size| size <= MAX_THUMBNAIL_INPUT) {
        // `oneshot` sends back the updated `File` if the thumbnail finishes within `thumbnail_wait`;
        // if the timeout fires first, the spawned task still finishes and records it in the background.
        let (tx, rx) = oneshot::channel();
        tokio::spawn(generate_thumbnail(app.clone(), actor.workspace, file.id, key, tx));
        if let Ok(Ok(Some(updated))) = time::timeout(app.thumbnail_wait, rx).await {
            return Ok(Json(updated));
        }
    }

    Ok(Json(file))
}

/// What [`receive`] learned about an upload while it stored the bytes.
struct Received {
    /// How many bytes arrived.
    size: u64,
    /// The first [`SNIFF_BYTES`] of them, or all when there are fewer.
    head: Vec<u8>,
}

/// Streams `body` to storage under `key`. Nothing is readable there until all of it has arrived.
async fn receive(app: &App, key: &str, body: Body) -> Result<Received> {
    let mut writer = app.storage.start_upload(key)?;
    let mut stream = body.into_data_stream();
    let mut head = Vec::with_capacity(SNIFF_BYTES);
    let mut size: u64 = 0;

    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                writer.abort().await;
                tracing::debug!(%error, "upload stream ended early");
                return Err(ApiError::invalid("The upload was interrupted.").into());
            }
        };
        let next_size = size.saturating_add(chunk.len() as u64);
        if next_size > app.max_file_bytes {
            writer.abort().await;
            return Err(too_large(app.max_file_bytes).into());
        }
        size = next_size;
        if head.len() < SNIFF_BYTES {
            let take = (SNIFF_BYTES - head.len()).min(chunk.len());
            head.extend_from_slice(&chunk[..take]);
        }
        if let Err(error) = writer.write(chunk).await {
            writer.abort().await;
            return Err(error.into());
        }
    }
    writer.finish().await?;
    Ok(Received { size, head })
}

/// Adds the row for bytes that are already in storage. It logs no event, because only the uploader
/// can see a file that isn't shared, and the answer tells them.
async fn save(app: &App, actor: &Actor, name: &str, key: &str, received: &Received) -> Result<File> {
    let size = i64::try_from(received.size).map_err(|_| too_large(app.max_file_bytes))?;
    let (media_type, kind) = sniff(&received.head);

    let (mut change, actor) = Change::begin(app, *actor).await?;
    let row: FileRow = sqlx::query_as(
        "insert into files (id, workspace_id, uploaded_by, name, size, media_type, kind, storage_key)
         values ($1, $2, $3, $4, $5, $6, $7, $8)
         returning id, name, size, media_type, kind, width, height,
                   thumbnail_key is not null as has_thumbnail, uploaded_by, created_at",
    )
    .bind(FileId::new())
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(name)
    .bind(size)
    .bind(media_type)
    .bind(kind)
    .bind(key)
    .fetch_one(change.db())
    .await?;
    if !keep_key(change.db(), key).await? {
        return Err(ApiError::invalid("The upload took too long. Try again.").into());
    }
    change.commit().await?;
    Ok(row.into())
}

/// Records that bytes are about to be stored under `key`, before any are. If nothing
/// [keeps](keep_key) them within [`CLAIM_TTL`], the sweep removes them, even when this server has
/// stopped meanwhile.
pub(crate) async fn claim_key(app: &App, key: &str) -> Result<()> {
    sqlx::query("insert into storage_deletions (storage_key, retry_after) values ($1, now() + make_interval(secs => $2))")
        .bind(key)
        .bind(CLAIM_TTL.as_secs_f64())
        .execute(&app.db)
        .await?;
    Ok(())
}

/// Takes back the claim on `key`, in the transaction that adds the row holding it. Returns `false`
/// when the claim has run out, because the sweep may be removing the bytes at this moment.
pub(crate) async fn keep_key(db: &mut PgConnection, key: &str) -> Result<bool> {
    // The sweep moves `retry_after` when it takes a key, and so does `release_key`. Only a claim
    // that neither has touched still matches.
    let kept = sqlx::query("delete from storage_deletions where storage_key = $1 and retry_after = created_at + make_interval(secs => $2)")
        .bind(key)
        .bind(CLAIM_TTL.as_secs_f64())
        .execute(db)
        .await?;
    Ok(kept.rows_affected() == 1)
}

/// Gives a claimed key to the next sweep. The bytes aren't removed here: when a commit fails because
/// the connection broke, the row may be saved all the same. The claim is then gone, and this does
/// nothing.
pub(crate) async fn release_key(app: &App, key: &str) {
    if let Err(error) =
        sqlx::query("update storage_deletions set retry_after = now() where storage_key = $1").bind(key).execute(&app.db).await
    {
        tracing::warn!(%error, key, "couldn't release a storage key; the sweep takes it when its claim runs out");
    }
}

/// Builds the error returned when an upload crosses `limit` bytes.
fn too_large(limit: u64) -> ApiError {
    if limit >= 1024 * 1024 {
        ApiError::invalid(format!("That file is too large. The limit is {} MB.", limit / (1024 * 1024)))
    } else {
        ApiError::invalid(format!("That file is too large. The limit is {limit} bytes."))
    }
}

/// Makes and records the thumbnail of an uploaded image, then sends `done` the updated file, or
/// `None` when there's no thumbnail.
async fn generate_thumbnail(app: App, workspace: WorkspaceId, id: FileId, storage_key: String, done: oneshot::Sender<Option<File>>) {
    let _worker_guard = app.drain.track_worker();
    // Do not start queued thumbnail work after shutdown enters `Stopping`; an already-acquired
    // thumbnail finishes cleanly so owning and forwarded messages receive their update.
    let permit = tokio::select! {
        biased;
        () = app.drain.wait_stopping() => {
            let _ = done.send(None);
            return;
        }
        acquired = app.thumbnail_slots.clone().acquire_owned() => match acquired {
            Ok(permit) => permit,
            Err(_) => {
                let _ = done.send(None);
                return;
            }
        }
    };
    let _permit = permit;
    let span = tracing::info_span!("worker.run", worker = Worker::Thumbnails.as_str());
    let file = match store_thumbnail(&app, workspace, id, &storage_key).instrument(span).await {
        Ok(file) => {
            app.metrics.record_worker_run(Worker::Thumbnails, true);
            file
        }
        Err(error) => {
            app.metrics.record_worker_run(Worker::Thumbnails, false);
            tracing::warn!(%error, "couldn't make a thumbnail");
            None
        }
    };
    // The upload may have stopped waiting, and then nobody receives this.
    let _ = done.send(file);
}

/// Decodes an uploaded image on a blocking thread, stores its thumbnail, and updates the row.
/// Returns `None` when the image has no usable thumbnail or the file may no longer change.
async fn store_thumbnail(app: &App, workspace: WorkspaceId, id: FileId, storage_key: &str) -> Result<Option<File>> {
    let Some(bytes) = app.storage.get_bytes(storage_key).await? else {
        return Ok(None);
    };
    // Image decoding and resizing are CPU-heavy, so `spawn_blocking` moves them off Tokio's
    // async worker threads.
    let Some(made) = task::spawn_blocking(move || make_thumbnail(&bytes)).await.context("the thumbnail task stopped")? else {
        return Ok(None);
    };

    let key = Storage::new_key("thumbs");
    claim_key(app, &key).await?;
    let recorded = match app.storage.put(&key, made.bytes.clone()).await {
        Ok(()) => record_thumbnail(app, workspace, id, &key, &made).await,
        Err(error) => Err(error.into()),
    };
    if !matches!(recorded, Ok(Some(_))) {
        release_key(app, &key).await;
    }
    recorded
}

/// Records a finished thumbnail on `id`, and tells the channel when the file is shared. Returns
/// `None`, with nothing changed, when the file is gone or its channel is archived.
async fn record_thumbnail(app: &App, workspace: WorkspaceId, id: FileId, key: &str, made: &Thumbnail) -> Result<Option<File>> {
    /// Updated file row paired with the message carrying it, if attached.
    #[derive(sqlx::FromRow)]
    struct Updated {
        /// Public fields of the updated file.
        #[sqlx(flatten)]
        file: FileRow,
        /// Message that carries the file, if any.
        message_id: Option<MessageId>,
    }

    let size = i64::try_from(made.bytes.len()).context("the thumbnail is too large")?;
    // The change holds the workspace, so the file can't be shared, and its channel can't be
    // archived, between this update and the commit.
    let mut change = Change::begin_background(app, workspace).await?;
    let updated: Option<Updated> = sqlx::query_as(
        "update files
            set width = $2, height = $3, thumbnail_key = $4, thumbnail_media_type = $5, thumbnail_size = $6
          where id = $1
            and not exists(select from channels c where c.id = files.channel_id and c.archived_at is not null)
         returning id, name, size, media_type, kind, width, height,
                   thumbnail_key is not null as has_thumbnail, uploaded_by, created_at, message_id",
    )
    .bind(id)
    .bind(made.width)
    .bind(made.height)
    .bind(key)
    .bind(made.media_type)
    .bind(size)
    .fetch_optional(change.db())
    .await?;
    let Some(updated) = updated else {
        return Ok(None);
    };
    if !keep_key(change.db(), key).await? {
        return Ok(None);
    }
    let forwarded_msgs: Vec<MessageId> =
        sqlx::query_scalar("select distinct message_id from forwarded_files where file_id = $1 order by message_id")
            .bind(id)
            .fetch_all(change.db())
            .await?;
    notify_file_messages(&mut change, updated.message_id, &forwarded_msgs).await?;
    change.commit().await?;
    Ok(Some(updated.file.into()))
}

/// Logs [`Event::MessageUpdated`] for the file's owning message and every forwarded message referencing it.
async fn notify_file_messages(change: &mut Change, primary: Option<MessageId>, forwarded: &[MessageId]) -> Result<()> {
    if let Some(message_id) = primary {
        let message = messages::fetch(change.db(), message_id).await?;
        change.log(Audience::Channel(message.channel), &Event::MessageUpdated { message }).await?;
    }
    for &message_id in forwarded {
        if Some(message_id) == primary {
            continue;
        }
        let message = messages::fetch(change.db(), message_id).await?;
        change.log(Audience::Channel(message.channel), &Event::MessageUpdated { message }).await?;
    }
    Ok(())
}

/// Output of [`make_thumbnail`].
pub(crate) struct Thumbnail {
    /// Original image width after EXIF rotation, in pixels.
    pub(crate) width: i32,
    /// Original image height after EXIF rotation, in pixels.
    pub(crate) height: i32,
    /// Encoded thumbnail bytes.
    pub(crate) bytes: Bytes,
    /// MIME type of `bytes` (`image/jpeg` or `image/png`).
    pub(crate) media_type: &'static str,
}

/// Decodes a raster image with strict size and memory limits, applies EXIF orientation, and scales
/// it to fit within [`THUMBNAIL_MAX_SIDE`] pixels on its longer side.
pub(crate) fn make_thumbnail(bytes: &[u8]) -> Option<Thumbnail> {
    let mut limits = Limits::no_limits();
    limits.max_image_width = Some(MAX_IMAGE_SIDE);
    limits.max_image_height = Some(MAX_IMAGE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_BYTES);

    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?;
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    let (raw_w, raw_h) = decoder.dimensions();
    if raw_w == 0 || raw_h == 0 || raw_w > MAX_IMAGE_SIDE || raw_h > MAX_IMAGE_SIDE || decoder.total_bytes() > MAX_DECODE_BYTES {
        return None;
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);

    let width = i32::try_from(image.width()).ok()?;
    let height = i32::try_from(image.height()).ok()?;
    let resized = if image.width() > THUMBNAIL_MAX_SIDE || image.height() > THUMBNAIL_MAX_SIDE {
        image.thumbnail(THUMBNAIL_MAX_SIDE, THUMBNAIL_MAX_SIDE)
    } else {
        image
    };

    let mut out = Vec::new();
    let media_type = if resized.color().has_alpha() {
        resized.write_to(&mut Cursor::new(&mut out), ImageFormat::Png).ok()?;
        "image/png"
    } else {
        let rgb = resized.to_rgb8();
        let mut encoder = JpegEncoder::new_with_quality(&mut out, 82);
        encoder.encode_image(&rgb).ok()?;
        "image/jpeg"
    };
    Some(Thumbnail { width, height, bytes: Bytes::from(out), media_type })
}

/// Downloads a file's bytes, supporting `Range` requests and `If-None-Match`.
async fn download(State(app): State<App>, mut actor: Actor, Path(id): Path<FileId>, headers: HeaderMap) -> Result<Response> {
    actor.require_scope_for(BotScope::FilesRead, "download files")?;
    let file = load_readable(&app, actor, id).await?;
    let size = u64::try_from(file.size).unwrap_or_default();
    let inline = is_inline_safe(&file.media_type);
    let disposition = content_disposition(&file.name, inline);
    let etag = file_etag(file.id, &file.name, false);
    serve_object(&app.storage, &file.storage_key, size, &file.media_type, &disposition, &etag, &headers).await
}

/// Downloads an image file's thumbnail.
async fn thumbnail(State(app): State<App>, mut actor: Actor, Path(id): Path<FileId>, headers: HeaderMap) -> Result<Response> {
    actor.require_scope_for(BotScope::FilesRead, "download file thumbnails")?;
    let file = load_readable(&app, actor, id).await?;
    let (Some(key), Some(media_type), Some(size)) = (file.thumbnail_key, file.thumbnail_media_type, file.thumbnail_size) else {
        return Err(ApiError::not_found("That file has no thumbnail.").into());
    };
    let size = u64::try_from(size).unwrap_or_default();
    let disposition = content_disposition(&file.name, true);
    let etag = file_etag(file.id, &file.name, true);
    serve_object(&app.storage, &key, size, &media_type, &disposition, &etag, &headers).await
}

/// Loads a file if `actor` may read it, using a repeatable-read snapshot so actor refresh, file
/// lookup, and channel access checks see one moment of the database.
async fn load_readable(app: &App, actor: Actor, id: FileId) -> Result<StoredFile> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    let file = load_readable_in(&mut tx, &actor, id).await?;
    tx.commit().await?;
    Ok(file)
}

/// Loads one authorized file for details, download or thumbnail access.
///
/// # Errors
///
/// Returns a database error or `NotFound` if the file is absent or inaccessible.
pub(crate) async fn load_readable_in(db: &mut PgConnection, actor: &Actor, id: FileId) -> Result<StoredFile> {
    readable_files(db, actor, &[id], false).await?.pop().ok_or_else(|| ApiError::not_found("That file doesn't exist.").into())
}

/// Checks file access in one statement. Editors lock readable rows until they save the grants.
///
/// The same channel rules apply to an original message, to each forward and to each app message
/// that shows the file. A private upload stays with its uploader unless a workspace icon, a list
/// or a canvas grants access.
///
/// # Errors
///
/// Returns a database error if the lookup or lock fails.
pub(crate) async fn readable_files(db: &mut PgConnection, actor: &Actor, ids: &[FileId], lock: bool) -> Result<Vec<StoredFile>> {
    let mut query = sqlx::QueryBuilder::new(
        "select f.id, f.uploaded_by, f.message_id, f.channel_id, f.name, f.size, f.media_type,
                f.storage_key, f.thumbnail_key, f.thumbnail_media_type, f.thumbnail_size
           from files f
          where f.id = any(",
    );
    query
        .push_bind(ids)
        .push(") and f.workspace_id = ")
        .push_bind(actor.workspace)
        .push(" and ((f.channel_id is null and (f.uploaded_by = ")
        .push_bind(actor.member)
        .push(
            " or exists (select from workspaces w where w.id=f.workspace_id and w.icon_file_id=f.id)))
              or exists (
                  select from (
                      select f.channel_id
                      union all
                      select ff.channel_id from forwarded_files ff
                       where ff.file_id=f.id and ff.workspace_id=f.workspace_id
                      union all
                      select mbf.channel_id from message_block_files mbf
                       where mbf.file_id=f.id and mbf.workspace_id=f.workspace_id
                  ) source
                  join channels ch on ch.id=source.channel_id and ch.workspace_id=f.workspace_id
                  where (exists(select from channel_members cm where cm.channel_id=ch.id and cm.member_id=",
        )
        .push_bind(actor.member)
        .push(") or (ch.kind='public' and ")
        .push_bind(actor.can_read_public_channels())
        .push(
            ")))
              or exists (select from list_item_values v
                           join lists l on l.id=v.list_id and l.workspace_id=v.workspace_id
                          where v.file_id=f.id and v.workspace_id=f.workspace_id and ",
        );
    crate::lists::push_readable_list(&mut query, actor);
    query.push(
        ")
              or exists (select from canvas_files cf join canvases c on c.id=cf.canvas_id
                          where cf.file_id=f.id and ",
    );
    crate::canvases::push_readable_canvas(&mut query, actor, "c");
    query.push("))");
    if lock {
        // A stable lock order prevents two simultaneous embeds from deadlocking.
        query.push(" order by f.id for key share of f");
    }
    Ok(query.build_query_as().fetch_all(db).await?)
}

/// Refuses to change a file that's shared in an archived channel, whose messages can't change either.
///
/// Call it after [`load_readable_in`], which has checked that `actor` may see the file.
async fn refuse_if_archived(db: &mut PgConnection, file: &StoredFile) -> Result<()> {
    // An upload that isn't shared yet (or was detached after its original was deleted) has no owning channel.
    let Some(channel) = file.channel_id else { return Ok(()) };
    let archived: bool =
        sqlx::query_scalar("select archived_at is not null from channels where id = $1").bind(channel).fetch_one(db).await?;
    if archived {
        return Err(ApiError::forbidden("That channel is archived, so its files can't be changed.").into());
    }
    Ok(())
}

/// Streams an object from storage with security headers, private caching, ETag and Range support.
pub(crate) async fn serve_object(
    storage: &Storage,
    key: &str,
    size: u64,
    media_type: &str,
    disposition: &str,
    etag: &str,
    request_headers: &HeaderMap,
) -> Result<Response> {
    let mut headers = HeaderMap::new();
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox; default-src 'none'"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("private, max-age=3600"));
    headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(value) = HeaderValue::from_str(etag) {
        headers.insert(ETAG, value);
    }
    if let Ok(value) = HeaderValue::from_str(media_type) {
        headers.insert(CONTENT_TYPE, value);
    }
    if let Ok(value) = HeaderValue::from_str(disposition) {
        headers.insert(CONTENT_DISPOSITION, value);
    }

    if let Some(if_none_match) = request_headers.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok())
        && etag_matches(if_none_match, etag)
    {
        return Ok((StatusCode::NOT_MODIFIED, headers).into_response());
    }

    let range = request_headers.get(RANGE).and_then(|v| v.to_str().ok()).and_then(|raw| parse_range(raw, size));
    match range {
        Some(ByteRange::Unsatisfiable) => {
            if let Ok(value) = HeaderValue::from_str(&format!("bytes */{size}")) {
                headers.insert(CONTENT_RANGE, value);
            }
            Ok((StatusCode::RANGE_NOT_SATISFIABLE, headers).into_response())
        }
        Some(ByteRange::Satisfiable(start, end)) => {
            let Some(stream) = storage.get_stream(key, Some(start..(end + 1))).await? else {
                return Err(ApiError::not_found("That file doesn't exist.").into());
            };
            let len = end - start + 1;
            if let Ok(value) = HeaderValue::from_str(&format!("bytes {start}-{end}/{size}")) {
                headers.insert(CONTENT_RANGE, value);
            }
            if let Ok(value) = HeaderValue::from_str(&len.to_string()) {
                headers.insert(CONTENT_LENGTH, value);
            }
            Ok((StatusCode::PARTIAL_CONTENT, headers, Body::from_stream(stream)).into_response())
        }
        None => {
            let Some(stream) = storage.get_stream(key, None).await? else {
                return Err(ApiError::not_found("That file doesn't exist.").into());
            };
            if let Ok(value) = HeaderValue::from_str(&size.to_string()) {
                headers.insert(CONTENT_LENGTH, value);
            }
            Ok((StatusCode::OK, headers, Body::from_stream(stream)).into_response())
        }
    }
}

/// Escapes PostgreSQL `ILIKE` wildcard characters (`\`, `%`, `_`) and wraps `input` in `%…%`
/// for a case-insensitive substring match.
fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('%');
    for ch in input.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('%');
    out
}

/// Lists shared files in channels the caller may read, filtered and paged newest first.
async fn list(app: App, actor: Actor, req: List) -> Result<ListOutput> {
    /// File row paired with the readable channel and message where it was shared.
    #[derive(Debug, sqlx::FromRow)]
    struct ListedFileRow {
        /// Public fields of the file.
        #[sqlx(flatten)]
        file: FileRow,
        /// Channel where the file is readable.
        channel_id: Option<ChannelId>,
        /// Message carrying or forwarding the file.
        message_id: Option<MessageId>,
        /// Thread root when shared in a thread reply.
        thread_id: Option<MessageId>,
        /// Workspace sequence number of `message_id`.
        seq: Option<EventSeq>,
    }

    let pattern = match req.query.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
        Some(raw) => {
            if raw.contains('\0') {
                return Err(ApiError::invalid("Search text can't contain null bytes.").into());
            }
            if raw.chars().count() > MAX_NAME {
                return Err(ApiError::invalid(format!("Search text can be up to {MAX_NAME} characters.")).into());
            }
            Some(escape_like(raw))
        }
        None => None,
    };

    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    if let Some(channel) = req.channel {
        access(&mut tx, &actor, channel).await?;
    }
    let sees_public = actor.can_read_public_channels();
    let mut rows: Vec<ListedFileRow> = sqlx::query_as(
        "with candidates as (
             (
                 select f.id, f.name, f.size, f.media_type, f.kind, f.width, f.height,
                        f.thumbnail_key is not null as has_thumbnail, f.uploaded_by, f.created_at,
                        f.channel_id, f.message_id, m.thread_id, m.seq,
                        0::smallint as source_rank, f.message_id as source_msg
                   from files f
                   join channels c on c.id = f.channel_id
                   left join messages m on m.id = f.message_id
                  where f.workspace_id = $1
                    and f.channel_id is not null
                    and (
                        exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $2)
                        or (c.kind = 'public' and $3)
                    )
                    and ($4::uuid is null or f.channel_id = $4)
                    and ($5::uuid is null or f.uploaded_by = $5)
                    and ($6::text is null or f.kind = $6)
                    and ($7::text is null or f.name ilike $7 escape '\\')
                    and ($8::uuid is null or f.id < $8)
                  order by f.id desc
                  limit $9
             )
             union all
             (
                 select distinct on (ff.file_id)
                        f.id, ff.name, f.size, f.media_type, f.kind, f.width, f.height,
                        f.thumbnail_key is not null as has_thumbnail, f.uploaded_by, f.created_at,
                        ff.channel_id, ff.message_id, m.thread_id, m.seq,
                        1::smallint as source_rank, ff.message_id as source_msg
                   from forwarded_files ff
                   join files f on f.id = ff.file_id
                   join channels c on c.id = ff.channel_id
                   left join messages m on m.id = ff.message_id
                  where ff.workspace_id = $1
                    and (
                        exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $2)
                        or (c.kind = 'public' and $3)
                    )
                    and ($4::uuid is null or ff.channel_id = $4)
                    and ($5::uuid is null or f.uploaded_by = $5)
                    and ($6::text is null or f.kind = $6)
                    and ($7::text is null or ff.name ilike $7 escape '\\')
                    and ($8::uuid is null or ff.file_id < $8)
                  order by ff.file_id desc, ff.message_id desc
                  limit $9
             )
         )
         select distinct on (id)
                id, name, size, media_type, kind, width, height, has_thumbnail, uploaded_by, created_at,
                channel_id, message_id, thread_id, seq
           from candidates
          order by id desc, source_rank asc, source_msg desc
          limit $9",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(sees_public)
    .bind(req.channel)
    .bind(req.from)
    .bind(req.kind)
    .bind(pattern)
    .bind(req.after)
    .bind(PAGE as i64 + 1)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let more = rows.len() > PAGE;
    rows.truncate(PAGE);
    let next = rows.last().filter(|_| more).map(|r| r.file.id);
    let mut files = Vec::with_capacity(rows.len());
    let mut shares = Vec::with_capacity(rows.len());
    for row in rows {
        let file: File = row.file.into();
        if let (Some(channel), Some(message)) = (row.channel_id, row.message_id) {
            shares.push(FileShare { file: file.id, channel, message, thread: row.thread_id, seq: row.seq });
        }
        files.push(file);
    }
    Ok(ListOutput { files, next, shares })
}

/// Deletes a file (its uploader's own, or anyone's for an admin) and removes its bytes after commit.
async fn delete(app: App, actor: Actor, req: Delete) -> Result<Empty> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let file = load_readable_in(change.db(), &actor, req.file).await?;
    if file.uploaded_by != actor.member && actor.role < Role::Admin {
        return Err(ApiError::forbidden("You can only delete your own files.").into());
    }
    let is_icon: bool = sqlx::query_scalar("select exists(select from workspaces where id = $1 and icon_file_id = $2)")
        .bind(actor.workspace)
        .bind(file.id)
        .fetch_one(change.db())
        .await?;
    if is_icon {
        return Err(ApiError::conflict("Remove this image as the workspace icon before deleting it.").into());
    }
    refuse_if_archived(change.db(), &file).await?;
    let affected_scheduled = scheduled::ids_using_file(change.db(), actor.workspace, file.id).await?;
    // Preserve the file in the hold vault before deleting its row when an active hold covers it,
    // so `files_queue_deletions` keeps the stored bytes intact.
    compliance::preserve_file_on_delete(&mut change, actor.workspace, file.id, app.now()).await?;

    // Collect forwarded messages before deleting `file` cascades their `forwarded_files` rows.
    let forwarded_msgs: Vec<MessageId> =
        sqlx::query_scalar("select distinct message_id from forwarded_files where file_id = $1 order by message_id")
            .bind(file.id)
            .fetch_all(change.db())
            .await?;
    // A single file can appear in several cells on the same item.
    let affected_items = sqlx::query_as(
        "select distinct list_id, item_id from list_item_values
          where workspace_id = $1 and file_id = $2 order by list_id, item_id",
    )
    .bind(actor.workspace)
    .bind(file.id)
    .fetch_all(change.db())
    .await?;
    // Read keys from the deleted row so a concurrent thumbnail update can't be missed.
    let (storage_key, thumbnail_key): (String, Option<String>) =
        sqlx::query_as("delete from files where id = $1 returning storage_key, thumbnail_key").bind(file.id).fetch_one(change.db()).await?;

    let mut keys = vec![storage_key];
    if let Some(thumb) = thumbnail_key {
        keys.push(thumb);
    }
    let keys = compliance::unheld_storage_keys(change.db(), keys).await?;

    notify_file_messages(&mut change, file.message_id, &forwarded_msgs).await?;
    crate::lists::announce_file_deleted(&mut change, &affected_items).await?;
    if !affected_scheduled.is_empty() {
        let now = reminders::pg_timestamp(app.now())?;
        scheduled::on_file_deleted(&mut change, &affected_scheduled, now).await?;
    }
    change.commit().await?;

    purge_keys(&app, keys).await;
    Ok(Empty {})
}

/// Renames a file (its uploader's own, or anyone's for an admin) and notifies its channel if shared.
async fn rename(app: App, actor: Actor, req: Rename) -> Result<File> {
    let name = clean_name(&req.name)?;
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let file = load_readable_in(change.db(), &actor, req.file).await?;
    if file.uploaded_by != actor.member && actor.role < Role::Admin {
        return Err(ApiError::forbidden("You can only rename your own files.").into());
    }
    refuse_if_archived(change.db(), &file).await?;
    let updated: FileRow = sqlx::query_as(
        "update files set name = $2 where id = $1
         returning id, name, size, media_type, kind, width, height,
                   thumbnail_key is not null as has_thumbnail, uploaded_by, created_at",
    )
    .bind(file.id)
    .bind(&name)
    .fetch_one(change.db())
    .await?;
    // Earlier forwards keep their snapshotted file name, so only the owning message changes.
    if file.name != name
        && let Some(message_id) = file.message_id
    {
        let message = messages::fetch(change.db(), message_id).await?;
        change.log(Audience::Channel(message.channel), &Event::MessageUpdated { message }).await?;
    }
    change.commit().await?;
    Ok(updated.into())
}

/// Removes storage keys after their database transaction has committed. Any key whose removal fails
/// stays in `storage_deletions` (queued by the delete trigger on `files`) for the sweep to retry.
pub(crate) async fn purge_keys(app: &App, keys: Vec<String>) {
    for key in keys {
        match app.storage.delete(&key).await {
            Ok(()) => {
                if let Err(error) = sqlx::query("delete from storage_deletions where storage_key = $1").bind(&key).execute(&app.db).await {
                    tracing::warn!(%error, key, "couldn't clear completed storage deletion");
                }
            }
            Err(error) => tracing::warn!(%error, key, "couldn't remove file bytes; sweep will retry"),
        }
    }
}

/// What one run of [`sweep_once`] cleaned up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Unshared uploads removed from the database.
    pub expired_files: u64,
    /// Objects removed from storage.
    pub removed_objects: u64,
}

/// Removes unshared uploads older than `unshared_older_than` and deletes pending storage keys.
/// Safe to run on several servers at once.
///
/// It doesn't go through a [`Change`]. It spans all workspaces, nobody is told that an unshared
/// upload expired, and the lock on each row stops `messages.post` from sharing it meanwhile.
///
/// # Errors
///
/// When the database fails. Storage failures leave their keys queued for a later sweep.
pub async fn sweep_once(db: &PgPool, storage: &Storage, unshared_older_than: Duration) -> Result<SweepReport> {
    sweep_once_inner(db, storage, unshared_older_than, None, None).await
}

/// Inner implementation of [`sweep_once`] that also updates `files_sweep` backlog age and stops
/// cleanly between batches when `drain` enters `Stopping`.
async fn sweep_once_inner(
    db: &PgPool,
    storage: &Storage,
    unshared_older_than: Duration,
    metrics: Option<&Metrics>,
    drain: Option<&Drain>,
) -> Result<SweepReport> {
    let mut report = SweepReport::default();
    let age_secs = unshared_older_than.as_secs_f64();

    if let Some(metrics) = metrics {
        // Indexed lookup on `storage_deletions_retry` covers pending deletions for files,
        // thumbnails, and custom emoji without adding load to scrapes.
        let oldest_due_secs: Option<f64> = sqlx::query_scalar(
            "select extract(epoch from (now() - min(retry_after)))::float8 from storage_deletions where retry_after <= now()",
        )
        .fetch_one(db)
        .await?;
        let due_age = oldest_due_secs.filter(|s| s.is_finite() && *s > 0.0).map(Duration::from_secs_f64).unwrap_or(Duration::ZERO);
        metrics.set_worker_oldest_due_age(Worker::FilesSweep, due_age);
    }

    loop {
        if drain.is_some_and(Drain::is_stopping) {
            return Ok(report);
        }
        // Run preservation and deletion in one transaction across two statements so the
        // `files_queue_deletions` trigger sees any newly inserted `preserved_files` rows.
        let mut tx = db.begin().await?;
        let locked: Vec<FileId> = sqlx::query_scalar(
            "select id
               from files
              where message_id is null
                and not exists (select from scheduled_message_files smf where smf.file_id = files.id)
                and not exists (select from forwarded_files ff where ff.file_id = files.id)
                and not exists (select from message_block_files mbf where mbf.file_id = files.id)
                and not exists (select from list_item_values liv where liv.file_id = files.id)
                and not exists (select from canvas_files cf where cf.file_id = files.id)
                and created_at <= now() - make_interval(secs => $1)
                and not exists (select from workspaces w where w.icon_file_id = files.id)
              order by created_at
              limit $2
              for update skip locked",
        )
        .bind(age_secs)
        .bind(SWEEP_BATCH)
        .fetch_all(&mut *tx)
        .await?;
        if locked.is_empty() {
            tx.rollback().await?;
            break;
        }
        // A canvas, list or app message can start to use a file between the first statement's
        // snapshot and its row lock. This statement sees that commit, so the file stays.
        let expired: Vec<FileId> = sqlx::query_scalar(
            "select id
               from files
              where id = any($1)
                and not exists (select from canvas_files cf where cf.file_id = files.id)
                and not exists (select from list_item_values liv where liv.file_id = files.id)
                and not exists (select from message_block_files mbf where mbf.file_id = files.id)
              order by created_at",
        )
        .bind(&locked)
        .fetch_all(&mut *tx)
        .await?;
        // Generate UUIDv7 snapshot IDs in Rust so `preserved_files` stays time-ordered for paging.
        let snapshot_ids: Vec<rivet_core::PreservedFileId> = (0..expired.len()).map(|_| rivet_core::PreservedFileId::new()).collect();
        sqlx::query(
            "insert into preserved_files (
                 id, workspace_id, file_id, message_id, channel_id, author_id, uploaded_by,
                 name, size, media_type, kind, width, height,
                 storage_key, thumbnail_key, thumbnail_media_type, thumbnail_size,
                 file_created_at, reason, captured_at
             )
             select batch.snapshot_id, f.workspace_id, f.id, null, null, f.uploaded_by, f.uploaded_by,
                    f.name, f.size, f.media_type, f.kind, f.width, f.height,
                    f.storage_key, f.thumbnail_key, f.thumbnail_media_type, f.thumbnail_size,
                    f.created_at, 'expired', now()
               from unnest($1::uuid[], $2::uuid[]) as batch(file_id, snapshot_id)
               join files f on f.id = batch.file_id
              where exists (
                    select 1 from legal_holds h
                     where h.workspace_id = f.workspace_id
                       and h.released_at is null
                       and h.target_kind = 'member'
                       and h.target_id = f.uploaded_by
                )",
        )
        .bind(&expired)
        .bind(&snapshot_ids)
        .execute(&mut *tx)
        .await?;
        let removed: i64 =
            sqlx::query_scalar("with removed as (delete from files where id = any($1) returning 1) select count(*) from removed")
                .bind(&expired)
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        report.expired_files += u64::try_from(removed).unwrap_or_default();
        if locked.len() < SWEEP_BATCH as usize {
            break;
        }
    }

    loop {
        if drain.is_some_and(Drain::is_stopping) {
            return Ok(report);
        }
        let claimed: Vec<String> = sqlx::query_scalar(
            "update storage_deletions
                set retry_after = now() + interval '5 minutes'
              where storage_key in (
                  select storage_key
                    from storage_deletions sd
                   where sd.retry_after <= now()
                     and not exists (
                         select 1 from files f
                          where f.storage_key = sd.storage_key or f.thumbnail_key = sd.storage_key
                     )
                     and not exists (
                         select 1 from preserved_files pf
                          where pf.storage_key = sd.storage_key or pf.thumbnail_key = sd.storage_key
                     )
                     and not exists (select from app_block_images where storage_key = sd.storage_key)
                     and not exists (
                         select 1 from workspace_exports we
                          where we.storage_key = sd.storage_key
                     )
                     and not exists (
                         select 1 from workspace_imports wi
                          where wi.storage_key = sd.storage_key
                     )
                   order by sd.created_at
                   limit $1
                   for update skip locked
              )
             returning storage_key",
        )
        .bind(SWEEP_BATCH)
        .fetch_all(db)
        .await?;
        let count = claimed.len();
        for key in claimed {
            match storage.delete(&key).await {
                Ok(()) => {
                    sqlx::query("delete from storage_deletions where storage_key = $1").bind(&key).execute(db).await?;
                    report.removed_objects += 1;
                }
                Err(error) => tracing::warn!(%error, key, "sweep couldn't remove file bytes"),
            }
        }
        if count < usize::try_from(SWEEP_BATCH).unwrap_or(100) {
            break;
        }
    }

    Ok(report)
}

/// Periodically runs [`sweep_once`] in the background, stopping cleanly between sweeps on drain.
pub(crate) async fn run_sweep(db: PgPool, storage: Storage, metrics: Arc<Metrics>, drain: Arc<Drain>) {
    let _worker_guard = drain.track_worker();
    let mut ticks = time::interval(SWEEP_INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // Don't sweep immediately on boot while the server is still warming up.
    ticks.tick().await;
    loop {
        tokio::select! {
            biased;
            () = drain.wait_stopping() => return,
            _ = ticks.tick() => {}
        }
        if db.is_closed() || drain.is_stopping() {
            return;
        }
        let span = tracing::info_span!("worker.run", worker = Worker::FilesSweep.as_str());
        match sweep_once_inner(&db, &storage, UNSHARED_TTL, Some(&metrics), Some(&drain)).instrument(span).await {
            Ok(_) => metrics.record_worker_run(Worker::FilesSweep, true),
            Err(error) => {
                if db.is_closed() {
                    return;
                }
                metrics.record_worker_run(Worker::FilesSweep, false);
                tracing::warn!(%error, "file sweep failed");
            }
        }
    }
}

/// Infers a file's MIME type and [`FileKind`] from its leading bytes alone.
pub(crate) fn sniff(head: &[u8]) -> (&'static str, FileKind) {
    if let Some(kind) = infer::get(head) {
        let mime = kind.mime_type();
        return (mime, classify_mime(mime));
    }
    if is_plain_text(head) {
        return ("text/plain", FileKind::Text);
    }
    ("application/octet-stream", FileKind::Other)
}

/// Maps a sniffed MIME type to its coarse [`FileKind`].
fn classify_mime(mime: &str) -> FileKind {
    if matches!(
        mime,
        "image/png"
            | "image/jpeg"
            | "image/gif"
            | "image/webp"
            | "image/bmp"
            | "image/avif"
            | "image/tiff"
            | "image/vnd.microsoft.icon"
            | "image/x-icon"
            | "image/heif"
            | "image/heic"
    ) {
        FileKind::Image
    } else if mime.starts_with("video/") {
        FileKind::Video
    } else if mime.starts_with("audio/") {
        FileKind::Audio
    } else if mime == "application/pdf" {
        FileKind::Pdf
    } else if mime.starts_with("text/") || mime == "application/xml" {
        FileKind::Text
    } else {
        FileKind::Other
    }
}

/// Whether `media_type` is safe to show inline in a browser. Never SVG or HTML.
pub(crate) fn is_inline_safe(media_type: &str) -> bool {
    matches!(media_type, "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/bmp" | "image/avif" | "application/pdf")
        || media_type.starts_with("video/")
        || media_type.starts_with("audio/")
}

/// Whether the `image` crate features enabled here can decode and thumbnail this type.
pub(crate) fn is_thumbnailable(media_type: &str) -> bool {
    matches!(media_type, "image/png" | "image/jpeg" | "image/gif" | "image/webp")
}

/// Whether `head` is non-empty valid UTF-8 without control bytes (allowing a cut-off character at
/// the end of the sniff window).
fn is_plain_text(head: &[u8]) -> bool {
    if head.is_empty() {
        return false;
    }
    let text = match std::str::from_utf8(head) {
        Ok(s) => s,
        Err(err) if err.error_len().is_none() => match std::str::from_utf8(&head[..err.valid_up_to()]) {
            Ok(s) => s,
            Err(_) => return false,
        },
        Err(_) => return false,
    };
    !text.is_empty() && text.bytes().all(|b| b >= 0x20 || matches!(b, b'\t' | b'\n' | b'\r' | 0x0C))
}

/// Builds a `Content-Disposition` header value with an ASCII fallback and an RFC 5987 UTF-8 name.
/// Every byte in the output is printable ASCII, so header injection isn't possible.
pub(crate) fn content_disposition(name: &str, inline: bool) -> String {
    let kind = if inline { "inline" } else { "attachment" };
    let safe: String = name.chars().filter(|c| !c.is_control()).collect();
    let safe = if safe.is_empty() { "file" } else { safe.as_str() };

    let fallback: String =
        safe.chars().map(|c| if c.is_ascii() && !c.is_ascii_control() && !matches!(c, '"' | '\\' | ';') { c } else { '_' }).collect();

    let mut encoded = String::with_capacity(safe.len());
    for byte in safe.bytes() {
        if is_rfc5987_attr_char(byte) {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    format!("{kind}; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

/// Whether `byte` is allowed unescaped in an RFC 5987 `attr-char` parameter value.
fn is_rfc5987_attr_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~')
}

/// A quoted ETag derived from the file's ID and display name, so renaming busts caches while
/// keeping internal storage keys out of responses.
pub(crate) fn file_etag(id: FileId, name: &str, thumb: bool) -> String {
    let mut hasher = Sha256::new();
    hasher.update(id.0.as_bytes());
    hasher.update([u8::from(thumb)]);
    hasher.update(name.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(34);
    hex.push('"');
    for byte in &digest[..16] {
        let _ = write!(hex, "{byte:02x}");
    }
    hex.push('"');
    hex
}

/// Whether an `If-None-Match` header list matches `etag` (allowing weak `W/` tags or `*`).
fn etag_matches(header: &str, etag: &str) -> bool {
    header.split(',').any(|part| {
        let tag = part.trim();
        tag == "*" || tag == etag || tag.strip_prefix("W/") == Some(etag)
    })
}

/// Parsed single HTTP byte range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ByteRange {
    /// Inclusive bounds `start..=end`.
    Satisfiable(u64, u64),
    /// Syntactically valid range outside the file's size.
    Unsatisfiable,
}

/// Parses a single HTTP `Range: bytes=...` header against an object of `size` bytes.
fn parse_range(header: &str, size: u64) -> Option<ByteRange> {
    let spec = header.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    if start_s.is_empty() {
        let suffix: u64 = end_s.parse().ok()?;
        if suffix == 0 || size == 0 {
            return Some(ByteRange::Unsatisfiable);
        }
        Some(ByteRange::Satisfiable(size.saturating_sub(suffix), size - 1))
    } else if end_s.is_empty() {
        let start: u64 = start_s.parse().ok()?;
        if start >= size {
            return Some(ByteRange::Unsatisfiable);
        }
        Some(ByteRange::Satisfiable(start, size - 1))
    } else {
        let start: u64 = start_s.parse().ok()?;
        let end: u64 = end_s.parse().ok()?;
        if start > end || start >= size {
            return Some(ByteRange::Unsatisfiable);
        }
        Some(ByteRange::Satisfiable(start, end.min(size - 1)))
    }
}

/// Unit tests for file sniffing, header formatting, range parsing and thumbnail limits.
#[cfg(test)]
mod tests {
    use super::*;

    /// Sniffing classifies HTML, PDF, plain text and binary bytes accurately, keeping HTML/SVG off
    /// the inline allowlist.
    #[test]
    fn sniff_distinguishes_html_svg_text_and_binary() {
        assert_eq!(sniff(b"<!DOCTYPE html><script>alert(1)</script>"), ("text/html", FileKind::Text));
        assert!(!is_inline_safe("text/html"));
        assert!(!is_inline_safe("image/svg+xml"));
        assert_eq!(sniff(b"hello world\n"), ("text/plain", FileKind::Text));
        assert_eq!(sniff(b"%PDF-1.7\n"), ("application/pdf", FileKind::Pdf));
        assert!(is_inline_safe("application/pdf"));
        assert_eq!(sniff(&[0, 1, 2, 3, 255]), ("application/octet-stream", FileKind::Other));
    }

    /// `Content-Disposition` removes control characters and percent-encodes quotes and UTF-8.
    #[test]
    fn content_disposition_escapes_quotes_controls_and_unicode() {
        let header = content_disposition("say \"hi\"\r\nX-Bad: 1 🎉.txt", false);
        assert!(header.starts_with("attachment; "));
        assert!(!header.contains('\r') && !header.contains('\n'));
        assert!(header.contains("filename*=UTF-8''say%20%22hi%22X-Bad%3A%201%20%F0%9F%8E%89.txt"));
        assert!(HeaderValue::from_str(&header).is_ok());
    }

    /// Single-range parsing handles open, suffix, clamped, unsatisfiable and multi-range headers.
    #[test]
    fn range_parsing_covers_edges() {
        assert_eq!(parse_range("bytes=0-9", 100), Some(ByteRange::Satisfiable(0, 9)));
        assert_eq!(parse_range("bytes=90-200", 100), Some(ByteRange::Satisfiable(90, 99)));
        assert_eq!(parse_range("bytes=90-", 100), Some(ByteRange::Satisfiable(90, 99)));
        assert_eq!(parse_range("bytes=-10", 100), Some(ByteRange::Satisfiable(90, 99)));
        assert_eq!(parse_range("bytes=100-", 100), Some(ByteRange::Unsatisfiable));
        assert_eq!(parse_range("bytes=5-2", 100), Some(ByteRange::Unsatisfiable));
        assert_eq!(parse_range("bytes=-0", 100), Some(ByteRange::Unsatisfiable));
        assert_eq!(parse_range("bytes=0-1, 2-3", 100), None);
    }

    /// High-resolution phone photos up to 200 MiB decoded get thumbnails; larger ones are refused.
    #[test]
    fn phone_photo_over_64_mib_gets_thumbnail_and_over_200_mib_is_refused() {
        assert_eq!(MAX_THUMBNAIL_JOBS, 2);
        // 5000x4500 RGBA decodes to 90 MiB (> 64 MiB, < 200 MiB).
        let img = image::RgbaImage::from_pixel(5000, 4500, image::Rgba([20, 40, 60, 255]));
        let mut png = Vec::new();
        img.write_to(&mut Cursor::new(&mut png), ImageFormat::Png).unwrap();
        let thumb = make_thumbnail(&png).expect("a 22.5 MP photo should get a thumbnail");
        assert_eq!((thumb.width, thumb.height), (5000, 4500));
        let decoded = image::load_from_memory(&thumb.bytes).unwrap();
        assert_eq!(decoded.width().max(decoded.height()), THUMBNAIL_MAX_SIDE);

        // 7500x7500 RGBA decodes to 225 MiB (> 200 MiB) and must be refused.
        let huge = image::RgbaImage::from_pixel(7500, 7500, image::Rgba([1, 2, 3, 255]));
        let mut huge_png = Vec::new();
        huge.write_to(&mut Cursor::new(&mut huge_png), ImageFormat::Png).unwrap();
        assert!(make_thumbnail(&huge_png).is_none());
    }
}
