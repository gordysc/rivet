//! Safe background link previews, proxied preview images, and per-reader message link expansion.
//!
//! External URLs posted in messages are queued in Postgres (`link_fetch_jobs`) inside the message's
//! [`Change`] and fetched asynchronously by background workers outside any workspace lock. Results
//! and short-lived failures are cached per workspace in `link_cache`, which also holds time-bounded
//! leases so multiple servers never duplicate fetches or lose work when a server stops.
//!
//! The worker writes the queue, the cache and the stored images directly, without a [`Change`]. Nobody
//! sees those rows, and the lease or a row lock protects each one. Attaching a preview to a message
//! does use a [`Change`].
//!
//! Links to messages in the same workspace are never fetched over HTTP and never stored in events.
//! Instead, `messages.history` and `links.expand` resolve them per reader on read using the
//! reader's current channel permissions.

/// Pure IP address checks blocking private, loopback, metadata, and special-purpose ranges.
pub mod addr;
/// Safe HTTP/1.1 + rustls outbound fetcher with DNS pinning, redirect caps, and bounded decoding.
pub(crate) mod fetch;
/// HTML5 `<meta>` and `<title>` metadata extractor with entity decoding and length clamping.
mod html;

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::time::Duration;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::get;
use jiff::{SignedDuration, Timestamp};
use rivet_core::apps::BotScope;
use rivet_core::links::{
    Expand, ExpandOutput, LinkPreview, MAX_EXPAND_MESSAGES, MAX_EXPANSIONS_PER_MESSAGE, MAX_PREVIEWS_PER_MESSAGE, MAX_URL_LEN,
    MessageExpansion, MessageLink, RemovePreview, message_links, preview_image_path,
};
use rivet_core::message::Message;
use rivet_core::workspace::Role;
use rivet_core::{ApiError, ChannelId, Empty, Event, MemberId, MessageId, PreviewImageId, WorkspaceId, markup};
use sha2::{Digest as _, Sha256};
use sqlx::PgConnection;
use tokio::sync::Notify;
use tokio::time;
use tokio_rustls::TlsConnector;
use tracing::Instrument as _;

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::channels::access;
pub(crate) use crate::links::fetch::build_tls_connector;
use crate::links::fetch::{FetchConfig, FetchLimiter, ProcessedImage, fetch_html, fetch_image};
use crate::metrics::Worker;
use crate::rpc::Rpc;
use crate::storage::Storage;
use crate::{App, Result, files, messages};

/// Maximum jobs claimed from `link_fetch_jobs` in one worker batch.
const CLAIM_BATCH: usize = 16;

/// Maximum times a job may be claimed across server restarts before it is dropped cleanly.
const MAX_JOB_ATTEMPTS: i16 = 3;

/// Maximum wall age of a job waiting behind another server's active fetch lease before dropping.
const MAX_JOB_WAIT_AGE: SignedDuration = SignedDuration::from_secs(120);

/// Delay before retrying a job whose URL is currently being fetched by another server.
const IN_FLIGHT_RETRY_DELAY: Duration = Duration::from_millis(250);

/// How often the background worker sweeps expired cache rows and unreferenced preview images.
const SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Grace age before an unreferenced `link_preview_images` row is eligible for deletion.
const ORPHAN_IMAGE_GRACE: Duration = Duration::from_secs(5 * 60);

/// Tuning and test options for outbound link preview fetches, configured via `AppOptions`.
///
/// [`Self::allowed_loopback_targets`] is empty in production and never read from environment
/// variables; tests can populate it with specific local server `(ip, port)` addresses.
#[derive(Clone, Debug)]
pub struct LinkPreviewOptions {
    /// Time limit for establishing a single TCP/TLS connection.
    pub connect_timeout: Duration,
    /// Total time limit across DNS resolution, redirects, headers, and body reads.
    pub total_timeout: Duration,
    /// Maximum total bytes of HTTP response headers accepted per hop.
    pub max_header_bytes: usize,
    /// Maximum HTML document size in bytes after decompression.
    pub max_html_bytes: usize,
    /// Maximum remote preview image size in bytes after decompression.
    pub max_image_bytes: usize,
    /// How long a successful preview stays cached per workspace and URL.
    pub cache_ttl: Duration,
    /// How long a failed or empty fetch stays cached per workspace and URL.
    pub failure_cache_ttl: Duration,
    /// How long a server's fetch lease stays valid before another server may take over.
    pub lease_ttl: Duration,
    /// How often the background worker polls Postgres when idle.
    pub poll_interval: Duration,
    /// Maximum simultaneous outbound fetches across the whole server.
    pub max_concurrent_fetches: usize,
    /// Maximum simultaneous outbound fetches for any single workspace.
    pub max_workspace_fetches: usize,
    /// Specific loopback `(ip, port)` targets permitted for tests only. Always empty in production.
    pub allowed_loopback_targets: Vec<SocketAddr>,
}

impl Default for LinkPreviewOptions {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(3),
            total_timeout: Duration::from_secs(10),
            max_header_bytes: 32 * 1024,
            max_html_bytes: 1024 * 1024,
            max_image_bytes: 5 * 1024 * 1024,
            cache_ttl: Duration::from_secs(60 * 60),
            failure_cache_ttl: Duration::from_secs(5 * 60),
            lease_ttl: Duration::from_secs(30),
            poll_interval: Duration::from_secs(2),
            max_concurrent_fetches: 16,
            max_workspace_fetches: 4,
            allowed_loopback_targets: Vec::new(),
        }
    }
}

/// Shared runtime handles for background link preview fetching on one server instance.
pub struct LinkRuntime {
    /// Configured timeouts, size limits, TTLs, and test-only loopback targets.
    options: LinkPreviewOptions,
    /// Reusable rustls connector with bundled Mozilla roots.
    tls: TlsConnector,
    /// Server-wide and per-workspace concurrency caps.
    limiter: FetchLimiter,
    /// Wakes the local background worker immediately after a message with links commits.
    wake: Notify,
}

impl std::fmt::Debug for LinkRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkRuntime").field("options", &self.options).field("limiter", &self.limiter).finish_non_exhaustive()
    }
}

impl LinkRuntime {
    /// Creates a new link preview runtime from `options`.
    #[must_use]
    pub fn new(options: LinkPreviewOptions) -> Self {
        let limiter = FetchLimiter::new(options.max_concurrent_fetches, options.max_workspace_fetches);
        Self { options, tls: build_tls_connector(), limiter, wake: Notify::new() }
    }

    /// Signals the local background worker that new preview work is queued.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Builds a per-fetch [`FetchConfig`] snapshot from this runtime's options.
    fn fetch_config(&self) -> FetchConfig {
        FetchConfig {
            connect_timeout: self.options.connect_timeout,
            total_timeout: self.options.total_timeout,
            max_header_bytes: self.options.max_header_bytes,
            max_html_bytes: self.options.max_html_bytes,
            max_image_bytes: self.options.max_image_bytes,
            allowed_loopback_targets: self.options.allowed_loopback_targets.clone(),
        }
    }

    /// Builds a [`FetchConfig`] for safely fetching external app block images, merging any
    /// test-only loopback targets configured on app events.
    pub(crate) fn image_fetch_config(&self, extra_loopback: &[SocketAddr]) -> FetchConfig {
        let mut config = self.fetch_config();
        for &addr in extra_loopback {
            if !config.allowed_loopback_targets.contains(&addr) {
                config.allowed_loopback_targets.push(addr);
            }
        }
        config
    }
}

/// Registers the RPC methods of [`rivet_core::links`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(remove).on(expand)
}

/// Registers the plain HTTP route that serves stored link preview images with channel access checks.
pub fn http_routes() -> Router<App> {
    Router::new().route("/links/images/{id}", get(serve_image))
}

/// Extracts up to [`MAX_PREVIEWS_PER_MESSAGE`] external `http`/`https` URLs from `text`, skipping
/// links inside code and overlong URLs.
pub(crate) fn extract_external_links(text: &str) -> Vec<String> {
    markup::links(text).into_iter().filter(|url| url.chars().count() <= MAX_URL_LEN).take(MAX_PREVIEWS_PER_MESSAGE).collect()
}

/// Extracts up to [`MAX_EXPANSIONS_PER_MESSAGE`] links pointing to messages inside `workspace`,
/// skipping links inside code.
fn extract_message_links(text: &str, workspace: WorkspaceId) -> Vec<(String, MessageLink)> {
    message_links(text)
        .into_iter()
        .filter(|(url, link)| link.workspace == workspace && url.chars().count() <= MAX_URL_LEN)
        .take(MAX_EXPANSIONS_PER_MESSAGE)
        .collect()
}

/// Queues background preview fetch jobs for a newly posted message inside its [`Change`].
///
/// Returns `true` when at least one fetch job was queued so the caller can wake the local worker
/// after `change.commit()`.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn sync_on_post(change: &mut Change, message_id: MessageId, text: &str, enabled: bool, now: Timestamp) -> Result<bool> {
    if !enabled {
        return Ok(false);
    }
    let urls = extract_external_links(text);
    if urls.is_empty() {
        return Ok(false);
    }
    let now_sql = jiff_sqlx::Timestamp::from(now);
    for (pos, url) in urls.into_iter().enumerate() {
        let position = i16::try_from(pos).unwrap_or(i16::MAX);
        sqlx::query(
            "insert into link_fetch_jobs (message_id, workspace_id, url, position, available_at, created_at)
             values ($1, $2, $3, $4, $5, $5)
             on conflict (message_id, url) do update set position = excluded.position",
        )
        .bind(message_id)
        .bind(change.workspace())
        .bind(&url)
        .bind(position)
        .bind(now_sql)
        .execute(change.db())
        .await?;
    }
    Ok(true)
}

/// Reconciles attached previews and pending fetch jobs when a message is edited inside its [`Change`].
///
/// Removes previews and queued jobs for links no longer present, updates positions for surviving
/// previews, respects previously dismissed URLs so removed previews never return on edit, and
/// queues fetch jobs for any newly added external links when `enabled` is `true`.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn sync_on_edit(change: &mut Change, message_id: MessageId, text: &str, enabled: bool, now: Timestamp) -> Result<bool> {
    let urls = extract_external_links(text);
    if urls.is_empty() {
        sqlx::query("delete from message_link_previews where message_id = $1").bind(message_id).execute(change.db()).await?;
        sqlx::query("delete from link_fetch_jobs where message_id = $1").bind(message_id).execute(change.db()).await?;
        return Ok(false);
    }

    sqlx::query("delete from message_link_previews where message_id = $1 and not (url = any($2))")
        .bind(message_id)
        .bind(&urls)
        .execute(change.db())
        .await?;
    sqlx::query("delete from link_fetch_jobs where message_id = $1 and not (url = any($2))")
        .bind(message_id)
        .bind(&urls)
        .execute(change.db())
        .await?;

    let existing: HashSet<String> = sqlx::query_scalar("select url from message_link_previews where message_id = $1")
        .bind(message_id)
        .fetch_all(change.db())
        .await?
        .into_iter()
        .collect();

    for (pos, url) in urls.iter().enumerate() {
        if existing.contains(url) {
            let position = i16::try_from(pos).unwrap_or(i16::MAX);
            sqlx::query("update message_link_previews set position = $3 where message_id = $1 and url = $2")
                .bind(message_id)
                .bind(url)
                .bind(position)
                .execute(change.db())
                .await?;
        }
    }

    if !enabled {
        return Ok(false);
    }

    let dismissed: HashSet<String> = sqlx::query_scalar("select url from message_dismissed_links where message_id = $1")
        .bind(message_id)
        .fetch_all(change.db())
        .await?
        .into_iter()
        .collect();

    let now_sql = jiff_sqlx::Timestamp::from(now);
    let mut queued = false;
    for (pos, url) in urls.into_iter().enumerate() {
        if existing.contains(&url) || dismissed.contains(&url) {
            continue;
        }
        let position = i16::try_from(pos).unwrap_or(i16::MAX);
        sqlx::query(
            "insert into link_fetch_jobs (message_id, workspace_id, url, position, available_at, created_at)
             values ($1, $2, $3, $4, $5, $5)
             on conflict (message_id, url) do update set position = excluded.position",
        )
        .bind(message_id)
        .bind(change.workspace())
        .bind(&url)
        .bind(position)
        .bind(now_sql)
        .execute(change.db())
        .await?;
        queued = true;
    }
    Ok(queued)
}

/// Clears all attached previews, dismissal records, and pending fetch jobs when a message is deleted.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn clear_on_delete(change: &mut Change, message_id: MessageId) -> Result<()> {
    sqlx::query("delete from message_link_previews where message_id = $1").bind(message_id).execute(change.db()).await?;
    sqlx::query("delete from message_dismissed_links where message_id = $1").bind(message_id).execute(change.db()).await?;
    sqlx::query("delete from link_fetch_jobs where message_id = $1").bind(message_id).execute(change.db()).await?;
    Ok(())
}

/// One row read from `message_link_previews` joined with its optional stored preview image.
#[derive(Debug, sqlx::FromRow)]
struct PreviewRow {
    /// Link URL.
    url: String,
    /// Optional site name.
    site_name: Option<String>,
    /// Optional page title.
    title: Option<String>,
    /// Optional page summary.
    description: Option<String>,
    /// Stored preview image ID, if any.
    image_id: Option<PreviewImageId>,
    /// Stored preview image width, if any.
    image_width: Option<i32>,
    /// Stored preview image height, if any.
    image_height: Option<i32>,
}

impl From<PreviewRow> for LinkPreview {
    fn from(row: PreviewRow) -> Self {
        Self {
            url: row.url,
            site_name: row.site_name,
            title: row.title,
            description: row.description,
            image: row.image_id.map(preview_image_path),
            image_width: row.image_width,
            image_height: row.image_height,
        }
    }
}

/// Loads all attached previews for `message_id` in display order.
async fn fetch_message_previews(db: &mut PgConnection, message_id: MessageId) -> Result<Vec<LinkPreview>> {
    let rows: Vec<PreviewRow> = sqlx::query_as(
        "select lp.url, lp.site_name, lp.title, lp.description, lp.image_id,
                img.width as image_width, img.height as image_height
           from message_link_previews lp
           left join link_preview_images img on img.id = lp.image_id
          where lp.message_id = $1
          order by lp.position, lp.url",
    )
    .bind(message_id)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Handles `links.remove`: removes one or all previews from a message and records them as dismissed
/// so they never return on edit. Allowed for the message's sender or a workspace admin/owner.
async fn remove(app: App, actor: Actor, req: RemovePreview) -> Result<Empty> {
    if let Some(ref url) = req.url
        && (url.is_empty() || url.chars().count() > MAX_URL_LEN)
    {
        return Err(ApiError::invalid("Choose a valid link URL to remove.").into());
    }
    let now = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let message = messages::find(change.db(), &actor, req.message).await?;
    let channel = access(change.db(), &actor, message.channel).await?.channel;
    if channel.archived {
        return Err(ApiError::forbidden("That channel is archived, so its link previews can't be changed.").into());
    }
    if message.author != actor.member && actor.role < Role::Admin {
        return Err(ApiError::forbidden("You can only remove previews from your own messages.").into());
    }

    let to_messages: HashSet<String> = message_links(&message.text).into_iter().map(|(url, _)| url).collect();
    let urls_to_dismiss: Vec<String> = match req.url {
        Some(url) => vec![url],
        None => {
            let mut set: HashSet<String> = markup::links(&message.text)
                .into_iter()
                .chain(to_messages.iter().cloned())
                .filter(|u| u.chars().count() <= MAX_URL_LEN)
                .collect();
            for preview in &message.previews {
                set.insert(preview.url.clone());
            }
            set.into_iter().collect()
        }
    };

    let mut dismissed = Vec::new();
    let now_sql = jiff_sqlx::Timestamp::from(now);
    for url in &urls_to_dismiss {
        let added = sqlx::query(
            "insert into message_dismissed_links (message_id, url, created_at)
             values ($1, $2, $3)
             on conflict do nothing",
        )
        .bind(message.id)
        .bind(url)
        .bind(now_sql)
        .execute(change.db())
        .await?;
        if added.rows_affected() > 0 && to_messages.contains(url) {
            dismissed.push(url.clone());
        }
    }

    let removed = if urls_to_dismiss.is_empty() {
        0
    } else {
        sqlx::query("delete from link_fetch_jobs where message_id = $1 and url = any($2)")
            .bind(message.id)
            .bind(&urls_to_dismiss)
            .execute(change.db())
            .await?;
        sqlx::query("delete from message_link_previews where message_id = $1 and url = any($2)")
            .bind(message.id)
            .bind(&urls_to_dismiss)
            .execute(change.db())
            .await?
            .rows_affected()
    };

    if removed > 0 || !dismissed.is_empty() {
        let previews = fetch_message_previews(change.db(), message.id).await?;
        let event = Event::LinkPreviewsUpdated { channel: message.channel, message: message.id, previews, dismissed };
        change.log(Audience::Channel(message.channel), &event).await?;
    }
    change.commit().await?;
    Ok(Empty {})
}

/// Source message ID and text read inside a snapshot to resolve same-workspace message links.
#[derive(Debug, sqlx::FromRow)]
struct SourceTextRow {
    /// Parent message ID.
    id: MessageId,
    /// Parent message mrkdwn text.
    text: String,
}

/// Readable target message fields returned when expanding a same-workspace message link.
#[derive(Debug, sqlx::FromRow)]
struct TargetMessageRow {
    /// Target message ID.
    id: MessageId,
    /// Channel holding the target message.
    channel_id: ChannelId,
    /// Name of that channel (empty for direct messages).
    channel_name: String,
    /// Author of the target message.
    author_id: MemberId,
    /// Time the target message was posted.
    created_at: jiff_sqlx::Timestamp,
    /// Text of the target message.
    text: String,
}

/// Handles `links.expand`: expands same-workspace message links found in the requested messages
/// using the caller's read permissions right now.
async fn expand(app: App, actor: Actor, req: Expand) -> Result<ExpandOutput> {
    if req.messages.len() > MAX_EXPAND_MESSAGES {
        return Err(ApiError::invalid(format!("You can expand links for up to {MAX_EXPAND_MESSAGES} messages at once.")).into());
    }
    if req.messages.is_empty() {
        return Ok(ExpandOutput::default());
    }
    let now = app.now();
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, now).await?;
    let sees_public = actor.can_read_public_channels();
    // Only inspect parent messages in this workspace that the caller may currently read.
    let sources: Vec<SourceTextRow> = sqlx::query_as(
        "select m.id, m.text
           from messages m
           join channels c on c.id = m.channel_id
          where m.workspace_id = $1
            and m.id = any($2)
            and m.deleted_at is null
            and m.kind in ('text', 'action')
            and (
                exists (select from channel_members cm where cm.channel_id = c.id and cm.member_id = $3)
                or (c.kind = 'public' and $4)
            )",
    )
    .bind(actor.workspace)
    .bind(&req.messages)
    .bind(actor.member)
    .bind(sees_public)
    .fetch_all(&mut *tx)
    .await?;

    let by_id: HashMap<MessageId, &str> = sources.iter().map(|row| (row.id, row.text.as_str())).collect();
    let mut ordered_sources = Vec::with_capacity(sources.len());
    let mut seen_sources = HashSet::with_capacity(sources.len());
    for id in req.messages {
        if seen_sources.insert(id)
            && let Some(&text) = by_id.get(&id)
        {
            ordered_sources.push((id, text));
        }
    }

    let expansions = expand_for_source_texts(&mut tx, &actor, &ordered_sources).await?;
    tx.commit().await?;
    Ok(ExpandOutput { expansions })
}

/// Resolves same-workspace message links in `messages` for `actor` inside an active read snapshot.
///
/// Never hints that an unreadable, deleted, mismatched, or cross-workspace message exists.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn expand_for_messages(db: &mut PgConnection, actor: &Actor, messages: &[Message]) -> Result<Vec<MessageExpansion>> {
    let sources: Vec<(MessageId, &str)> =
        messages.iter().filter(|m| !m.deleted && m.kind.is_user()).map(|m| (m.id, m.text.as_str())).collect();
    expand_for_source_texts(db, actor, &sources).await
}

/// Core per-reader expansion query shared by `messages.history` and `links.expand`.
async fn expand_for_source_texts(db: &mut PgConnection, actor: &Actor, sources: &[(MessageId, &str)]) -> Result<Vec<MessageExpansion>> {
    let mut candidates: Vec<(MessageId, String, MessageLink)> = Vec::new();
    let mut source_ids: Vec<MessageId> = Vec::new();
    for &(source_id, text) in sources {
        let links = extract_message_links(text, actor.workspace);
        if !links.is_empty() {
            source_ids.push(source_id);
            for (url, link) in links {
                candidates.push((source_id, url, link));
            }
        }
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    // Respect sender/admin dismissals on each parent message.
    let dismissed_rows: Vec<(MessageId, String)> =
        sqlx::query_as("select message_id, url from message_dismissed_links where message_id = any($1)")
            .bind(&source_ids)
            .fetch_all(&mut *db)
            .await?;
    let dismissed: HashSet<(MessageId, String)> = dismissed_rows.into_iter().collect();
    candidates.retain(|(src, url, _)| !dismissed.contains(&(*src, url.clone())));
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let mut target_ids: Vec<MessageId> = candidates.iter().map(|(_, _, link)| link.message).collect();
    target_ids.sort_unstable();
    target_ids.dedup();

    let sees_public = actor.can_read_public_channels();
    let rows: Vec<TargetMessageRow> = sqlx::query_as(
        "select m.id, m.channel_id, c.name as channel_name, m.author_id, m.created_at, m.text
           from messages m
           join channels c on c.id = m.channel_id
          where m.workspace_id = $1
            and m.id = any($2)
            and m.deleted_at is null
            and m.kind in ('text', 'action')
            and (
                exists (select from channel_members cm where cm.channel_id = c.id and cm.member_id = $3)
                or (c.kind = 'public' and $4)
            )",
    )
    .bind(actor.workspace)
    .bind(&target_ids)
    .bind(actor.member)
    .bind(sees_public)
    .fetch_all(&mut *db)
    .await?;
    let readable: HashMap<MessageId, TargetMessageRow> = rows.into_iter().map(|r| (r.id, r)).collect();

    let mut expansions = Vec::new();
    for (source, url, link) in candidates {
        // Require the linked channel ID to match the target message's actual channel so guessed
        // message IDs cannot be probed against another channel.
        if let Some(target) = readable.get(&link.message)
            && target.channel_id == link.channel
        {
            expansions.push(MessageExpansion {
                source,
                url,
                message: target.id,
                channel: target.channel_id,
                channel_name: target.channel_name.clone(),
                author: target.author_id,
                created_at: target.created_at.to_jiff(),
                text: target.text.clone(),
            });
        }
    }
    Ok(expansions)
}

/// Stored preview image row loaded for `GET /links/images/{id}`.
#[derive(Debug, sqlx::FromRow)]
struct StoredPreviewImage {
    /// Preview image ID.
    id: PreviewImageId,
    /// Object storage key.
    storage_key: String,
    /// Stored MIME type (`image/jpeg` or `image/png`).
    media_type: String,
    /// Byte length in storage.
    size: i64,
}

/// Handles `GET /links/images/{id}` with the same channel access checks and security headers as
/// uploaded files. Never serves SVG or HTML.
async fn serve_image(State(app): State<App>, mut actor: Actor, Path(id): Path<PreviewImageId>, headers: HeaderMap) -> Result<Response> {
    actor.require_scope_for(BotScope::MessagesRead, "read link preview images")?;
    let gone = || ApiError::not_found("That preview image doesn't exist.");
    let now = app.now();
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, now).await?;
    let sees_public = actor.can_read_public_channels();
    // Allow access only when the image belongs to this workspace AND is currently attached to at
    // least one non-deleted message in a channel the caller may read.
    let row: Option<StoredPreviewImage> = sqlx::query_as(
        "select img.id, img.storage_key, img.media_type, img.size
           from link_preview_images img
          where img.id = $1
            and img.workspace_id = $2
            and exists (
                select 1
                  from message_link_previews lp
                  join messages m on m.id = lp.message_id
                  join channels c on c.id = m.channel_id
                 where lp.image_id = img.id
                   and lp.workspace_id = img.workspace_id
                   and m.deleted_at is null
                   and (
                       exists (select from channel_members cm where cm.channel_id = c.id and cm.member_id = $3)
                       or (c.kind = 'public' and $4)
                   )
            )",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(sees_public)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;

    let img = row.ok_or_else(gone)?;
    // Defense in depth: only JPEG and PNG are ever served inline.
    if !matches!(img.media_type.as_str(), "image/jpeg" | "image/png") {
        return Err(gone().into());
    }
    let size = u64::try_from(img.size).unwrap_or_default();
    let etag = image_etag(img.id);
    files::serve_object(&app.storage, &img.storage_key, size, &img.media_type, "inline", &etag, &headers).await
}

/// Computes a quoted ETag for a stored preview image without exposing its object storage key.
fn image_etag(id: PreviewImageId) -> String {
    let digest = Sha256::digest(id.0.as_bytes());
    let mut hex = String::with_capacity(34);
    hex.push('"');
    for byte in &digest[..16] {
        let _ = write!(hex, "{byte:02x}");
    }
    hex.push('"');
    hex
}

/// One claimed row from `link_fetch_jobs`.
#[derive(Debug, sqlx::FromRow)]
struct ClaimedJob {
    /// Message waiting for this preview.
    message_id: MessageId,
    /// Owning workspace.
    workspace_id: WorkspaceId,
    /// External URL to fetch.
    url: String,
    /// Number of claims including this one.
    attempts: i16,
    /// When the job was originally queued.
    created_at: jiff_sqlx::Timestamp,
}

/// Background worker loop that claims due `link_fetch_jobs`, spawns bounded fetches, and sweeps
/// expired cache rows and unreferenced preview images.
pub(crate) async fn run_worker(app: App) {
    let _worker_guard = app.drain.track_worker();
    let mut last_sweep = app.now();
    loop {
        if app.db.is_closed() || app.drain.is_stopping() {
            return;
        }
        let now = app.now();
        // Indexed `min(available_at)` read on `link_fetch_jobs_available` reports backlog age even
        // when all fetch slots are occupied.
        if let Ok(oldest_due) = oldest_due_job_age(&app, now).await {
            app.metrics.set_worker_oldest_due_age(Worker::LinkPreviews, oldest_due);
        }
        // Claim only what can start at once, so that no lease runs out while a job waits for a slot.
        let room = app.links.limiter.free().min(CLAIM_BATCH);
        let claimed = match claim_jobs(&app, now, room).await {
            Ok(jobs) => jobs,
            Err(error) => {
                if app.db.is_closed() || app.drain.is_stopping() {
                    return;
                }
                app.metrics.record_worker_run(Worker::LinkPreviews, false);
                tracing::warn!(%error, "link preview worker failed to claim jobs");
                tokio::select! {
                    biased;
                    () = app.drain.wait_stopping() => return,
                    () = time::sleep(app.links.options.poll_interval) => {}
                }
                continue;
            }
        };
        let count = claimed.len();
        for job in claimed {
            if job.attempts > MAX_JOB_ATTEMPTS {
                let _ = delete_job(&app, job.message_id, &job.url).await;
                continue;
            }
            let Some(permit) = app.links.limiter.try_acquire(job.workspace_id) else {
                let retry_at = add_duration(now, IN_FLIGHT_RETRY_DELAY);
                if let Err(error) = defer_job(&app, job.message_id, &job.url, retry_at).await {
                    tracing::warn!(%error, "couldn't put a link preview job back");
                }
                continue;
            };
            let app_clone = app.clone();
            // Track each spawned fetch job so graceful drain waits for in-flight fetches to finish.
            let job_guard = app.drain.track_worker();
            tokio::spawn(async move {
                let _job_guard = job_guard;
                let span = tracing::info_span!("worker.run", worker = Worker::LinkPreviews.as_str());
                match process_job(&app_clone, job).instrument(span).await {
                    Ok(()) => app_clone.metrics.record_worker_run(Worker::LinkPreviews, true),
                    Err(error) => {
                        app_clone.metrics.record_worker_run(Worker::LinkPreviews, false);
                        tracing::warn!(%error, "link preview job failed");
                    }
                }
                // Free the slot before waking the worker, so that the worker sees it.
                drop(permit);
                app_clone.links.wake();
            });
        }

        if now.duration_since(last_sweep) >= SignedDuration::try_from(SWEEP_INTERVAL).unwrap_or(SignedDuration::from_secs(600)) {
            last_sweep = now;
            let span = tracing::info_span!("worker.run", worker = Worker::LinkPreviewSweep.as_str());
            match sweep_once(&app).instrument(span).await {
                Ok(()) => app.metrics.record_worker_run(Worker::LinkPreviewSweep, true),
                Err(error) => {
                    app.metrics.record_worker_run(Worker::LinkPreviewSweep, false);
                    tracing::warn!(%error, "link preview sweep failed");
                }
            }
        }

        if count > 0 && count >= room {
            continue;
        }
        let next_poll = add_duration(app.now(), app.links.options.poll_interval);
        tokio::select! {
            biased;
            () = app.drain.wait_stopping() => return,
            () = app.links.wake.notified() => {}
            () = app.clock.sleep_until(next_poll) => {}
        }
    }
}

/// Reads the age of the oldest due `link_fetch_jobs` row via the `link_fetch_jobs_available` index.
async fn oldest_due_job_age(app: &App, now: Timestamp) -> sqlx::Result<Duration> {
    let oldest: Option<jiff_sqlx::Timestamp> = sqlx::query_scalar("select min(available_at) from link_fetch_jobs where available_at <= $1")
        .bind(jiff_sqlx::Timestamp::from(now))
        .fetch_one(&app.db)
        .await?;
    Ok(oldest.map_or(Duration::ZERO, |due| Duration::try_from(now.duration_since(due.to_jiff())).unwrap_or(Duration::ZERO)))
}

/// Atomically claims up to `limit` due jobs across competing servers using `for update skip locked`
/// and a time-bounded lease on `available_at`. It leaves out workspaces that use all their slots.
async fn claim_jobs(app: &App, now: Timestamp, limit: usize) -> Result<Vec<ClaimedJob>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let lease_until = add_duration(now, app.links.options.lease_ttl);
    let rows: Vec<ClaimedJob> = sqlx::query_as(
        "update link_fetch_jobs
            set attempts = attempts + 1,
                available_at = $2
          where (message_id, url) in (
              select message_id, url
                from link_fetch_jobs
               where available_at <= $1
                 and workspace_id <> all($4)
               order by available_at, created_at
               limit $3
               for update skip locked
          )
         returning message_id, workspace_id, url, attempts, created_at",
    )
    .bind(jiff_sqlx::Timestamp::from(now))
    .bind(jiff_sqlx::Timestamp::from(lease_until))
    .bind(i64::try_from(limit).unwrap_or(i64::MAX))
    .bind(app.links.limiter.full_workspaces())
    .fetch_all(&app.db)
    .await?;
    Ok(rows)
}

/// Cached preview metadata read from `link_cache`.
#[derive(Clone, Debug)]
struct CachedPreview {
    /// Site name, if any.
    site_name: Option<String>,
    /// Title, if any.
    title: Option<String>,
    /// Description, if any.
    description: Option<String>,
    /// Stored preview image ID, if any.
    image_id: Option<PreviewImageId>,
}

/// Outcome of probing or claiming a row in `link_cache`.
enum CacheClaim {
    /// Fresh cached preview ready to attach immediately.
    Hit(CachedPreview),
    /// Fresh cached failure or metadata-less page; skip fetching.
    Empty,
    /// Another server currently holds a live `'fetching'` lease for this `(workspace, url)`.
    InFlight,
    /// This server won the `'fetching'` lease, which ends at the given time, and must perform the
    /// outbound fetch.
    WonLease(Timestamp),
}

/// Runs one claimed link preview job completely outside any workspace lock. The caller holds a fetch
/// slot for it. Takes a [`Change`] only at the very end to attach a ready preview and log [`Event::LinkPreviewsUpdated`].
async fn process_job(app: &App, job: ClaimedJob) -> Result<()> {
    // 1. Cheap pre-check before touching cache or network.
    if !job_still_relevant(app, job.workspace_id, job.message_id, &job.url).await? {
        delete_job(app, job.message_id, &job.url).await?;
        return Ok(());
    }

    let now = app.now();
    // 2. Check workspace+URL cache or claim a multi-server fetch lease.
    let preview = match claim_cache(app, job.workspace_id, &job.url, now).await? {
        CacheClaim::Hit(cached) => Some(cached),
        CacheClaim::Empty => None,
        CacheClaim::InFlight => {
            if now.duration_since(job.created_at.to_jiff()) < MAX_JOB_WAIT_AGE {
                defer_job(app, job.message_id, &job.url, add_duration(now, IN_FLIGHT_RETRY_DELAY)).await?;
            } else {
                delete_job(app, job.message_id, &job.url).await?;
            }
            return Ok(());
        }
        CacheClaim::WonLease(lease) => {
            // 3. Fetch safely, and save the result while the lease is still this server's.
            match fetch_and_cache(app, &job, lease).await {
                Ok(result) => result,
                Err(error) => {
                    release_cache_lease(app, job.workspace_id, &job.url, lease).await;
                    return Err(error);
                }
            }
        }
    };

    // 4. Attach the preview (if any) in a short `Change`, verifying message state again.
    if let Some(preview) = preview {
        attach_preview(app, &job, &preview).await?;
    } else {
        delete_job(app, job.message_id, &job.url).await?;
    }
    Ok(())
}

/// Checks without holding a workspace lock whether a queued job still targets an enabled
/// workspace, a live unarchived message, and a non-dismissed external link in its text.
async fn job_still_relevant(app: &App, workspace: WorkspaceId, message_id: MessageId, url: &str) -> Result<bool> {
    let row: Option<(bool, String, bool)> = sqlx::query_as(
        "select w.link_previews, m.text,
                exists(select from message_dismissed_links d where d.message_id = m.id and d.url = $3) as dismissed
           from messages m
           join workspaces w on w.id = m.workspace_id
           join channels c on c.id = m.channel_id
          where m.id = $1
            and m.workspace_id = $2
            and m.deleted_at is null
            and m.kind in ('text', 'action')
            and c.archived_at is null",
    )
    .bind(message_id)
    .bind(workspace)
    .bind(url)
    .fetch_optional(&app.db)
    .await?;
    let Some((enabled, text, dismissed)) = row else {
        return Ok(false);
    };
    if !enabled || dismissed {
        return Ok(false);
    }
    Ok(extract_external_links(&text).iter().any(|candidate| candidate == url))
}

/// One row read from `link_cache` while checking or taking a lease.
#[derive(Debug, sqlx::FromRow)]
struct CacheRow {
    /// `'fetching'`, `'ok'`, or `'empty'`.
    status: String,
    /// Cached site name.
    site_name: Option<String>,
    /// Cached title.
    title: Option<String>,
    /// Cached description.
    description: Option<String>,
    /// Cached preview image ID.
    image_id: Option<PreviewImageId>,
    /// Expiry of the cached value or active fetch lease.
    expires_at: jiff_sqlx::Timestamp,
}

/// Atomically checks `link_cache` for `(workspace, url)` or claims a time-bounded `'fetching'`
/// lease so two servers never fetch the same URL concurrently.
async fn claim_cache(app: &App, workspace: WorkspaceId, url: &str, now: Timestamp) -> Result<CacheClaim> {
    let lease = add_duration(now, app.links.options.lease_ttl);
    let lease_until = jiff_sqlx::Timestamp::from(lease);
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let mut tx = app.db.begin().await?;
    let inserted = sqlx::query(
        "insert into link_cache (workspace_id, url, status, expires_at, updated_at)
         values ($1, $2, 'fetching', $3, $4)
         on conflict (workspace_id, url) do nothing",
    )
    .bind(workspace)
    .bind(url)
    .bind(lease_until)
    .bind(now_sql)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 1 {
        tx.commit().await?;
        return Ok(CacheClaim::WonLease(lease));
    }

    let row: CacheRow = sqlx::query_as(
        "select status, site_name, title, description, image_id, expires_at
           from link_cache
          where workspace_id = $1 and url = $2
          for update",
    )
    .bind(workspace)
    .bind(url)
    .fetch_one(&mut *tx)
    .await?;

    if row.expires_at.to_jiff() <= now {
        sqlx::query(
            "update link_cache
                set status = 'fetching', expires_at = $3, updated_at = $4
              where workspace_id = $1 and url = $2",
        )
        .bind(workspace)
        .bind(url)
        .bind(lease_until)
        .bind(now_sql)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(CacheClaim::WonLease(lease));
    }

    let claim = match row.status.as_str() {
        "ok" => CacheClaim::Hit(CachedPreview {
            site_name: row.site_name,
            title: row.title,
            description: row.description,
            image_id: row.image_id,
        }),
        "empty" => CacheClaim::Empty,
        _ => CacheClaim::InFlight,
    };
    tx.commit().await?;
    Ok(claim)
}

/// Clears the `'fetching'` lease that ends at `lease` when a fetch fails in an unexpected way. Leaves
/// the row alone when another server has taken it over.
async fn release_cache_lease(app: &App, workspace: WorkspaceId, url: &str, lease: Timestamp) {
    let _ = sqlx::query("delete from link_cache where workspace_id = $1 and url = $2 and status = 'fetching' and expires_at = $3")
        .bind(workspace)
        .bind(url)
        .bind(jiff_sqlx::Timestamp::from(lease))
        .execute(&app.db)
        .await;
}

/// Performs the safe outbound HTML + optional image fetch and saves the result (or short-lived
/// failure) in `link_cache`, unless the lease that ends at `lease` has passed to another server. Never
/// logs URLs or page text.
async fn fetch_and_cache(app: &App, job: &ClaimedJob, lease: Timestamp) -> Result<Option<CachedPreview>> {
    let (workspace, message_id, url) = (job.workspace_id, job.message_id, job.url.as_str());
    let config = app.links.fetch_config();
    let fetched = match fetch_html(url, &app.links.tls, &config).await {
        Ok(resp) => resp,
        Err(reason) => {
            tracing::debug!(%workspace, %message_id, reason = reason.as_str(), "link preview fetch refused or failed");
            store_cache_empty(app, workspace, url, lease).await?;
            return Ok(None);
        }
    };

    let html_text = String::from_utf8_lossy(&fetched.body);
    let meta = html::extract_metadata(&html_text);
    if !meta.has_content() {
        store_cache_empty(app, workspace, url, lease).await?;
        return Ok(None);
    }

    let mut image_id = None;
    if let Some(raw_img) = &meta.image_url
        && let Ok(img_url) = fetched.final_url.join(raw_img)
    {
        match fetch_image(img_url.as_str(), &app.links.tls, &config).await {
            Ok(processed) => match store_preview_image(app, workspace, processed).await {
                Ok(stored_id) => image_id = stored_id,
                Err(error) => tracing::warn!(%error, %workspace, "couldn't store link preview image"),
            },
            Err(reason) => {
                tracing::debug!(%workspace, %message_id, reason = reason.as_str(), "link preview image skipped");
            }
        }
    }

    // Require at least one surviving field if the page had only an unusable image.
    if meta.title.is_none() && meta.description.is_none() && image_id.is_none() {
        store_cache_empty(app, workspace, url, lease).await?;
        return Ok(None);
    }

    let now = app.now();
    let expires = add_duration(now, app.links.options.cache_ttl);
    sqlx::query(
        "update link_cache
            set status = 'ok',
                site_name = $3,
                title = $4,
                description = $5,
                image_id = $6,
                expires_at = $7,
                updated_at = $8
          where workspace_id = $1 and url = $2 and status = 'fetching' and expires_at = $9",
    )
    .bind(workspace)
    .bind(url)
    .bind(&meta.site_name)
    .bind(&meta.title)
    .bind(&meta.description)
    .bind(image_id)
    .bind(jiff_sqlx::Timestamp::from(expires))
    .bind(jiff_sqlx::Timestamp::from(now))
    .bind(jiff_sqlx::Timestamp::from(lease))
    .execute(&app.db)
    .await?;

    Ok(Some(CachedPreview { site_name: meta.site_name, title: meta.title, description: meta.description, image_id }))
}

/// Stores a short-lived `'empty'` cache entry so failed or metadata-less URLs are not refetched
/// immediately. Does nothing when the lease that ends at `lease` has passed to another server.
async fn store_cache_empty(app: &App, workspace: WorkspaceId, url: &str, lease: Timestamp) -> Result<()> {
    let now = app.now();
    let expires = add_duration(now, app.links.options.failure_cache_ttl);
    sqlx::query(
        "update link_cache
            set status = 'empty',
                site_name = null,
                title = null,
                description = null,
                image_id = null,
                expires_at = $3,
                updated_at = $4
          where workspace_id = $1 and url = $2 and status = 'fetching' and expires_at = $5",
    )
    .bind(workspace)
    .bind(url)
    .bind(jiff_sqlx::Timestamp::from(expires))
    .bind(jiff_sqlx::Timestamp::from(now))
    .bind(jiff_sqlx::Timestamp::from(lease))
    .execute(&app.db)
    .await?;
    Ok(())
}

/// Writes a re-encoded preview image into object storage and inserts its `link_preview_images` row
/// using the same `storage_deletions` claim/keep/release protocol as file uploads.
async fn store_preview_image(app: &App, workspace: WorkspaceId, img: ProcessedImage) -> Result<Option<PreviewImageId>> {
    let Ok(size) = i64::try_from(img.bytes.len()) else {
        return Ok(None);
    };
    let key = Storage::new_key("previews");
    files::claim_key(app, &key).await?;
    if let Err(error) = app.storage.put(&key, img.bytes).await {
        files::release_key(app, &key).await;
        return Err(error.into());
    }

    let id = PreviewImageId::new();
    let mut tx = app.db.begin().await?;
    let inserted = sqlx::query(
        "insert into link_preview_images (id, workspace_id, storage_key, media_type, size, width, height)
         values ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(id)
    .bind(workspace)
    .bind(&key)
    .bind(img.media_type)
    .bind(size)
    .bind(img.width)
    .bind(img.height)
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
        return Ok(None);
    }
    tx.commit().await?;
    Ok(Some(id))
}

/// Attaches a ready preview inside a workspace [`Change`], re-checking that the message still
/// exists, is not deleted, is in an unarchived channel, still contains the URL, has not dismissed
/// it, and still belongs to a workspace with `link_previews` enabled.
async fn attach_preview(app: &App, job: &ClaimedJob, preview: &CachedPreview) -> Result<()> {
    let mut change = Change::begin_background(app, job.workspace_id).await?;
    let finished = sqlx::query("delete from link_fetch_jobs where message_id = $1 and url = $2")
        .bind(job.message_id)
        .bind(&job.url)
        .execute(change.db())
        .await?;
    if finished.rows_affected() == 0 {
        // Another server finished this job, or an edit or a removal dropped it.
        change.commit().await?;
        return Ok(());
    }

    let state: Option<(ChannelId, String, bool, bool)> = sqlx::query_as(
        "select m.channel_id, m.text, w.link_previews,
                exists(select from message_dismissed_links d where d.message_id = m.id and d.url = $3) as dismissed
           from messages m
           join workspaces w on w.id = m.workspace_id
           join channels c on c.id = m.channel_id
          where m.id = $1
            and m.workspace_id = $2
            and m.deleted_at is null
            and m.kind in ('text', 'action')
            and c.archived_at is null",
    )
    .bind(job.message_id)
    .bind(job.workspace_id)
    .bind(&job.url)
    .fetch_optional(change.db())
    .await?;

    let Some((channel_id, text, enabled, dismissed)) = state else {
        change.commit().await?;
        return Ok(());
    };
    if !enabled || dismissed {
        change.commit().await?;
        return Ok(());
    }
    let Some(pos) = extract_external_links(&text).iter().position(|u| u == &job.url) else {
        change.commit().await?;
        return Ok(());
    };
    let position = i16::try_from(pos).unwrap_or(i16::MAX);

    // Ensure the image row still exists if `link_preview_images` was swept between cache read and attach.
    let valid_image_id = match preview.image_id {
        Some(img_id) => {
            let exists: bool = sqlx::query_scalar("select exists(select from link_preview_images where id = $1 and workspace_id = $2)")
                .bind(img_id)
                .bind(job.workspace_id)
                .fetch_one(change.db())
                .await?;
            exists.then_some(img_id)
        }
        None => None,
    };

    sqlx::query(
        "insert into message_link_previews (message_id, workspace_id, url, position, site_name, title, description, image_id)
         values ($1, $2, $3, $4, $5, $6, $7, $8)
         on conflict (message_id, url) do update
            set position = excluded.position,
                site_name = excluded.site_name,
                title = excluded.title,
                description = excluded.description,
                image_id = excluded.image_id",
    )
    .bind(job.message_id)
    .bind(job.workspace_id)
    .bind(&job.url)
    .bind(position)
    .bind(&preview.site_name)
    .bind(&preview.title)
    .bind(&preview.description)
    .bind(valid_image_id)
    .execute(change.db())
    .await?;

    let previews = fetch_message_previews(change.db(), job.message_id).await?;
    let event = Event::LinkPreviewsUpdated { channel: channel_id, message: job.message_id, previews, dismissed: Vec::new() };
    change.log(Audience::Channel(channel_id), &event).await?;
    change.commit().await?;
    Ok(())
}

/// Deletes one completed or dropped job from `link_fetch_jobs`.
async fn delete_job(app: &App, message_id: MessageId, url: &str) -> Result<()> {
    sqlx::query("delete from link_fetch_jobs where message_id = $1 and url = $2").bind(message_id).bind(url).execute(&app.db).await?;
    Ok(())
}

/// Pushes a job back briefly while another server finishes fetching the same `(workspace, url)`,
/// restoring `attempts` so waiting does not consume crash-recovery retries.
async fn defer_job(app: &App, message_id: MessageId, url: &str, retry_at: Timestamp) -> Result<()> {
    sqlx::query(
        "update link_fetch_jobs
            set attempts = greatest(attempts - 1, 0),
                available_at = $3
          where message_id = $1 and url = $2",
    )
    .bind(message_id)
    .bind(url)
    .bind(jiff_sqlx::Timestamp::from(retry_at))
    .execute(&app.db)
    .await?;
    Ok(())
}

/// Removes expired cache entries, stale abandoned jobs, and unreferenced preview image rows (whose
/// delete trigger queues their storage keys into `storage_deletions`).
///
/// Safe to run on several servers at once.
///
/// # Errors
///
/// When Postgres fails.
pub async fn sweep_once(app: &App) -> Result<()> {
    let now = app.now();
    let cache_cutoff = sub_duration(now, Duration::from_secs(60));
    let job_cutoff = sub_duration(now, Duration::from_secs(10 * 60));
    let image_cutoff = sub_duration(now, ORPHAN_IMAGE_GRACE);

    sqlx::query("delete from link_cache where expires_at <= $1").bind(jiff_sqlx::Timestamp::from(cache_cutoff)).execute(&app.db).await?;
    sqlx::query("delete from link_fetch_jobs where created_at <= $1 and available_at <= $2")
        .bind(jiff_sqlx::Timestamp::from(job_cutoff))
        .bind(jiff_sqlx::Timestamp::from(now))
        .execute(&app.db)
        .await?;
    sqlx::query(
        "delete from link_preview_images img
          where img.created_at <= $1
            and not exists (select 1 from link_cache lc where lc.image_id = img.id)
            and not exists (select 1 from message_link_previews mlp where mlp.image_id = img.id)",
    )
    .bind(jiff_sqlx::Timestamp::from(image_cutoff))
    .execute(&app.db)
    .await?;
    Ok(())
}

/// Adds a positive [`Duration`] to `ts`, saturating cleanly if out of range.
fn add_duration(ts: Timestamp, duration: Duration) -> Timestamp {
    SignedDuration::try_from(duration).ok().and_then(|d| ts.checked_add(d).ok()).unwrap_or(ts)
}

/// Subtracts a positive [`Duration`] from `ts`, saturating cleanly if out of range.
fn sub_duration(ts: Timestamp, duration: Duration) -> Timestamp {
    SignedDuration::try_from(duration).ok().and_then(|d| ts.checked_sub(d).ok()).unwrap_or(ts)
}
