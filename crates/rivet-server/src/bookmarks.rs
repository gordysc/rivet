//! Links pinned to the top of a channel.

use rivet_core::bookmarks::{Add, Bookmark, List, ListOutput, MAX_BOOKMARKS, Move, Remove, Update, check_emoji, check_title, check_url};
use rivet_core::channel::{Channel, Permissions};
use rivet_core::workspace::Role;
use rivet_core::{ApiError, BookmarkId, ChannelId, Empty, Event, EventSeq, MemberId, WorkspaceId};
use sqlx::PgConnection;

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::channels::{Access, access};
use crate::rpc::Rpc;
use crate::{App, Result};

/// The methods of [`rivet_core::bookmarks`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(add).on(update).on(move_bookmark).on(remove).on(list)
}

/// One row from the `bookmarks` table.
#[derive(Debug, sqlx::FromRow)]
struct BookmarkRow {
    /// Its ID.
    id: BookmarkId,
    /// The channel it belongs to.
    channel_id: ChannelId,
    /// The display label.
    title: String,
    /// The target `http` or `https` URL.
    url: String,
    /// Optional emoji short name.
    emoji: Option<String>,
    /// Zero-based position in the channel's bookmark bar.
    position: i32,
    /// Who added the bookmark.
    created_by: MemberId,
    /// When it was added.
    created_at: jiff_sqlx::Timestamp,
    /// When it was last changed.
    updated_at: jiff_sqlx::Timestamp,
}

impl From<BookmarkRow> for Bookmark {
    fn from(row: BookmarkRow) -> Self {
        Self {
            id: row.id,
            channel: row.channel_id,
            title: row.title,
            url: row.url,
            emoji: row.emoji,
            // Database constraint `position >= 0` guarantees the cast cannot underflow.
            position: u32::try_from(row.position).unwrap_or_default(),
            created_by: row.created_by,
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
        }
    }
}

/// Verifies the caller may add, edit, move or remove bookmarks in `channel`.
///
/// Follows the same rule as editing channel details: any full member in the channel (including
/// direct messages) or an admin on a public channel, provided the channel isn't archived.
async fn require_manage(db: &mut PgConnection, actor: &Actor, channel: ChannelId) -> Result<Channel> {
    let Access { channel, joined } = access(db, actor, channel).await?;
    let perms = Permissions::for_channel(actor.role, actor.member, &channel, joined);
    if !perms.edit_details {
        if actor.role == Role::Guest {
            return Err(ApiError::forbidden("Guests can't change channel bookmarks.").into());
        }
        if channel.archived {
            return Err(ApiError::forbidden("That channel is archived, so its bookmarks can't be changed.").into());
        }
        return Err(ApiError::forbidden("Join the channel first.").into());
    }
    Ok(channel)
}

/// Fetches one bookmark in `workspace`, returning `NotFound` if absent.
async fn find(db: &mut PgConnection, workspace: WorkspaceId, id: BookmarkId) -> Result<Bookmark> {
    let row: Option<BookmarkRow> = sqlx::query_as(
        "select id, channel_id, title, url, emoji, position, created_by, created_at, updated_at
           from bookmarks
          where id = $1 and workspace_id = $2",
    )
    .bind(id)
    .bind(workspace)
    .fetch_optional(db)
    .await?;
    Ok(row.ok_or_else(|| ApiError::not_found("That bookmark doesn't exist."))?.into())
}

/// Fetches every bookmark in `channel` in display order.
async fn fetch_channel(db: &mut PgConnection, workspace: WorkspaceId, channel: ChannelId) -> Result<Vec<Bookmark>> {
    let rows: Vec<BookmarkRow> = sqlx::query_as(
        "select id, channel_id, title, url, emoji, position, created_by, created_at, updated_at
           from bookmarks
          where channel_id = $1 and workspace_id = $2
          order by position asc",
    )
    .bind(channel)
    .bind(workspace)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Adds a bookmark at the end of a channel's bookmark bar.
async fn add(app: App, actor: Actor, req: Add) -> Result<Bookmark> {
    let title = check_title(&req.title)?;
    let url = check_url(&req.url)?;
    let emoji = req.emoji.as_deref().map(check_emoji).transpose()?.flatten();

    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_manage(change.db(), &actor, req.channel).await?;

    let (count, next_pos): (i64, i32) =
        sqlx::query_as("select count(*), coalesce(max(position) + 1, 0) from bookmarks where channel_id = $1")
            .bind(req.channel)
            .fetch_one(change.db())
            .await?;
    let limit = i64::try_from(MAX_BOOKMARKS).unwrap_or(100);
    if count >= limit {
        return Err(ApiError::invalid(format!("A channel can have up to {MAX_BOOKMARKS} bookmarks.")).into());
    }

    let id = BookmarkId::new();
    let row: BookmarkRow = sqlx::query_as(
        "insert into bookmarks (id, workspace_id, channel_id, title, url, emoji, position, created_by)
         values ($1, $2, $3, $4, $5, $6, $7, $8)
         returning id, channel_id, title, url, emoji, position, created_by, created_at, updated_at",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(req.channel)
    .bind(title)
    .bind(url)
    .bind(emoji)
    .bind(next_pos)
    .bind(actor.member)
    .fetch_one(change.db())
    .await?;

    let bookmark: Bookmark = row.into();
    change.log(Audience::Channel(bookmark.channel), &Event::BookmarkAdded { bookmark: bookmark.clone() }).await?;
    change.commit().await?;
    Ok(bookmark)
}

/// Changes a bookmark's title, link or emoji.
async fn update(app: App, actor: Actor, req: Update) -> Result<Bookmark> {
    let title = req.title.as_deref().map(check_title).transpose()?;
    let url = req.url.as_deref().map(check_url).transpose()?;
    // `None` leaves the emoji alone; `Some(None)` clears it; `Some(Some(name))` sets it.
    let emoji = req.emoji.as_deref().map(check_emoji).transpose()?;

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let before = find(change.db(), actor.workspace, req.bookmark).await?;
    require_manage(change.db(), &actor, before.channel).await?;

    let next_title = title.unwrap_or(&before.title);
    let next_url = url.unwrap_or(&before.url);
    let next_emoji = match emoji {
        Some(value) => value,
        None => before.emoji.as_deref(),
    };
    if next_title == before.title && next_url == before.url && next_emoji == before.emoji.as_deref() {
        return Ok(before);
    }

    let row: BookmarkRow = sqlx::query_as(
        "update bookmarks
            set title = $2, url = $3, emoji = $4, updated_at = now()
          where id = $1
         returning id, channel_id, title, url, emoji, position, created_by, created_at, updated_at",
    )
    .bind(before.id)
    .bind(next_title)
    .bind(next_url)
    .bind(next_emoji)
    .fetch_one(change.db())
    .await?;

    let bookmark: Bookmark = row.into();
    change.log(Audience::Channel(bookmark.channel), &Event::BookmarkUpdated { bookmark: bookmark.clone() }).await?;
    change.commit().await?;
    Ok(bookmark)
}

/// Moves a bookmark to a new zero-based position in its channel.
async fn move_bookmark(app: App, actor: Actor, req: Move) -> Result<ListOutput> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let before = find(change.db(), actor.workspace, req.bookmark).await?;
    require_manage(change.db(), &actor, before.channel).await?;

    let count: i64 =
        sqlx::query_scalar("select count(*) from bookmarks where channel_id = $1").bind(before.channel).fetch_one(change.db()).await?;
    let max_pos = u32::try_from(count.saturating_sub(1)).unwrap_or_default();
    let target = req.position.min(max_pos);
    if target == before.position {
        let bookmarks = fetch_channel(change.db(), actor.workspace, before.channel).await?;
        let seq = change.position();
        return Ok(ListOutput { bookmarks, seq });
    }

    let old_pos = i32::try_from(before.position).unwrap_or(i32::MAX);
    let new_pos = i32::try_from(target).unwrap_or(i32::MAX);
    // `bookmarks_channel_position` is deferred, so every affected row shifts in one atomic update.
    if new_pos < old_pos {
        sqlx::query(
            "update bookmarks
                set position = case when id = $2 then $4 else position + 1 end,
                    updated_at = case when id = $2 then now() else updated_at end
              where channel_id = $1 and (id = $2 or (position >= $4 and position < $3))",
        )
        .bind(before.channel)
        .bind(before.id)
        .bind(old_pos)
        .bind(new_pos)
        .execute(change.db())
        .await?;
    } else {
        sqlx::query(
            "update bookmarks
                set position = case when id = $2 then $4 else position - 1 end,
                    updated_at = case when id = $2 then now() else updated_at end
              where channel_id = $1 and (id = $2 or (position > $3 and position <= $4))",
        )
        .bind(before.channel)
        .bind(before.id)
        .bind(old_pos)
        .bind(new_pos)
        .execute(change.db())
        .await?;
    }

    let bookmarks = fetch_channel(change.db(), actor.workspace, before.channel).await?;
    let order = bookmarks.iter().map(|b| b.id).collect();
    change.log(Audience::Channel(before.channel), &Event::BookmarksReordered { channel: before.channel, order }).await?;
    let seq = change.position();
    change.commit().await?;
    Ok(ListOutput { bookmarks, seq })
}

/// Removes a bookmark and compacts the positions of those after it.
async fn remove(app: App, actor: Actor, req: Remove) -> Result<Empty> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    let before = find(change.db(), actor.workspace, req.bookmark).await?;
    require_manage(change.db(), &actor, before.channel).await?;

    sqlx::query("delete from bookmarks where id = $1").bind(before.id).execute(change.db()).await?;
    sqlx::query("update bookmarks set position = position - 1 where channel_id = $1 and position > $2")
        .bind(before.channel)
        .bind(i32::try_from(before.position).unwrap_or(i32::MAX))
        .execute(change.db())
        .await?;

    change.log(Audience::Channel(before.channel), &Event::BookmarkRemoved { channel: before.channel, bookmark: before.id }).await?;
    change.commit().await?;
    Ok(Empty {})
}

/// Lists a channel's bookmarks in display order.
async fn list(app: App, actor: Actor, req: List) -> Result<ListOutput> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    access(&mut tx, &actor, req.channel).await?;
    let seq: EventSeq =
        sqlx::query_scalar("select event_seq from workspaces where id = $1").bind(actor.workspace).fetch_one(&mut *tx).await?;
    let bookmarks = fetch_channel(&mut tx, actor.workspace, req.channel).await?;
    tx.commit().await?;
    Ok(ListOutput { bookmarks, seq })
}
