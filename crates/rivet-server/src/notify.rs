//! Member notification preferences and per-channel notification overrides.
//!
//! Every preference and override belongs strictly to the calling member. They are included in that
//! member's `workspaces.boot` snapshot and synced across their devices through [`Audience::Member`]
//! events only; no other member, including workspace admins, can read or change them.

use rivet_core::channel::Membership;
use rivet_core::notify::{ChannelLevel, Get, Level, Preferences, Set, SetChannel, normalize_keywords};
use rivet_core::{ApiError, Event, MemberId, WorkspaceId};
use sqlx::PgConnection;

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::rpc::Rpc;
use crate::{App, Result, channels};

/// The methods of [`rivet_core::notify`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(get).on(set).on(set_channel)
}

/// Private notification preference columns read from one `members` row.
///
/// Intentionally omits `#[derive(Debug)]` so keyword values cannot be formatted into logs.
#[derive(sqlx::FromRow)]
struct PreferencesRow {
    /// Workspace-wide default notification level.
    notify_level: Level,
    /// Whether replies in followed threads trigger notifications.
    notify_thread_replies: bool,
    /// Normalized keywords that trigger notifications.
    notify_keywords: Vec<String>,
    /// Whether notifications may show the message text.
    notify_show_preview: bool,
    /// Whether notifications play a sound.
    notify_sound: bool,
}

impl From<PreferencesRow> for Preferences {
    fn from(row: PreferencesRow) -> Self {
        Self {
            level: row.notify_level,
            thread_replies: row.notify_thread_replies,
            keywords: row.notify_keywords,
            show_preview: row.notify_show_preview,
            sound: row.notify_sound,
        }
    }
}

/// Loads one member's private workspace-wide notification preferences.
///
/// # Errors
///
/// Returns an error when the member row does not exist in `workspace` or Postgres fails.
pub async fn fetch(db: &mut PgConnection, workspace: WorkspaceId, member: MemberId) -> Result<Preferences> {
    let row: PreferencesRow = sqlx::query_as(
        "select notify_level, notify_thread_replies, notify_keywords, notify_show_preview, notify_sound
           from members
          where id = $1 and workspace_id = $2",
    )
    .bind(member)
    .bind(workspace)
    .fetch_one(db)
    .await?;
    Ok(row.into())
}

/// Handles `notifications.get`, returning the caller's own workspace-wide preferences.
async fn get(app: App, actor: Actor, _: Get) -> Result<Preferences> {
    let mut conn = app.db.acquire().await?;
    fetch(&mut conn, actor.workspace, actor.member).await
}

/// Handles `notifications.set`, applying partial updates to the caller's workspace-wide
/// preferences and logging [`Event::NotificationsUpdated`] to the caller's devices only.
async fn set(app: App, actor: Actor, req: Set) -> Result<Preferences> {
    // Validate and normalize keywords before taking the workspace write lock. `Option::transpose`
    // turns `Option<Result<Vec<String>, ApiError>>` into `Result<Option<Vec<String>>, ApiError>`,
    // and `?` converts `ApiError` into `crate::Error` via `From<ApiError>`.
    let keywords = req.keywords.as_deref().map(normalize_keywords).transpose()?;

    if req.level.is_none() && req.thread_replies.is_none() && keywords.is_none() && req.show_preview.is_none() && req.sound.is_none() {
        let mut conn = app.db.acquire().await?;
        return fetch(&mut conn, actor.workspace, actor.member).await;
    }

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let before = fetch(change.db(), actor.workspace, actor.member).await?;
    let next = Preferences {
        level: req.level.unwrap_or(before.level),
        thread_replies: req.thread_replies.unwrap_or(before.thread_replies),
        keywords: keywords.unwrap_or_else(|| before.keywords.clone()),
        show_preview: req.show_preview.unwrap_or(before.show_preview),
        sound: req.sound.unwrap_or(before.sound),
    };
    if next == before {
        // Drop `change` without committing so repeating the same preferences emits no event.
        return Ok(before);
    }

    sqlx::query(
        "update members
            set notify_level = $3,
                notify_thread_replies = $4,
                notify_keywords = $5,
                notify_show_preview = $6,
                notify_sound = $7
          where id = $1 and workspace_id = $2",
    )
    .bind(actor.member)
    .bind(actor.workspace)
    .bind(next.level)
    .bind(next.thread_replies)
    .bind(&next.keywords)
    .bind(next.show_preview)
    .bind(next.sound)
    .execute(change.db())
    .await?;

    // Clone `next` into the event so we can still return the owned value to the caller.
    let event = Event::NotificationsUpdated { preferences: next.clone() };
    change.log(Audience::Member(actor.member), &event).await?;
    change.commit().await?;
    Ok(next)
}

/// Handles `channels.setNotifications`, applying partial updates to the caller's notification
/// override for one channel they belong to.
async fn set_channel(app: App, actor: Actor, req: SetChannel) -> Result<Membership> {
    let (mut change, actor) = Change::begin(&app, actor).await?;
    // Scope the lookup to `actor.workspace` and `actor.member` so channels in other workspaces or
    // channels the caller isn't in both answer "not found" without revealing whether they exist.
    let current: Option<(ChannelLevel, bool)> = sqlx::query_as(
        "select cm.notify_level, cm.notify_everyone
           from channel_members cm
           join channels c on c.id = cm.channel_id
          where cm.channel_id = $1 and cm.member_id = $2 and c.workspace_id = $3",
    )
    .bind(req.channel)
    .bind(actor.member)
    .bind(actor.workspace)
    .fetch_optional(change.db())
    .await?;
    let Some((level, mention_everyone)) = current else {
        return Err(ApiError::not_found("That channel doesn't exist, or you aren't in it.").into());
    };

    let next_level = req.level.unwrap_or(level);
    let next_everyone = req.mention_everyone.unwrap_or(mention_everyone);
    if (next_level, next_everyone) == (level, mention_everyone) {
        return Ok(channels::entry(change.db(), req.channel, actor.member).await?.membership);
    }

    sqlx::query("update channel_members set notify_level = $3, notify_everyone = $4 where channel_id = $1 and member_id = $2")
        .bind(req.channel)
        .bind(actor.member)
        .bind(next_level)
        .bind(next_everyone)
        .execute(change.db())
        .await?;

    let membership = channels::entry(change.db(), req.channel, actor.member).await?.membership;
    let event = Event::MembershipUpdated { channel: req.channel, membership: membership.clone() };
    change.log(Audience::Member(actor.member), &event).await?;
    change.commit().await?;
    Ok(membership)
}
