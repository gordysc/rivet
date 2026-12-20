//! Discussion comments attached to individual list items.

use rivet_core::lists::{
    AddComment, DeleteComment, EditComment, ListAccess, ListComment, ListComments, ListCommentsOutput, MAX_COMMENT_PAGE, check_comment_text,
};
use rivet_core::{ApiError, Empty, Event, EventSeq, ListCommentId, ListId, ListItemId, MemberId};

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::lists::{require_edit_content, require_view};
use crate::{App, Result};

/// One row from `list_item_comments`.
#[derive(Debug, sqlx::FromRow)]
struct CommentRow {
    /// Comment ID.
    id: ListCommentId,
    /// Owning list ID.
    list_id: ListId,
    /// Owning item ID.
    item_id: ListItemId,
    /// Member who wrote the comment.
    author_id: MemberId,
    /// Workspace event sequence of creation.
    seq: EventSeq,
    /// Comment body.
    text: String,
    /// Creation timestamp.
    created_at: jiff_sqlx::Timestamp,
    /// Last edit timestamp, if any.
    edited_at: Option<jiff_sqlx::Timestamp>,
}

impl From<CommentRow> for ListComment {
    fn from(row: CommentRow) -> Self {
        Self {
            id: row.id,
            list: row.list_id,
            item: row.item_id,
            author: row.author_id,
            seq: row.seq,
            text: row.text,
            created_at: row.created_at.to_jiff(),
            edited_at: row.edited_at.map(|t| t.to_jiff()),
        }
    }
}

/// Parses a `"{seq}:{comment_id}"` paging cursor for `lists.listComments`.
fn parse_cursor(after: Option<&str>) -> Result<Option<(EventSeq, ListCommentId)>> {
    let Some(cursor) = after else {
        return Ok(None);
    };
    let (seq_str, id_str) = cursor.split_once(':').ok_or_else(|| ApiError::invalid("That cursor isn't valid."))?;
    let seq: i64 = seq_str.parse().map_err(|_| ApiError::invalid("That cursor isn't valid."))?;
    let id: ListCommentId = id_str.parse().map_err(|_| ApiError::invalid("That cursor isn't valid."))?;
    Ok(Some((EventSeq(seq), id)))
}

/// Handles `lists.addComment`, posting a comment on an item and incrementing `comment_count`.
pub(super) async fn add_comment(app: App, actor: Actor, req: AddComment) -> Result<ListComment> {
    let text = check_comment_text(&req.text)?.to_owned();
    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(app.now())?);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_edit_content(change.db(), &actor, req.list).await?;

    let comment_count: Option<i32> =
        sqlx::query_scalar("select comment_count from list_items where workspace_id = $1 and list_id = $2 and id = $3")
            .bind(actor.workspace)
            .bind(req.list)
            .bind(req.item)
            .fetch_optional(change.db())
            .await?;
    let Some(count) = comment_count else {
        return Err(ApiError::not_found("That item doesn't exist.").into());
    };
    if usize::try_from(count).unwrap_or(usize::MAX) >= app.list_limits.comments_per_item {
        return Err(ApiError::invalid(format!("An item can have up to {} comments.", app.list_limits.comments_per_item)).into());
    }

    let id = ListCommentId::new();
    let seq = change.reserve();
    let row: CommentRow = sqlx::query_as(
        "insert into list_item_comments (id, workspace_id, list_id, item_id, author_id, seq, text, created_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8)
         returning id, list_id, item_id, author_id, seq, text, created_at, edited_at",
    )
    .bind(id)
    .bind(actor.workspace)
    .bind(req.list)
    .bind(req.item)
    .bind(actor.member)
    .bind(seq)
    .bind(&text)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    sqlx::query("update list_items set comment_count = comment_count + 1, updated_at = $2 where id = $1")
        .bind(req.item)
        .bind(now_sql)
        .execute(change.db())
        .await?;

    let comment: ListComment = row.into();
    change.log_at(seq, Audience::List(req.list), &Event::ListCommentAdded { comment: comment.clone() }).await?;
    change.commit().await?;
    Ok(comment)
}

/// Handles `lists.editComment`, updating the body text of the caller's own comment.
pub(super) async fn edit_comment(app: App, actor: Actor, req: EditComment) -> Result<ListComment> {
    let text = check_comment_text(&req.text)?.to_owned();
    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(app.now())?);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_edit_content(change.db(), &actor, req.list).await?;

    let existing: Option<CommentRow> = sqlx::query_as(
        "select id, list_id, item_id, author_id, seq, text, created_at, edited_at
           from list_item_comments
          where workspace_id = $1 and list_id = $2 and item_id = $3 and id = $4",
    )
    .bind(actor.workspace)
    .bind(req.list)
    .bind(req.item)
    .bind(req.comment)
    .fetch_optional(change.db())
    .await?;
    let Some(existing) = existing else {
        return Err(ApiError::not_found("That comment doesn't exist.").into());
    };
    if existing.author_id != actor.member {
        return Err(ApiError::forbidden("You can only edit your own comments.").into());
    }
    if existing.text == text {
        return Ok(existing.into());
    }

    let updated: CommentRow = sqlx::query_as(
        "update list_item_comments set text = $5, edited_at = $6
          where workspace_id = $1 and list_id = $2 and item_id = $3 and id = $4
         returning id, list_id, item_id, author_id, seq, text, created_at, edited_at",
    )
    .bind(actor.workspace)
    .bind(req.list)
    .bind(req.item)
    .bind(req.comment)
    .bind(&text)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    let comment: ListComment = updated.into();
    change.log(Audience::List(req.list), &Event::ListCommentUpdated { comment: comment.clone() }).await?;
    change.commit().await?;
    Ok(comment)
}

/// Handles `lists.deleteComment`, deleting a comment written by the caller (or any comment for a
/// list manager) and decrementing `comment_count`.
pub(super) async fn delete_comment(app: App, actor: Actor, req: DeleteComment) -> Result<Empty> {
    let now_sql = jiff_sqlx::Timestamp::from(crate::reminders::pg_timestamp(app.now())?);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let resolved = require_edit_content(change.db(), &actor, req.list).await?;

    let author: Option<MemberId> = sqlx::query_scalar(
        "select author_id from list_item_comments
          where workspace_id = $1 and list_id = $2 and item_id = $3 and id = $4",
    )
    .bind(actor.workspace)
    .bind(req.list)
    .bind(req.item)
    .bind(req.comment)
    .fetch_optional(change.db())
    .await?;
    let Some(author) = author else {
        return Err(ApiError::not_found("That comment doesn't exist.").into());
    };
    if author != actor.member && resolved.access < ListAccess::Manage {
        return Err(ApiError::forbidden("You can only delete your own comments.").into());
    }

    sqlx::query("delete from list_item_comments where workspace_id = $1 and list_id = $2 and item_id = $3 and id = $4")
        .bind(actor.workspace)
        .bind(req.list)
        .bind(req.item)
        .bind(req.comment)
        .execute(change.db())
        .await?;
    sqlx::query("update list_items set comment_count = greatest(comment_count - 1, 0), updated_at = $2 where id = $1")
        .bind(req.item)
        .bind(now_sql)
        .execute(change.db())
        .await?;

    change.log(Audience::List(req.list), &Event::ListCommentDeleted { list: req.list, item: req.item, comment: req.comment }).await?;
    change.commit().await?;
    Ok(Empty {})
}

/// Handles `lists.listComments`, returning one keyset-paged slice of comments oldest first.
pub(super) async fn list_comments(app: App, actor: Actor, req: ListComments) -> Result<ListCommentsOutput> {
    let cursor = parse_cursor(req.after.as_deref())?;
    let limit = i64::from(req.limit.clamp(1, MAX_COMMENT_PAGE));

    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    require_view(&mut tx, &actor, req.list).await?;

    let item_exists: bool =
        sqlx::query_scalar("select exists(select from list_items where workspace_id = $1 and list_id = $2 and id = $3)")
            .bind(actor.workspace)
            .bind(req.list)
            .bind(req.item)
            .fetch_one(&mut *tx)
            .await?;
    if !item_exists {
        return Err(ApiError::not_found("That item doesn't exist.").into());
    }

    let seq: EventSeq =
        sqlx::query_scalar("select event_seq from workspaces where id = $1").bind(actor.workspace).fetch_one(&mut *tx).await?;

    let mut rows: Vec<CommentRow> = match cursor {
        None => {
            sqlx::query_as(
                "select id, list_id, item_id, author_id, seq, text, created_at, edited_at
                   from list_item_comments
                  where workspace_id = $1 and list_id = $2 and item_id = $3
                  order by seq asc, id asc
                  limit $4",
            )
            .bind(actor.workspace)
            .bind(req.list)
            .bind(req.item)
            .bind(limit + 1)
            .fetch_all(&mut *tx)
            .await?
        }
        Some((after_seq, after_id)) => {
            sqlx::query_as(
                "select id, list_id, item_id, author_id, seq, text, created_at, edited_at
                   from list_item_comments
                  where workspace_id = $1 and list_id = $2 and item_id = $3
                    and (seq, id) > ($4, $5)
                  order by seq asc, id asc
                  limit $6",
            )
            .bind(actor.workspace)
            .bind(req.list)
            .bind(req.item)
            .bind(after_seq)
            .bind(after_id)
            .bind(limit + 1)
            .fetch_all(&mut *tx)
            .await?
        }
    };
    tx.commit().await?;

    let wanted = usize::try_from(limit).unwrap_or_default();
    let more = rows.len() > wanted;
    rows.truncate(wanted);
    let next = rows.last().filter(|_| more).map(|row| format!("{}:{}", row.seq, row.id));
    let comments = rows.into_iter().map(Into::into).collect();
    Ok(ListCommentsOutput { comments, next, seq })
}
