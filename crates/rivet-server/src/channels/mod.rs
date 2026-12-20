//! Channels, direct messages, and who's in them.

/// Channel updates, archiving, privacy changes and deletion.
mod manage;
/// Joining, leaving, invites, member lists and read cursors.
mod membership;

use jiff::Timestamp;
use rivet_core::channel::{
    Browse, BrowseEntry, BrowseFilter, BrowseOutput, Channel, ChannelEntry, ChannelKind, Create, MAX_PURPOSE, Membership, OpenDirect,
    Permissions, normalize_name,
};
use rivet_core::compliance::RetentionPolicy;
use rivet_core::notify::{ChannelLevel, ChannelOverride};
use rivet_core::workspace::{Role, WhoCan};
use rivet_core::{ApiError, ChannelId, Event, EventSeq, MemberId};
use sqlx::PgConnection;

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::error::is_duplicate;
use crate::rpc::Rpc;
use crate::{App, Result, groups, lists, members, threads, workspaces};

/// The most people in a group message, the one who starts it included.
const MAX_GROUP: usize = 9;
/// Channels or members on one page of results.
const PAGE: usize = 50;

/// The methods of [`rivet_core::channel`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(create)
        .on(browse)
        .on(open_direct)
        .on(manage::update)
        .on(manage::archive)
        .on(manage::unarchive)
        .on(manage::make_private)
        .on(manage::delete)
        .on(membership::join)
        .on(membership::leave)
        .on(membership::invite)
        .on(membership::remove_member)
        .on(membership::members)
        .on(membership::unread_counts)
        .on(membership::mark_read)
        .on(membership::mark_unread)
        .on(membership::set_preferences)
}

/// A row of `channel_view`.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct ChannelRow {
    /// Channel ID.
    id: ChannelId,
    /// Public, private, direct message or group.
    kind: ChannelKind,
    /// Lowercase channel name, or empty for direct messages.
    name: String,
    /// Current topic text.
    topic: String,
    /// Channel description.
    purpose: String,
    /// Member who created the channel, or `None` for seeded defaults.
    created_by: Option<MemberId>,
    /// When the channel was created.
    created_at: jiff_sqlx::Timestamp,
    /// Whether the channel is archived.
    archived: bool,
    /// Whether new full members join automatically.
    auto_join: bool,
    /// Cached number of members in the channel.
    member_count: i64,
    /// Participants in a direct or group message, empty for named channels.
    dm_members: Vec<MemberId>,
    /// Sequence position of the newest visible message.
    last_seq: EventSeq,
    /// Per-channel retention override (`None` = inherit, `Some(0)` = forever, `Some(n)` = N days).
    retention_days: Option<i32>,
}

impl From<ChannelRow> for Channel {
    fn from(row: ChannelRow) -> Self {
        Self {
            id: row.id,
            kind: row.kind,
            name: row.name,
            topic: row.topic,
            purpose: row.purpose,
            created_by: row.created_by,
            created_at: row.created_at.to_jiff(),
            archived: row.archived,
            is_default: row.auto_join,
            member_count: row.member_count,
            dm_members: row.dm_members,
            last_seq: row.last_seq,
            retention: RetentionPolicy::from_channel_db(row.retention_days),
        }
    }
}

/// A channel someone is in, with their side of it.
#[derive(Debug, sqlx::FromRow)]
struct EntryRow {
    /// Embedded channel columns from `channel_view`.
    #[sqlx(flatten)]
    channel: ChannelRow,
    /// Highest event sequence read by the member.
    last_read: EventSeq,
    /// Unread mention count for the member.
    mentions: i64,
    /// Whether notifications are muted for this member.
    muted: bool,
    /// Whether the member starred this channel.
    starred: bool,
    /// Per-channel notification level override for this member.
    notify_level: ChannelLevel,
    /// Whether `@channel`, `@here`, and `@everyone` notify this member here.
    notify_everyone: bool,
}

impl From<EntryRow> for ChannelEntry {
    fn from(row: EntryRow) -> Self {
        let membership = Membership {
            last_read: row.last_read,
            mentions: row.mentions,
            muted: row.muted,
            starred: row.starred,
            notifications: ChannelOverride { level: row.notify_level, mention_everyone: row.notify_everyone },
        };
        Self { channel: row.channel.into(), membership }
    }
}

/// What the caller may do with a channel.
#[derive(Clone, Debug)]
pub struct Access {
    /// The channel.
    pub channel: Channel,
    /// Whether they're in it. If not, it's public and they may read it.
    pub joined: bool,
}

/// Finds a channel the caller may read: one they're in, or a public one if they aren't a guest.
///
/// # Errors
///
/// When there's none. It doesn't say whether a private channel exists.
pub async fn access(db: &mut PgConnection, actor: &Actor, channel: ChannelId) -> Result<Access> {
    /// Channel row paired with whether the caller is currently a member.
    #[derive(sqlx::FromRow)]
    struct Row {
        /// Embedded channel columns from `channel_view`.
        #[sqlx(flatten)]
        channel: ChannelRow,
        /// `true` when `actor.member` is in `channel_members`.
        joined: bool,
    }
    let row: Option<Row> = sqlx::query_as(
        "select c.*, exists(select from channel_members where channel_id = c.id and member_id = $3) as joined
           from channel_view c where c.id = $1 and c.workspace_id = $2",
    )
    .bind(channel)
    .bind(actor.workspace)
    .bind(actor.member)
    .fetch_optional(db)
    .await?;
    row.filter(|r| r.joined || (r.channel.kind == ChannelKind::Public && actor.can_read_public_channels()))
        .map(|r| Access { channel: r.channel.into(), joined: r.joined })
        .ok_or_else(|| ApiError::not_found("That channel doesn't exist, or you aren't in it.").into())
}

/// Finds a channel the caller may post to: one they're in that isn't archived.
///
/// # Errors
///
/// When they can't, saying why.
pub async fn writable(db: &mut PgConnection, actor: &Actor, channel: ChannelId) -> Result<Channel> {
    let Access { channel, joined } = access(db, actor, channel).await?;
    let perms = Permissions::for_channel(actor.role, actor.member, &channel, joined);
    if !perms.post {
        if !joined {
            return Err(ApiError::forbidden("Join the channel first.").into());
        }
        return Err(ApiError::forbidden("That channel is archived, so nothing can be added to it.").into());
    }
    Ok(channel)
}

/// The channels a member is in, with their side of each.
///
/// # Errors
///
/// When the database does.
pub async fn entries(db: &mut PgConnection, member: MemberId) -> Result<Vec<ChannelEntry>> {
    let rows: Vec<EntryRow> = sqlx::query_as(
        "select c.*, cm.last_read, cm.muted, cm.starred, cm.notify_level, cm.notify_everyone,
                unread_mentions(c.id, cm.member_id, cm.last_read) as mentions
           from channel_members cm join channel_view c on c.id = cm.channel_id
          where cm.member_id = $1 order by c.name, c.id",
    )
    .bind(member)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Reads one member's [`ChannelEntry`] for `channel`.
pub(crate) async fn entry(db: &mut PgConnection, channel: ChannelId, member: MemberId) -> Result<ChannelEntry> {
    let row: EntryRow = sqlx::query_as(
        "select c.*, cm.last_read, cm.muted, cm.starred, cm.notify_level, cm.notify_everyone,
                unread_mentions(c.id, cm.member_id, cm.last_read) as mentions
           from channel_members cm join channel_view c on c.id = cm.channel_id
          where cm.channel_id = $1 and cm.member_id = $2",
    )
    .bind(channel)
    .bind(member)
    .fetch_one(db)
    .await?;
    Ok(row.into())
}

/// Loads one [`Channel`] by ID from `channel_view`.
///
/// # Errors
///
/// When the channel does not exist or the database fails.
pub(crate) async fn fetch(db: &mut PgConnection, channel: ChannelId) -> Result<Channel> {
    let row: ChannelRow = sqlx::query_as("select * from channel_view where id = $1").bind(channel).fetch_one(db).await?;
    Ok(row.into())
}

/// Puts a member in a channel they aren't in, and tells everyone concerned. What's already there
/// counts as read.
///
/// # Errors
///
/// When the database does.
pub async fn add(change: &mut Change, channel: ChannelId, member: MemberId, now: Timestamp) -> Result<ChannelEntry> {
    add_tagged(change, channel, member, now, None).await
}

/// Puts `member` into `channel` and logs the channel update with an optional outgoing app event tag
/// (used by [`create`] to tag `"channel.created"`).
async fn add_tagged(
    change: &mut Change,
    channel: ChannelId,
    member: MemberId,
    now: Timestamp,
    app_event_kind: Option<&str>,
) -> Result<ChannelEntry> {
    sqlx::query(
        "insert into channel_members (channel_id, member_id, last_read, joined_seq)
         select id, $2, last_seq, $3 from channels where id = $1",
    )
    .bind(channel)
    .bind(member)
    .bind(change.position())
    .execute(change.db())
    .await?;
    sqlx::query("update channels set member_count = member_count + 1 where id = $1").bind(channel).execute(change.db()).await?;
    // Introduce any unseen channel peers to guests before `ChannelJoined` arrives on the gateway.
    members::introduce_on_join(change, channel, &[member]).await?;
    let entry = entry(change.db(), channel, member).await?;
    change.log(Audience::Member(member), &Event::ChannelJoined { entry: entry.clone() }).await?;
    groups::refresh_for_guests(change, channel, &[member]).await?;
    // Restore followed threads in this channel in the same order as `channels.invite`.
    threads::on_channel_access_restored(change, change.workspace(), channel, entry.channel.kind, &[member], now).await?;
    lists::on_channel_members_added(change, channel, &[member]).await?;
    announce_tagged(change, entry.channel.clone(), app_event_kind).await?;
    Ok(entry)
}

/// Adds any members in `candidates` who aren't already in `channel` in one batch, announcing the
/// updated channel count once.
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn add_many(change: &mut Change, channel: ChannelId, candidates: &[MemberId], now: Timestamp) -> Result<Vec<MemberId>> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let added: Vec<MemberId> = sqlx::query_scalar(
        "insert into channel_members (channel_id, member_id, last_read, joined_seq)
         select c.id, m, c.last_seq, $3 from channels c, unnest($2::uuid[]) as m where c.id = $1
         on conflict (channel_id, member_id) do nothing
         returning member_id",
    )
    .bind(channel)
    .bind(candidates)
    .bind(change.position())
    .fetch_all(change.db())
    .await?;
    if added.is_empty() {
        return Ok(Vec::new());
    }
    let added_count = i64::try_from(added.len()).map_err(|_| ApiError::invalid("Too many people at once."))?;
    sqlx::query("update channels set member_count = member_count + $2 where id = $1")
        .bind(channel)
        .bind(added_count)
        .execute(change.db())
        .await?;
    members::introduce_on_join(change, channel, &added).await?;
    let updated = fetch(change.db(), channel).await?;
    let membership =
        Membership { last_read: updated.last_seq, mentions: 0, muted: false, starred: false, notifications: ChannelOverride::default() };
    for &member in &added {
        let entry = ChannelEntry { channel: updated.clone(), membership: membership.clone() };
        change.log(Audience::Member(member), &Event::ChannelJoined { entry }).await?;
    }
    groups::refresh_for_guests(change, channel, &added).await?;
    threads::on_channel_access_restored(change, change.workspace(), channel, updated.kind, &added, now).await?;
    lists::on_channel_members_added(change, channel, &added).await?;
    announce(change, updated).await?;
    Ok(added)
}

/// Takes a member who's in a channel out of it, and tells everyone concerned.
///
/// # Errors
///
/// When they aren't in the channel, or the database fails.
pub async fn remove(change: &mut Change, channel: ChannelId, member: MemberId) -> Result<()> {
    let deleted = sqlx::query("delete from channel_members where channel_id = $1 and member_id = $2")
        .bind(channel)
        .bind(member)
        .execute(change.db())
        .await?;
    if deleted.rows_affected() == 0 {
        return Err(ApiError::not_found("That person isn't in this channel.").into());
    }
    sqlx::query("update channels set member_count = member_count - 1 where id = $1").bind(channel).execute(change.db()).await?;
    change.log(Audience::Member(member), &Event::ChannelLeft { channel }).await?;
    lists::on_channel_member_removed(change, channel, member).await?;
    crate::activity::on_access_changed(change, change.workspace(), member, Timestamp::now()).await?;
    groups::refresh_for_guests(change, channel, &[member]).await?;
    let updated = fetch(change.db(), channel).await?;
    announce(change, updated).await?;
    // Notify any guest who just lost their last shared channel with someone.
    members::hide_on_leave(change, channel, member).await
}

/// Tells everyone who may see a channel what it's like now.
///
/// # Errors
///
/// When the database does.
pub async fn announce(change: &mut Change, channel: Channel) -> Result<()> {
    announce_tagged(change, channel, None).await
}

/// Tells everyone who may see a channel what it's like now, tagging only the primary event row
/// with `app_event_kind` so guest-only copies never produce duplicate outgoing app events.
///
/// # Errors
///
/// When the database does.
pub(crate) async fn announce_tagged(change: &mut Change, channel: Channel, app_event_kind: Option<&str>) -> Result<()> {
    let audience = Audience::Channel(channel.id);
    if channel.kind == ChannelKind::Public {
        change.log_tagged(Audience::Regulars, &Event::ChannelUpdated { channel: channel.clone() }, app_event_kind).await?;
        // Guests in the channel aren't among the regulars, so they're told as its members.
        let guests: bool = sqlx::query_scalar(
            "select exists(select from channel_members cm join members m on m.id = cm.member_id where cm.channel_id = $1 and m.role = 'guest')",
        )
        .bind(channel.id)
        .fetch_one(change.db())
        .await?;
        if !guests {
            return Ok(());
        }
        return change.log(audience, &Event::ChannelUpdated { channel }).await;
    }
    change.log_tagged(audience, &Event::ChannelUpdated { channel }, app_event_kind).await
}

/// Escapes SQL `ilike` wildcards so people search for what they type.
fn escape_like(input: &str) -> String {
    input.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// Trims and validates a channel purpose against [`MAX_PURPOSE`].
fn check_purpose(input: &str) -> Result<&str> {
    let purpose = input.trim();
    if purpose.chars().count() > MAX_PURPOSE {
        return Err(ApiError::invalid(format!("Channel purposes can be up to {MAX_PURPOSE} characters.")).into());
    }
    Ok(purpose)
}

/// Handles `channels.create`, creating a public or private channel while enforcing the workspace's
/// `create_channels` policy inside the write transaction.
async fn create(app: App, actor: Actor, req: Create) -> Result<ChannelEntry> {
    let name = normalize_name(&req.name)?;
    let purpose = check_purpose(&req.purpose)?;
    let id = ChannelId::new();
    let kind = if req.private { ChannelKind::Private } else { ChannelKind::Public };

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let now = app.now();
    let settings = workspaces::fetch_settings(change.db(), actor.workspace).await?;
    if !settings.create_channels.allows(actor.role) {
        let msg = match settings.create_channels {
            WhoCan::Members => "You need to be a full member to make channels.",
            WhoCan::Admins => "Only admins can make channels in this workspace.",
            WhoCan::Owners => "Only owners can make channels in this workspace.",
        };
        return Err(ApiError::forbidden(msg).into());
    }
    let added = sqlx::query("insert into channels (id, workspace_id, kind, name, purpose, created_by) values ($1, $2, $3, $4, $5, $6)")
        .bind(id)
        .bind(actor.workspace)
        .bind(kind)
        .bind(&name)
        .bind(purpose)
        .bind(actor.member)
        .execute(change.db())
        .await;
    match added {
        Ok(_) => {}
        Err(error) if is_duplicate(&error, "channels_name") => {
            return Err(ApiError::conflict(format!("There's already a channel called #{name}.")).into());
        }
        Err(error) => return Err(error.into()),
    }
    let entry = add_tagged(&mut change, id, actor.member, now, Some("channel.created")).await?;
    change.commit().await?;
    Ok(entry)
}

/// Handles `channels.browse`, paging visible channels filtered by [`Browse::filter`] for regular members.
async fn browse(app: App, actor: Actor, req: Browse) -> Result<BrowseOutput> {
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, app.now()).await?;
    actor.require(Role::Member, "browse channels")?;
    /// Channel row paired with whether the caller is a member.
    #[derive(sqlx::FromRow)]
    struct Row {
        /// Embedded channel columns from `channel_view`.
        #[sqlx(flatten)]
        channel: ChannelRow,
        /// `true` when `actor.member` is in `channel_members`.
        joined: bool,
    }
    let query = escape_like(req.query.trim().trim_start_matches('#'));
    let filter = match req.filter {
        BrowseFilter::All => "all",
        BrowseFilter::Mine => "mine",
        BrowseFilter::NotJoined => "not_joined",
        BrowseFilter::Private => "private",
        BrowseFilter::Archived => "archived",
    };
    let mut rows: Vec<Row> = sqlx::query_as(
        "select * from (
            select c.*, exists(select from channel_members where channel_id = c.id and member_id = $2) as joined
              from channel_view c
             where c.workspace_id = $1 and c.kind in ('public', 'private') and c.name > $3
               and (c.name ilike '%' || $4 || '%' or c.purpose ilike '%' || $4 || '%')) found
          where (kind = 'public' or joined)
            and case $7
                  when 'mine' then not archived and joined
                  when 'not_joined' then not archived and not joined
                  when 'private' then not archived and kind = 'private' and joined
                  when 'archived' then archived
                  else ($6 or not archived)
                end
          order by name limit $5",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(req.after.unwrap_or_default())
    .bind(query)
    .bind(PAGE as i64 + 1)
    .bind(req.include_archived)
    .bind(filter)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let more = rows.len() > PAGE;
    rows.truncate(PAGE);
    let next = rows.last().filter(|_| more).map(|r| r.channel.name.clone());
    let channels = rows.into_iter().map(|r| BrowseEntry { channel: r.channel.into(), joined: r.joined }).collect();
    Ok(BrowseOutput { channels, next })
}

/// Finds or creates the unique 1-on-1 direct message channel between `a` and `b` inside an
/// existing workspace [`Change`].
///
/// Callers must verify that both members are active non-bot members of `change.workspace()`.
///
/// # Errors
///
/// When the database fails.
pub(crate) async fn ensure_direct(change: &mut Change, a: MemberId, b: MemberId, now: Timestamp) -> Result<ChannelId> {
    let mut participants = vec![a, b];
    participants.sort_unstable();
    participants.dedup();
    let key = participants.iter().map(ToString::to_string).collect::<Vec<_>>().join(",");
    let existing: Option<ChannelId> = sqlx::query_scalar("select id from channels where workspace_id = $1 and dm_key = $2")
        .bind(change.workspace())
        .bind(&key)
        .fetch_optional(change.db())
        .await?;
    if let Some(id) = existing {
        return Ok(id);
    }
    let id = ChannelId::new();
    sqlx::query("insert into channels (id, workspace_id, kind, created_by, dm_key) values ($1, $2, 'dm', $3, $4)")
        .bind(id)
        .bind(change.workspace())
        .bind(a)
        .bind(key)
        .execute(change.db())
        .await?;
    for member in participants {
        add(change, id, member, now).await?;
    }
    Ok(id)
}

/// Handles `channels.openDirect`, returning or creating the unique DM/group channel for the set.
async fn open_direct(app: App, actor: Actor, req: OpenDirect) -> Result<ChannelEntry> {
    let mut members = req.members;
    members.push(actor.member);
    members.sort_unstable();
    members.dedup();
    if members.len() > MAX_GROUP {
        return Err(ApiError::invalid(format!("A group message can have up to {MAX_GROUP} people. Make a channel instead.")).into());
    }
    let kind = if members.len() > 2 { ChannelKind::Group } else { ChannelKind::Dm };
    let key = members.iter().map(ToString::to_string).collect::<Vec<_>>().join(",");

    let (mut change, actor) = Change::begin(&app, actor).await?;
    let existing: Option<ChannelId> = sqlx::query_scalar("select id from channels where workspace_id = $1 and dm_key = $2")
        .bind(actor.workspace)
        .bind(&key)
        .fetch_optional(change.db())
        .await?;
    if let Some(id) = existing {
        let is_member: bool = sqlx::query_scalar("select exists(select from channel_members where channel_id = $1 and member_id = $2)")
            .bind(id)
            .bind(actor.member)
            .fetch_one(change.db())
            .await?;
        if is_member {
            return entry(change.db(), id, actor.member).await;
        }
        if !members::all_visible(change.db(), &actor, &members).await? {
            return Err(ApiError::not_found("Someone you chose isn't in this workspace any more.").into());
        }
        return Err(ApiError::forbidden("You can't open a direct message that you are no longer a member of.").into());
    }
    if !members::all_visible(change.db(), &actor, &members).await? {
        return Err(ApiError::not_found("Someone you chose isn't in this workspace any more.").into());
    }
    let has_bot: bool = sqlx::query_scalar("select exists(select from members where workspace_id = $1 and id = any($2) and is_bot)")
        .bind(actor.workspace)
        .bind(&members)
        .fetch_one(change.db())
        .await?;
    if has_bot {
        return Err(ApiError::invalid("You can't open a direct message with a bot.").into());
    }
    let id = ChannelId::new();
    sqlx::query("insert into channels (id, workspace_id, kind, created_by, dm_key) values ($1, $2, $3, $4, $5)")
        .bind(id)
        .bind(actor.workspace)
        .bind(kind)
        .bind(actor.member)
        .bind(key)
        .execute(change.db())
        .await?;
    let now = app.now();
    for member in members {
        add(&mut change, id, member, now).await?;
    }
    let entry = entry(change.db(), id, actor.member).await?;
    change.commit().await?;
    Ok(entry)
}
