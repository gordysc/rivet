//! Workspace members: profiles, statuses, do not disturb, and who guests may see.
//!
//! # Guest visibility
//!
//! Full members see everyone in their workspace. Guests see only themselves and people they share
//! at least one channel with. That rule is enforced in one place here:
//!
//! - [`visible`] filters the list returned by `workspaces.boot`.
//! - [`visible_peer_ids`] gives the gateway the current set of members a guest may see while
//!   replaying stored events.
//! - [`all_visible`] checks targets before opening a direct message or inviting to a channel.
//! - [`visible_ids`] filters mention targets when a guest posts a message.
//! - `push_visible_filter` appends the same SQL predicate inside ranked search queries so
//!   search name resolution and the quick switcher stay indexed within the 20 ms budget at
//!   50,000 members.
//! - [`announce`] logs [`Event::MemberUpdated`] once for [`Audience::Regulars`] (so broadcasting
//!   stays O(1) for full members) and once per visible guest as [`Audience::Member`].
//! - [`introduce_on_join`] runs when one or more people are added to a channel: any guest who can
//!   now see a colleague for the first time receives [`Event::MemberUpdated`] for them before
//!   [`Event::ChannelJoined`], so their client has every profile it needs without reloading.
//! - [`hide_on_leave`], [`lost_peers_on_delete`], and [`announce_removed`] log
//!   [`Event::MemberRemoved`] to any guest who loses their last shared channel with a colleague.

use std::collections::HashSet;
use std::time::Duration;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use rivet_core::member::{
    DndSchedule, List, ListOutput, MAX_DISPLAY_NAME, MAX_FULL_NAME, MAX_PHONE, MAX_PRONOUNS, MAX_STATUS_TEXT, MAX_TITLE, Member, SetDnd,
    SetStatus, Status, Update, UpdateProfile,
};
use rivet_core::workspace::Role;
use rivet_core::{ApiError, ChannelId, Event, MemberId, WorkspaceId, markup};
use sqlx::types::Json;
use sqlx::{PgConnection, Postgres, QueryBuilder};
use tokio::time::{self, MissedTickBehavior};
use tracing::Instrument as _;
use uuid::Uuid;

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::metrics::Worker;
use crate::rpc::Rpc;
use crate::{App, Error, Result, scheduled_statuses};

/// Members returned on one page of `members.list`.
const PAGE: usize = 50;

/// How often to look for expired statuses.
const EXPIRE_INTERVAL: Duration = Duration::from_secs(1);
/// How many workspaces to inspect in one pass.
const EXPIRE_WORKSPACES: i64 = 20;
/// How many expired statuses to clear in one workspace transaction.
const EXPIRE_BATCH: i64 = 50;

/// Expands at compile time to the column list matching [`MemberRow`], optionally prefixed with a
/// table alias such as `"m."`. Keeping one copy guarantees adding a column updates every query.
macro_rules! member_columns {
    () => {
        member_columns!("")
    };
    ($p:literal) => {
        concat!(
            $p,
            "id, ",
            $p,
            "display_name, ",
            $p,
            "full_name, ",
            $p,
            "title, ",
            $p,
            "pronouns, ",
            $p,
            "phone, ",
            $p,
            "time_zone, ",
            $p,
            "status_emoji, ",
            $p,
            "status_text, ",
            $p,
            "status_until, ",
            $p,
            "status_pause_notifications, ",
            $p,
            "dnd_paused_until, ",
            $p,
            "dnd_schedule, ",
            $p,
            "role, ",
            $p,
            "is_bot, ",
            $p,
            "deactivated_at, ",
            $p,
            "deactivated_by, ",
            $p,
            "left_voluntarily, ",
            $p,
            "guest_expires_at, ",
            $p,
            "joined_at"
        )
    };
}
pub(crate) use member_columns;

/// The methods of [`rivet_core::member`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    scheduled_statuses::routes(rpc.on(list).on(update_profile).on(set_status).on(set_dnd))
}

/// A row read from `members` using [`member_columns!`].
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct MemberRow {
    /// Member ID.
    pub(crate) id: MemberId,
    /// Display name shown in mentions and headers.
    pub(crate) display_name: String,
    /// Full name.
    pub(crate) full_name: String,
    /// Job title, empty when unset.
    pub(crate) title: String,
    /// Pronouns, empty when unset.
    pronouns: String,
    /// Phone number, empty when unset.
    pub(crate) phone: String,
    /// Canonical IANA time zone name, or `None` when unset.
    pub(crate) time_zone: Option<String>,
    /// Status emoji short name, empty when unset.
    status_emoji: String,
    /// Status note, empty when unset.
    status_text: String,
    /// When the status expires, if ever.
    status_until: Option<jiff_sqlx::Timestamp>,
    /// Whether notifications are paused while the current status is active.
    status_pause_notifications: bool,
    /// When an ad-hoc do not disturb pause ends, if set.
    dnd_paused_until: Option<jiff_sqlx::Timestamp>,
    /// Daily do not disturb schedule stored as JSONB.
    dnd_schedule: Option<Json<DndSchedule>>,
    /// Workspace role.
    pub(crate) role: Role,
    /// Whether this member is a bot owned by a workspace app rather than a person.
    pub(crate) is_bot: bool,
    /// When the member was deactivated, or `None` while active.
    pub(crate) deactivated_at: Option<jiff_sqlx::Timestamp>,
    /// Admin who deactivated this member, or `None` while active or after voluntary departure.
    #[expect(dead_code, reason = "stored for attribution and loaded by member_columns!")]
    pub(crate) deactivated_by: Option<MemberId>,
    /// Whether `deactivated_at` came from `members.leave` rather than admin deactivation.
    pub(crate) left_voluntarily: bool,
    /// Optional end date for guest access.
    pub(crate) guest_expires_at: Option<jiff_sqlx::Timestamp>,
    /// When the member joined the workspace.
    joined_at: jiff_sqlx::Timestamp,
}

impl MemberRow {
    /// Whether this row is inactive at `now` (explicitly deactivated or past its guest end date).
    pub(crate) fn is_inactive(&self, now: Timestamp) -> bool {
        self.deactivated_at.is_some() || (self.role == Role::Guest && self.guest_expires_at.is_some_and(|until| until.to_jiff() <= now))
    }

    /// Timestamp when an admin or guest expiry ended this member's access, or `None` if active or
    /// departed voluntarily without expiry.
    pub(crate) fn access_ended_at(&self, now: Timestamp) -> Option<Timestamp> {
        let admin_ended = self.deactivated_at.filter(|_| !self.left_voluntarily).map(|t| t.to_jiff());
        let guest_expired =
            (self.role == Role::Guest).then_some(self.guest_expires_at).flatten().map(|t| t.to_jiff()).filter(|&until| until <= now);
        match (admin_ended, guest_expired) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }

    /// Returns the raw status columns stored on this row before expiry filtering.
    pub(crate) fn raw_status(&self) -> (&str, &str, Option<Timestamp>, bool) {
        (&self.status_emoji, &self.status_text, self.status_until.map(|t| t.to_jiff()), self.status_pause_notifications)
    }

    /// Converts the stored row into a [`Member`], hiding any status or pause already expired at
    /// `now` so readers never observe stale entries while waiting for background cleanup.
    pub(crate) fn into_member(self, now: Timestamp) -> Member {
        let deactivated = self.is_inactive(now);
        let status_until = self.status_until.map(|t| t.to_jiff());
        let has_status = !self.status_emoji.is_empty() || !self.status_text.is_empty();
        // `then_some` moves the strings into `Status` eagerly, then `filter` drops an expired one.
        let status = has_status
            .then_some(Status {
                emoji: self.status_emoji,
                text: self.status_text,
                until: status_until,
                pause_notifications: self.status_pause_notifications,
            })
            .filter(|status| status.is_active(now));
        let paused_until = self.dnd_paused_until.map(|t| t.to_jiff()).filter(|&until| now < until);
        let guest_expires_at = (self.role == Role::Guest).then_some(self.guest_expires_at).flatten().map(|t| t.to_jiff());
        Member {
            id: self.id,
            display_name: self.display_name,
            full_name: self.full_name,
            title: self.title,
            pronouns: self.pronouns,
            phone: self.phone,
            time_zone: self.time_zone,
            status,
            paused_until,
            // Unwrap sqlx's `Json` wrapper into the plain `DndSchedule`.
            dnd_schedule: self.dnd_schedule.map(|schedule| schedule.0),
            role: self.role,
            bot: self.is_bot,
            deactivated,
            guest_expires_at,
            joined_at: self.joined_at.to_jiff(),
        }
    }
}

/// Appends a SQL `where` predicate restricting `members` table `alias` to members of `workspace`
/// that `guest` may see: themselves and everyone who shares at least one channel with them.
pub(crate) fn push_guest_visible_filter(qb: &mut QueryBuilder<Postgres>, workspace: WorkspaceId, guest: MemberId, alias: &'static str) {
    qb.push(alias)
        .push(".workspace_id = ")
        .push_bind(workspace)
        .push(" and (")
        .push(alias)
        .push(".id = ")
        .push_bind(guest)
        .push(
            " or exists (select from channel_members mine \
             join channel_members theirs on theirs.channel_id = mine.channel_id \
             where mine.member_id = ",
        )
        .push_bind(guest)
        .push(" and theirs.member_id = ")
        .push(alias)
        .push(".id))");
}

/// Appends a SQL `where` predicate restricting `members` table `alias` to members of
/// `actor.workspace` that `actor` may see: everyone for full members, and only themselves plus
/// people sharing at least one channel for guests.
///
/// Shared by [`visible`], [`all_visible`], [`visible_ids`] and [`crate::search`]. Search name
/// resolution and the quick switcher run ranked SQL queries over workspaces with up to 50,000
/// members and must stay under 20 ms, so they compose this predicate directly into indexed SQL
/// rather than materialising every visible member in Rust.
pub(crate) fn push_visible_filter(qb: &mut QueryBuilder<Postgres>, actor: &Actor, alias: &'static str) {
    if actor.can_read_all_members() {
        qb.push(alias).push(".workspace_id = ").push_bind(actor.workspace);
    } else {
        push_guest_visible_filter(qb, actor.workspace, actor.member, alias);
    }
}

/// Appends a SQL predicate restricting `members` table `alias` to active members at `now`: not
/// deactivated, and not a guest whose end date has passed.
pub(crate) fn push_active_filter(qb: &mut QueryBuilder<Postgres>, alias: &'static str, now: Timestamp) {
    qb.push(alias)
        .push(".deactivated_at is null and (")
        .push(alias)
        .push(".role <> 'guest' or ")
        .push(alias)
        .push(".guest_expires_at is null or ")
        .push(alias)
        .push(".guest_expires_at > ")
        .push_bind(jiff_sqlx::Timestamp::from(now))
        .push(")");
}

/// Every member of the workspace the caller may see at `now`, ordered by when they joined.
///
/// # Errors
///
/// When the database does.
pub async fn visible(db: &mut PgConnection, actor: &Actor, now: Timestamp) -> Result<Vec<Member>> {
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(concat!("select ", member_columns!("m."), " from members m where "));
    push_visible_filter(&mut qb, actor, "m");
    qb.push(" order by m.joined_at, m.id");
    let rows: Vec<MemberRow> = qb.build_query_as().fetch_all(db).await?;
    // `collect()` builds the `Vec<Member>` inferred from the return type.
    Ok(rows.into_iter().map(|row| row.into_member(now)).collect())
}

/// Whether every ID in `ids` is an active member of the workspace that `actor` may see.
///
/// # Errors
///
/// When the database does.
pub async fn all_visible(db: &mut PgConnection, actor: &Actor, ids: &[MemberId]) -> Result<bool> {
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new("select count(*) from members m where ");
    push_visible_filter(&mut qb, actor, "m");
    qb.push(" and m.id = any(").push_bind(ids.to_vec()).push(") and m.deactivated_at is null");
    let found: i64 = qb.build_query_scalar().fetch_one(db).await?;
    Ok(usize::try_from(found) == Ok(ids.len()))
}

/// Every member ID that a guest may see in `workspace` right now: themselves and everyone who
/// shares at least one channel with them.
///
/// # Errors
///
/// When the database does.
pub async fn visible_peer_ids(db: &mut PgConnection, workspace: WorkspaceId, guest: MemberId) -> Result<HashSet<MemberId>> {
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new("select m.id from members m where ");
    push_guest_visible_filter(&mut qb, workspace, guest, "m");
    let ids: Vec<MemberId> = qb.build_query_scalar().fetch_all(db).await?;
    // `collect()` moves each `MemberId` into a `HashSet` for O(1) replay filtering.
    Ok(ids.into_iter().collect())
}

/// Filters `ids` to the members of `actor.workspace` that `actor` may see.
///
/// # Errors
///
/// When the database does.
pub async fn visible_ids(db: &mut PgConnection, actor: &Actor, ids: &[MemberId]) -> Result<Vec<MemberId>> {
    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new("select m.id from members m where ");
    push_visible_filter(&mut qb, actor, "m");
    qb.push(" and m.id = any(").push_bind(ids.to_vec()).push(")");
    Ok(qb.build_query_scalar().fetch_all(db).await?)
}

/// Logs [`Event::MemberUpdated`] for everyone who may see `member`.
///
/// # Errors
///
/// When the database does.
pub async fn announce(change: &mut Change, member: Member) -> Result<()> {
    announce_tagged(change, member, None).await
}

/// Logs [`Event::MemberUpdated`] for `member`, tagging only the primary `Audience::Regulars` row
/// with `app_event_kind` so guest-specific copies never emit duplicate outgoing app events.
///
/// # Errors
///
/// When the database does.
pub(crate) async fn announce_tagged(change: &mut Change, member: Member, app_event_kind: Option<&str>) -> Result<()> {
    let id = member.id;
    let is_guest = member.role == Role::Guest;
    // Move `member` into one `Event` value and borrow `&event` for every recipient logged below.
    let event = Event::MemberUpdated { member };
    change.log_tagged(Audience::Regulars, &event, app_event_kind).await?;
    if is_guest {
        change.log(Audience::Member(id), &event).await?;
    }
    let guests: Vec<MemberId> = sqlx::query_scalar(
        "select distinct m.id
           from channel_members theirs
           join channel_members mine on mine.channel_id = theirs.channel_id
           join members m on m.id = mine.member_id
          where theirs.member_id = $1 and m.role = 'guest' and m.deactivated_at is null and m.id <> $1
          order by m.id",
    )
    .bind(id)
    .fetch_all(change.db())
    .await?;
    for guest in guests {
        change.log(Audience::Member(guest), &event).await?;
    }
    Ok(())
}

/// Sends [`Event::MemberUpdated`] to any guest who meets someone new when `joined` is added to
/// `channel`. Call after inserting `(channel, joined)` into `channel_members` and before logging
/// [`Event::ChannelJoined`].
///
/// Handles both single joins and multi-member invites without emitting duplicate events: newly
/// added guests are introduced to every unseen member of `channel` (including other members of the
/// same batch), while previously existing guests in `channel` are introduced only to `joined`.
///
/// # Errors
///
/// When the database does.
pub async fn introduce_on_join(change: &mut Change, channel: ChannelId, joined: &[MemberId]) -> Result<()> {
    if joined.is_empty() {
        return Ok(());
    }
    let now = Timestamp::now();

    // Newly added guests: send every member of `channel` they didn't already share another channel with.
    let new_guests: Vec<MemberId> =
        sqlx::query_scalar("select id from members where id = any($1) and role = 'guest' and deactivated_at is null order by id")
            .bind(joined)
            .fetch_all(change.db())
            .await?;
    for guest in new_guests {
        let peers: Vec<MemberRow> = sqlx::query_as(concat!(
            "select ",
            member_columns!("m."),
            " from channel_members cm
               join members m on m.id = cm.member_id
              where cm.channel_id = $1 and m.id <> $2
                and not exists (
                    select from channel_members mine
                      join channel_members theirs on theirs.channel_id = mine.channel_id
                     where mine.member_id = $2 and theirs.member_id = m.id and mine.channel_id <> $1
                )
              order by m.joined_at, m.id"
        ))
        .bind(channel)
        .bind(guest)
        .fetch_all(change.db())
        .await?;
        for peer in peers {
            change.log(Audience::Member(guest), &Event::MemberUpdated { member: peer.into_member(now) }).await?;
        }
    }

    // Previously existing active guests in `channel` (excluding `joined`, who were handled above).
    let existing_guests: Vec<MemberId> = sqlx::query_scalar(
        "select m.id
           from channel_members cm
           join members m on m.id = cm.member_id
          where cm.channel_id = $1 and m.role = 'guest' and m.deactivated_at is null and not (m.id = any($2))
          order by m.id",
    )
    .bind(channel)
    .bind(joined)
    .fetch_all(change.db())
    .await?;
    if existing_guests.is_empty() {
        return Ok(());
    }

    let joined_rows: Vec<MemberRow> =
        sqlx::query_as(concat!("select ", member_columns!(), " from members where id = any($1) order by joined_at, id"))
            .bind(joined)
            .fetch_all(change.db())
            .await?;
    for row in joined_rows {
        let member = row.into_member(now);
        let id = member.id;
        let unseen: Vec<MemberId> = sqlx::query_scalar(
            "select g
               from unnest($1::uuid[]) as g
              where not exists (
                  select from channel_members mine
                    join channel_members theirs on theirs.channel_id = mine.channel_id
                   where mine.member_id = g and theirs.member_id = $2 and mine.channel_id <> $3
              )
              order by g",
        )
        .bind(&existing_guests)
        .bind(id)
        .bind(channel)
        .fetch_all(change.db())
        .await?;
        if !unseen.is_empty() {
            let event = Event::MemberUpdated { member };
            for guest in unseen {
                change.log(Audience::Member(guest), &event).await?;
            }
        }
    }
    Ok(())
}

/// Logs [`Event::MemberRemoved`] to any guest who no longer shares a channel with someone after
/// `left` was removed from `channel`. Call after deleting `(channel, left)` from `channel_members`.
///
/// # Errors
///
/// When the database does.
pub async fn hide_on_leave(change: &mut Change, channel: ChannelId, left: MemberId) -> Result<()> {
    let left_is_active_guest: bool =
        sqlx::query_scalar("select exists(select from members where id = $1 and role = 'guest' and deactivated_at is null)")
            .bind(left)
            .fetch_one(change.db())
            .await?;
    if left_is_active_guest {
        // Tell the departing guest to drop every remaining member of `channel` they share no other channel with.
        let lost: Vec<MemberId> = sqlx::query_scalar(
            "select cm.member_id
               from channel_members cm
              where cm.channel_id = $1 and cm.member_id <> $2
                and not exists (
                    select from channel_members mine
                      join channel_members theirs on theirs.channel_id = mine.channel_id
                     where mine.member_id = $2 and theirs.member_id = cm.member_id
                )
              order by cm.member_id",
        )
        .bind(channel)
        .bind(left)
        .fetch_all(change.db())
        .await?;
        for peer in lost {
            change.log(Audience::Member(left), &Event::MemberRemoved { member: peer }).await?;
        }
    }

    // Tell every active guest remaining in `channel` who now shares no channel with `left` to drop them.
    let guests: Vec<MemberId> = sqlx::query_scalar(
        "select m.id
           from channel_members cm
           join members m on m.id = cm.member_id
          where cm.channel_id = $1 and m.role = 'guest' and m.deactivated_at is null and m.id <> $2
            and not exists (
                select from channel_members mine
                  join channel_members theirs on theirs.channel_id = mine.channel_id
                 where mine.member_id = m.id and theirs.member_id = $2
            )
          order by m.id",
    )
    .bind(channel)
    .bind(left)
    .fetch_all(change.db())
    .await?;
    if !guests.is_empty() {
        let event = Event::MemberRemoved { member: left };
        for guest in guests {
            change.log(Audience::Member(guest), &event).await?;
        }
    }
    Ok(())
}

/// Finds `(guest, peer)` pairs that will share no channels once `channel` is deleted.
///
/// Must be called before deleting the channel row because `on delete cascade` removes its
/// `channel_members` rows.
///
/// # Errors
///
/// When the database does.
pub async fn lost_peers_on_delete(db: &mut PgConnection, channel: ChannelId) -> Result<Vec<(MemberId, MemberId)>> {
    Ok(sqlx::query_as(
        "select g.id, p_cm.member_id
           from channel_members g_cm
           join members g on g.id = g_cm.member_id
           join channel_members p_cm on p_cm.channel_id = g_cm.channel_id
          where g_cm.channel_id = $1
            and g.role = 'guest'
            and g.deactivated_at is null
            and p_cm.member_id <> g.id
            and not exists (
                select from channel_members mine
                  join channel_members theirs on theirs.channel_id = mine.channel_id
                 where mine.member_id = g.id and theirs.member_id = p_cm.member_id and mine.channel_id <> $1
            )
          order by g.id, p_cm.member_id",
    )
    .bind(channel)
    .fetch_all(db)
    .await?)
}

/// Logs [`Event::MemberRemoved`] for every `(guest, peer)` pair collected by [`lost_peers_on_delete`].
///
/// # Errors
///
/// When the database does.
pub async fn announce_removed(change: &mut Change, pairs: Vec<(MemberId, MemberId)>) -> Result<()> {
    for (guest, peer) in pairs {
        change.log(Audience::Member(guest), &Event::MemberRemoved { member: peer }).await?;
    }
    Ok(())
}

/// Fetches one member of `workspace` regardless of active status, or `None` if absent.
///
/// # Errors
///
/// When the database does.
pub(crate) async fn fetch_member(db: &mut PgConnection, workspace: WorkspaceId, id: MemberId) -> Result<Option<MemberRow>> {
    let row: Option<MemberRow> = sqlx::query_as(concat!("select ", member_columns!(), " from members where workspace_id = $1 and id = $2"))
        .bind(workspace)
        .bind(id)
        .fetch_optional(db)
        .await?;
    Ok(row)
}

/// Fetches a workspace's member row for `account` regardless of active status, or `None` if absent.
///
/// # Errors
///
/// When the database does.
pub(crate) async fn fetch_member_by_account(
    db: &mut PgConnection,
    workspace: WorkspaceId,
    account: rivet_core::AccountId,
) -> Result<Option<MemberRow>> {
    let row: Option<MemberRow> =
        sqlx::query_as(concat!("select ", member_columns!(), " from members where workspace_id = $1 and account_id = $2"))
            .bind(workspace)
            .bind(account)
            .fetch_optional(db)
            .await?;
    Ok(row)
}

/// Fetches one active member of `workspace` at `now`, or returns `NotFound` without leaking
/// whether the ID belongs to another workspace, a deactivated account, or an expired guest.
async fn fetch_active(db: &mut PgConnection, workspace: WorkspaceId, id: MemberId, now: Timestamp) -> Result<MemberRow> {
    let row: Option<MemberRow> = sqlx::query_as(concat!(
        "select ",
        member_columns!(),
        " from members where workspace_id = $1 and id = $2
            and deactivated_at is null
            and (role <> 'guest' or guest_expires_at is null or guest_expires_at > $3)"
    ))
    .bind(workspace)
    .bind(id)
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_optional(db)
    .await?;
    // `?` converts `ApiError` into `crate::Error` through `From<ApiError>`.
    Ok(row.ok_or_else(|| ApiError::not_found("That member doesn't exist."))?)
}

/// Trims and validates a single-line profile or status text field against its character limit.
pub(crate) fn check_line(value: &str, max: usize, label: &str, required: bool) -> Result<String> {
    let trimmed = value.trim();
    if required && trimmed.is_empty() {
        return Err(ApiError::invalid(format!("Enter a {}.", label.to_lowercase())).into());
    }
    if trimmed.chars().count() > max {
        return Err(ApiError::invalid(format!("{label} can be up to {max} characters.")).into());
    }
    if trimmed.chars().any(char::is_control) {
        return Err(ApiError::invalid(format!("{label} must be one line.")).into());
    }
    Ok(trimmed.to_owned())
}

/// Validates and canonicalizes an IANA time zone name; an empty string clears it to `None`.
pub(crate) fn check_time_zone(value: &str) -> Result<Option<String>> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let tz = TimeZone::get(trimmed)
        .ok()
        .and_then(|tz| tz.iana_name().map(str::to_owned))
        .ok_or_else(|| ApiError::invalid("Use an IANA time zone name, such as America/New_York."))?;
    Ok(Some(tz))
}

/// Parses a `members.list` cursor formatted as `<member_id>:<lowercase_display_name>`.
fn parse_list_cursor(after: Option<&str>) -> Result<(String, MemberId)> {
    let Some(cursor) = after else {
        return Ok((String::new(), MemberId(Uuid::nil())));
    };
    let (id, name) = cursor.split_once(':').ok_or_else(|| ApiError::invalid("That cursor isn't valid."))?;
    let id = id.parse().map_err(|_| ApiError::invalid("That cursor isn't valid."))?;
    Ok((name.to_owned(), id))
}

/// Escapes SQL `ilike` wildcards for name filtering.
fn escape_like(input: &str) -> String {
    input.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// Handles `members.list`, returning a name-sorted page of workspace members visible to `actor`.
async fn list(app: App, actor: Actor, req: List) -> Result<ListOutput> {
    /// One member row paired with Postgres's `lower(m.display_name)` for exact keyset pagination.
    #[derive(sqlx::FromRow)]
    struct ListRow {
        /// Embedded member columns from [`member_columns!`].
        #[sqlx(flatten)]
        member: MemberRow,
        /// Postgres-lowercased display name used verbatim in the next-page cursor.
        sort_name: String,
    }

    let (after_name, after_id) = parse_list_cursor(req.after.as_deref())?;
    let now = app.now();
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, now).await?;
    let query = req.query.trim();
    let limit = i64::try_from(PAGE + 1).unwrap_or(51);

    let mut qb: QueryBuilder<Postgres> =
        QueryBuilder::new(concat!("select ", member_columns!("m."), ", lower(m.display_name) as sort_name from members m where "));
    push_visible_filter(&mut qb, &actor, "m");
    if !req.include_deactivated {
        qb.push(" and ");
        push_active_filter(&mut qb, "m", now);
    }
    if !query.is_empty() {
        let escaped = escape_like(query);
        qb.push(" and (m.display_name ilike '%' || ")
            .push_bind(escaped.clone())
            .push(" || '%' or m.full_name ilike '%' || ")
            .push_bind(escaped)
            .push(" || '%')");
    }
    qb.push(" and (lower(m.display_name), m.id) > (")
        .push_bind(after_name)
        .push(", ")
        .push_bind(after_id)
        .push(") order by lower(m.display_name), m.id limit ")
        .push_bind(limit);

    let mut rows: Vec<ListRow> = qb.build_query_as().fetch_all(&mut *tx).await?;
    tx.commit().await?;
    let more = rows.len() > PAGE;
    rows.truncate(PAGE);
    let next = rows.last().filter(|_| more).map(|row| format!("{}:{}", row.member.id, row.sort_name));
    let members = rows.into_iter().map(|row| row.member.into_member(now)).collect();
    Ok(ListOutput { members, next })
}

/// Handles `members.updateProfile`.
async fn update_profile(app: App, actor: Actor, req: UpdateProfile) -> Result<Member> {
    let target = req.member.unwrap_or(actor.member);
    let editing_other = target != actor.member;
    if editing_other {
        actor.require(Role::Admin, "edit someone else's profile")?;
        if req.pronouns.is_some() || req.phone.is_some() || req.time_zone.is_some() {
            return Err(ApiError::forbidden("Admins can only change another member's names and title.").into());
        }
    }

    // `Option::transpose` turns `Option<Result<T>>` into `Result<Option<T>>` so `?` returns early
    // on the first invalid field before acquiring the workspace write lock.
    let display_name = req.display_name.as_deref().map(|v| check_line(v, MAX_DISPLAY_NAME, "Display name", true)).transpose()?;
    let full_name = req.full_name.as_deref().map(|v| check_line(v, MAX_FULL_NAME, "Full name", true)).transpose()?;
    let title = req.title.as_deref().map(|v| check_line(v, MAX_TITLE, "Title", false)).transpose()?;
    let pronouns = req.pronouns.as_deref().map(|v| check_line(v, MAX_PRONOUNS, "Pronouns", false)).transpose()?;
    let phone = req.phone.as_deref().map(|v| check_line(v, MAX_PHONE, "Phone number", false)).transpose()?;
    let time_zone = req.time_zone.as_deref().map(check_time_zone).transpose()?;

    let now = app.now();
    if display_name.is_none() && full_name.is_none() && title.is_none() && pronouns.is_none() && phone.is_none() && time_zone.is_none() {
        // Nothing can change; avoid locking the workspace row while still enforcing target checks.
        let mut conn = app.db.acquire().await?;
        let current = fetch_active(&mut conn, actor.workspace, target, now).await?;
        if current.is_bot {
            return Err(ApiError::invalid("Update the app to change its bot's name or details.").into());
        }
        if editing_other && current.role > actor.role {
            return Err(ApiError::forbidden("You can't edit the profile of someone with a higher role.").into());
        }
        return Ok(current.into_member(now));
    }

    let (mut change, actor) = Change::begin(&app, actor).await?;
    if editing_other {
        actor.require(Role::Admin, "edit someone else's profile")?;
    }
    let before = fetch_active(change.db(), actor.workspace, target, now).await?;
    if before.is_bot {
        return Err(ApiError::invalid("Update the app to change its bot's name or details.").into());
    }
    if editing_other && before.role > actor.role {
        return Err(ApiError::forbidden("You can't edit the profile of someone with a higher role.").into());
    }

    let new_display_name = display_name.unwrap_or_else(|| before.display_name.clone());
    let new_full_name = full_name.unwrap_or_else(|| before.full_name.clone());
    let new_title = title.unwrap_or_else(|| before.title.clone());
    let new_pronouns = pronouns.unwrap_or_else(|| before.pronouns.clone());
    let new_phone = phone.unwrap_or_else(|| before.phone.clone());
    let new_time_zone = time_zone.unwrap_or_else(|| before.time_zone.clone());

    let unchanged = new_display_name == before.display_name
        && new_full_name == before.full_name
        && new_title == before.title
        && new_pronouns == before.pronouns
        && new_phone == before.phone
        && new_time_zone == before.time_zone;
    let now = app.now();
    if unchanged {
        // Dropping `change` without `commit` rolls back the transaction and emits no event.
        return Ok(before.into_member(now));
    }

    let updated: MemberRow = sqlx::query_as(concat!(
        "update members
            set display_name = $2, full_name = $3, title = $4, pronouns = $5, phone = $6, time_zone = $7
          where id = $1
         returning ",
        member_columns!()
    ))
    .bind(target)
    .bind(new_display_name)
    .bind(new_full_name)
    .bind(new_title)
    .bind(new_pronouns)
    .bind(new_phone)
    .bind(new_time_zone)
    .fetch_one(change.db())
    .await?;

    let member = updated.into_member(now);
    // Clone for the event so we can still return `member` to the caller.
    announce(&mut change, member.clone()).await?;
    if editing_other {
        let mut fields = Vec::new();
        if member.display_name != before.display_name {
            fields.push("display_name");
        }
        if member.full_name != before.full_name {
            fields.push("full_name");
        }
        if member.title != before.title {
            fields.push("title");
        }
        crate::admin::record_audit(
            &mut change,
            actor.workspace,
            actor.member,
            "member.profile_updated",
            "member",
            Some(target.0),
            serde_json::json!({ "fields": fields }),
            now,
        )
        .await?;
    }
    change.commit().await?;
    Ok(member)
}

/// Truncates sub-microsecond precision to match Postgres `timestamptz`, so repeating the same
/// timestamp compares equal to what was stored.
pub(crate) fn pg_timestamp(ts: Timestamp) -> Result<Timestamp> {
    Timestamp::from_microsecond(ts.as_microsecond()).map_err(|_| ApiError::invalid("That timestamp is out of range.").into())
}

/// Handles `members.setStatus`.
async fn set_status(app: App, actor: Actor, req: SetStatus) -> Result<Member> {
    let now = app.now();
    let (emoji, text, until, pause_notifications) = match req.status {
        None => (String::new(), String::new(), None, false),
        Some(status) => {
            if !status.emoji.is_empty() && !markup::is_emoji_name(&status.emoji) {
                return Err(ApiError::invalid("That isn't an emoji's name.").into());
            }
            let text = check_line(&status.text, MAX_STATUS_TEXT, "Status text", false)?;
            if status.emoji.is_empty() && text.is_empty() {
                return Err(ApiError::invalid("Pick an emoji or write a status.").into());
            }
            let until = status.until.map(pg_timestamp).transpose()?;
            if until.is_some_and(|until| until <= now) {
                return Err(ApiError::invalid("Choose a time in the future.").into());
            }
            (status.emoji, text, until, status.pause_notifications)
        }
    };

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let before = fetch_active(change.db(), actor.workspace, actor.member, now).await?;
    let before_until = before.status_until.map(|t| t.to_jiff());
    let same = before.status_emoji == emoji
        && before.status_text == text
        && before_until == until
        && before.status_pause_notifications == pause_notifications;

    // Setting or clearing a status by hand ends any currently active scheduled statuses and
    // discards the saved earlier status so a superseded schedule never overwrites the manual choice.
    // This applies even when the member picks the status that the schedule shows.
    let now_sql = jiff_sqlx::Timestamp::from(pg_timestamp(now)?);
    let ended = sqlx::query(
        "update scheduled_statuses set state = 'ended', updated_at = $3
          where workspace_id = $1 and member_id = $2 and state = 'active'",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(now_sql)
    .execute(change.db())
    .await?
    .rows_affected();
    if same && ended == 0 {
        return Ok(before.into_member(now));
    }

    let updated: MemberRow = sqlx::query_as(concat!(
        "update members
            set status_emoji = $2,
                status_text = $3,
                status_until = $4,
                status_pause_notifications = $5,
                prev_status_emoji = '',
                prev_status_text = '',
                prev_status_until = null,
                prev_status_pause_notifications = false
          where id = $1
         returning ",
        member_columns!()
    ))
    .bind(actor.member)
    .bind(emoji)
    .bind(text)
    .bind(until.map(jiff_sqlx::Timestamp::from))
    .bind(pause_notifications)
    .fetch_one(change.db())
    .await?;

    let member = updated.into_member(now);
    // Keeping the status that a schedule shows changes nothing that other people can see.
    if !same {
        announce(&mut change, member.clone()).await?;
    }
    change.commit().await?;
    Ok(member)
}

/// Handles `members.setDnd`.
async fn set_dnd(app: App, actor: Actor, req: SetDnd) -> Result<Member> {
    let now = app.now();
    let pause_until = match req.pause_until {
        Update::Keep => Update::Keep,
        Update::Clear => Update::Clear,
        Update::Set(until) => {
            // Shadow `until` with its Postgres-truncated form before checking it against `now`.
            let until = pg_timestamp(until)?;
            if until <= now {
                return Err(ApiError::invalid("Choose a time in the future.").into());
            }
            Update::Set(until)
        }
    };
    let schedule = match req.schedule {
        Update::Keep => Update::Keep,
        Update::Clear => Update::Clear,
        Update::Set(mut schedule) => {
            if schedule.start == schedule.end {
                return Err(ApiError::invalid("Start and end times must be different.").into());
            }
            if schedule.days.is_empty() {
                return Err(ApiError::invalid("Pick at least one day for the schedule.").into());
            }
            // Canonical weekday order makes equality checks deterministic across repeated calls.
            schedule.days.sort_unstable();
            schedule.days.dedup();
            Update::Set(schedule)
        }
    };

    if pause_until.is_keep() && schedule.is_keep() {
        let mut conn = app.db.acquire().await?;
        return Ok(fetch_active(&mut conn, actor.workspace, actor.member, now).await?.into_member(now));
    }

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let before = fetch_active(change.db(), actor.workspace, actor.member, now).await?;
    let before_paused = before.dnd_paused_until.map(|t| t.to_jiff()).filter(|&until| now < until);
    let before_schedule = before.dnd_schedule.as_ref().map(|schedule| &schedule.0);

    let new_paused = match pause_until {
        Update::Keep => before_paused,
        Update::Clear => None,
        Update::Set(until) => Some(until),
    };
    let new_schedule = match schedule {
        Update::Keep => before_schedule.cloned(),
        Update::Clear => None,
        Update::Set(schedule) => Some(schedule),
    };

    if new_paused == before_paused && new_schedule.as_ref() == before_schedule {
        return Ok(before.into_member(now));
    }

    let updated: MemberRow = sqlx::query_as(concat!(
        "update members
            set dnd_paused_until = $2, dnd_schedule = $3
          where id = $1
         returning ",
        member_columns!()
    ))
    .bind(actor.member)
    .bind(new_paused.map(jiff_sqlx::Timestamp::from))
    .bind(new_schedule.map(Json))
    .fetch_one(change.db())
    .await?;

    let member = updated.into_member(now);
    announce(&mut change, member.clone()).await?;
    change.commit().await?;
    Ok(member)
}

/// Clears expired member statuses in batches for as long as the server runs.
///
/// Takes `App` by value (cheaply cloned handles) so the future is `Send + 'static` for
/// `tokio::spawn`. Safe to run on several servers at once: each workspace is locked with
/// `skip locked` through [`Change::try_begin`] before updating its due rows, keeping the lock
/// order identical to live requests. After downtime, backlogs drain in batches without waiting
/// between them.
pub async fn expire_statuses(app: App) {
    let _worker_guard = app.drain.track_worker();
    let mut tick = time::interval(EXPIRE_INTERVAL);
    // Avoid firing back-to-back ticks if a large backlog took longer than one interval.
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            () = app.drain.wait_stopping() => return,
            _ = tick.tick() => {}
        }
        loop {
            if app.drain.is_stopping() || app.db.is_closed() {
                return;
            }
            let span = tracing::info_span!("worker.run", worker = Worker::StatusExpiry.as_str());
            match clear_expired_pass(&app).instrument(span).await {
                Ok(Pass::Done) => {
                    app.metrics.record_worker_run(Worker::StatusExpiry, true);
                    break;
                }
                Ok(Pass::More) => {
                    app.metrics.record_worker_run(Worker::StatusExpiry, true);
                }
                Err(Error::Internal(error)) if app.db.is_closed() => {
                    tracing::debug!(error = format!("{error:#}"), "stopping status expiry loop");
                    return;
                }
                Err(error) => {
                    app.metrics.record_worker_run(Worker::StatusExpiry, false);
                    tracing::warn!(%error, "couldn't clear expired statuses");
                    break;
                }
            }
        }
    }
}

/// Whether another pass should run right away to drain a backlog.
enum Pass {
    /// No backlog remains, or every due workspace was busy with another transaction.
    Done,
    /// Progress was made and more due rows likely remain.
    More,
}

/// Clears up to one batch of expired statuses per due workspace, returning whether more backlog
/// likely remains to drain immediately.
async fn clear_expired_pass(app: &App) -> Result<Pass> {
    let now = app.now();
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let workspaces: Vec<(WorkspaceId, jiff_sqlx::Timestamp)> = sqlx::query_as(
        "select workspace_id, min(status_until)
           from members
          where status_until <= $1
            and not exists (
                select from scheduled_statuses ss
                 where ss.workspace_id = members.workspace_id and ss.member_id = members.id and ss.state = 'active'
            )
          group by workspace_id
          order by min(status_until)
          limit $2",
    )
    .bind(now_sql)
    .bind(EXPIRE_WORKSPACES)
    .fetch_all(&app.db)
    .await?;
    let oldest_due = workspaces
        .first()
        .map(|(_, due)| Duration::try_from(now.duration_since(due.to_jiff())).unwrap_or(Duration::ZERO))
        .unwrap_or(Duration::ZERO);
    app.metrics.set_worker_oldest_due_age(Worker::StatusExpiry, oldest_due);
    if workspaces.is_empty() {
        return Ok(Pass::Done);
    }

    let hit_workspace_limit = workspaces.len() >= EXPIRE_WORKSPACES as usize;
    let mut cleared = 0usize;
    let mut full_batch = false;
    for (workspace, _) in workspaces {
        if app.drain.is_stopping() {
            return Ok(Pass::Done);
        }
        // `let else` skips any workspace currently locked by another server or live write.
        let Some(mut change) = Change::try_begin(app, workspace).await? else { continue };
        let rows: Vec<MemberRow> = sqlx::query_as(concat!(
            "with due as (
                 select id from members
                  where workspace_id = $1 and status_until <= $2
                    and not exists (
                        select from scheduled_statuses ss
                         where ss.workspace_id = $1 and ss.member_id = members.id and ss.state = 'active'
                    )
                  order by status_until, id
                  limit $3
                    for update skip locked
             )
             update members m
                set status_emoji = '', status_text = '', status_until = null, status_pause_notifications = false
               from due
              where m.id = due.id
             returning ",
            member_columns!("m.")
        ))
        .bind(workspace)
        .bind(now_sql)
        .bind(EXPIRE_BATCH)
        .fetch_all(change.db())
        .await?;
        if rows.is_empty() {
            // Another server cleared them before we got the lock; drop `change` without committing.
            continue;
        }
        if rows.len() >= EXPIRE_BATCH as usize {
            full_batch = true;
        }
        cleared += rows.len();
        for row in rows {
            announce(&mut change, row.into_member(now)).await?;
        }
        change.commit().await?;
    }

    let more = cleared > 0 && (full_batch || hit_workspace_limit);
    Ok(if more { Pass::More } else { Pass::Done })
}
