//! Channels, direct messages, and who's in them.

use rivet_core::channel::{
    Browse, BrowseEntry, BrowseOutput, Channel, ChannelEntry, ChannelKind, Create, Join, Leave, MarkRead, Membership, OpenDirect,
    normalize_name,
};
use rivet_core::message::MessageKind;
use rivet_core::workspace::Role;
use rivet_core::{ApiError, ChannelId, Empty, Event, EventSeq, MemberId};
use sqlx::PgConnection;

use crate::auth::Actor;
use crate::change::{Audience, Change};
use crate::error::is_duplicate;
use crate::rpc::Rpc;
use crate::{App, Error, Result, messages};

/// The most people in a group message, the one who starts it included.
const MAX_GROUP: usize = 9;
/// Channels on one page of results.
const PAGE: usize = 50;

/// The methods of [`rivet_core::channel`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(create).on(browse).on(join).on(leave).on(open_direct).on(mark_read)
}

/// A row of `channel_view`.
#[derive(Debug, sqlx::FromRow)]
struct ChannelRow {
    id: ChannelId,
    kind: ChannelKind,
    name: String,
    topic: String,
    purpose: String,
    created_by: Option<MemberId>,
    created_at: jiff_sqlx::Timestamp,
    archived: bool,
    member_count: i64,
    dm_members: Vec<MemberId>,
    last_seq: EventSeq,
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
            member_count: row.member_count,
            dm_members: row.dm_members,
            last_seq: row.last_seq,
        }
    }
}

/// A channel someone is in, with their side of it.
#[derive(Debug, sqlx::FromRow)]
struct EntryRow {
    #[sqlx(flatten)]
    channel: ChannelRow,
    last_read: EventSeq,
    mentions: i64,
    muted: bool,
    starred: bool,
}

impl From<EntryRow> for ChannelEntry {
    fn from(row: EntryRow) -> Self {
        let membership = Membership { last_read: row.last_read, mentions: row.mentions, muted: row.muted, starred: row.starred };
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
    #[derive(sqlx::FromRow)]
    struct Row {
        #[sqlx(flatten)]
        channel: ChannelRow,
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
    row.filter(|r| r.joined || (r.channel.kind == ChannelKind::Public && actor.role > Role::Guest))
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
    if !joined {
        return Err(ApiError::forbidden("Join the channel first.").into());
    }
    if channel.archived {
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
        "select c.*, cm.last_read, cm.muted, cm.starred, unread_mentions(c.id, cm.member_id, cm.last_read) as mentions
           from channel_members cm join channel_view c on c.id = cm.channel_id
          where cm.member_id = $1 order by c.name, c.id",
    )
    .bind(member)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

async fn entry(db: &mut PgConnection, channel: ChannelId, member: MemberId) -> Result<ChannelEntry> {
    let row: EntryRow = sqlx::query_as(
        "select c.*, cm.last_read, cm.muted, cm.starred, unread_mentions(c.id, cm.member_id, cm.last_read) as mentions
           from channel_members cm join channel_view c on c.id = cm.channel_id
          where cm.channel_id = $1 and cm.member_id = $2",
    )
    .bind(channel)
    .bind(member)
    .fetch_one(db)
    .await?;
    Ok(row.into())
}

/// Puts a member in a channel they aren't in, and tells everyone concerned. What's already there
/// counts as read.
///
/// # Errors
///
/// When the database does.
pub async fn add(change: &mut Change, channel: ChannelId, member: MemberId) -> Result<ChannelEntry> {
    sqlx::query("insert into channel_members (channel_id, member_id, last_read) select id, $2, last_seq from channels where id = $1")
        .bind(channel)
        .bind(member)
        .execute(change.db())
        .await?;
    sqlx::query("update channels set member_count = member_count + 1 where id = $1").bind(channel).execute(change.db()).await?;
    let entry = entry(change.db(), channel, member).await?;
    change.log(Audience::Member(member), &Event::ChannelJoined { entry: entry.clone() }).await?;
    announce(change, entry.channel.clone()).await?;
    Ok(entry)
}

/// Tells everyone who may see a channel what it's like now.
///
/// # Errors
///
/// When the database does.
pub async fn announce(change: &mut Change, channel: Channel) -> Result<()> {
    let audience = Audience::Channel(channel.id);
    if channel.kind == ChannelKind::Public {
        change.log(Audience::Regulars, &Event::ChannelUpdated { channel: channel.clone() }).await?;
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
    }
    change.log(audience, &Event::ChannelUpdated { channel }).await
}

async fn create(app: App, actor: Actor, req: Create) -> Result<ChannelEntry> {
    actor.require(Role::Member, "make channels")?;
    let name = normalize_name(&req.name)?;
    let id = ChannelId::new();
    let kind = if req.private { ChannelKind::Private } else { ChannelKind::Public };

    let mut change = Change::begin(&app, actor.workspace).await?;
    let added = sqlx::query("insert into channels (id, workspace_id, kind, name, purpose, created_by) values ($1, $2, $3, $4, $5, $6)")
        .bind(id)
        .bind(actor.workspace)
        .bind(kind)
        .bind(&name)
        .bind(req.purpose.trim())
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
    let entry = add(&mut change, id, actor.member).await?;
    change.commit().await?;
    Ok(entry)
}

async fn browse(app: App, actor: Actor, req: Browse) -> Result<BrowseOutput> {
    actor.require(Role::Member, "browse channels")?;
    #[derive(sqlx::FromRow)]
    struct Row {
        #[sqlx(flatten)]
        channel: ChannelRow,
        joined: bool,
    }
    // `%` and `_` mean something to `ilike`, and people search for what they type.
    let query = req.query.trim().trim_start_matches('#').replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
    let mut rows: Vec<Row> = sqlx::query_as(
        "select * from (
            select c.*, exists(select from channel_members where channel_id = c.id and member_id = $2) as joined
              from channel_view c
             where c.workspace_id = $1 and c.kind in ('public', 'private') and not c.archived and c.name > $3
               and (c.name ilike '%' || $4 || '%' or c.purpose ilike '%' || $4 || '%')) found
          where kind = 'public' or joined
          order by name limit $5",
    )
    .bind(actor.workspace)
    .bind(actor.member)
    .bind(req.after.unwrap_or_default())
    .bind(query)
    .bind(PAGE as i64 + 1)
    .fetch_all(&app.db)
    .await?;
    let more = rows.len() > PAGE;
    rows.truncate(PAGE);
    let next = rows.last().filter(|_| more).map(|r| r.channel.name.clone());
    let channels = rows.into_iter().map(|r| BrowseEntry { channel: r.channel.into(), joined: r.joined }).collect();
    Ok(BrowseOutput { channels, next })
}

async fn join(app: App, actor: Actor, req: Join) -> Result<ChannelEntry> {
    let mut change = Change::begin(&app, actor.workspace).await?;
    let Access { channel, joined } = access(change.db(), &actor, req.channel).await?;
    if joined {
        return entry(change.db(), channel.id, actor.member).await;
    }
    if channel.archived {
        return Err(ApiError::forbidden("That channel is archived, so nobody can join it.").into());
    }
    let entry = add(&mut change, channel.id, actor.member).await?;
    messages::record(&mut change, &actor, channel.id, MessageKind::Joined, "").await?;
    change.commit().await?;
    Ok(entry)
}

async fn leave(app: App, actor: Actor, req: Leave) -> Result<Empty> {
    let mut change = Change::begin(&app, actor.workspace).await?;
    let Access { channel, joined } = access(change.db(), &actor, req.channel).await?;
    if channel.kind.is_direct() {
        return Err(ApiError::invalid("Direct messages can't be left.").into());
    }
    if !joined {
        return Ok(Empty {});
    }
    messages::record(&mut change, &actor, channel.id, MessageKind::Left, "").await?;
    remove(&mut change, channel.id, actor.member).await?;
    change.commit().await?;
    Ok(Empty {})
}

/// Takes a member who's in a channel out of it, and tells everyone concerned.
///
/// # Errors
///
/// When the database does.
pub async fn remove(change: &mut Change, channel: ChannelId, member: MemberId) -> Result<()> {
    sqlx::query("delete from channel_members where channel_id = $1 and member_id = $2")
        .bind(channel)
        .bind(member)
        .execute(change.db())
        .await?;
    sqlx::query("update channels set member_count = member_count - 1 where id = $1").bind(channel).execute(change.db()).await?;
    change.log(Audience::Member(member), &Event::ChannelLeft { channel }).await?;
    let row: ChannelRow = sqlx::query_as("select * from channel_view where id = $1").bind(channel).fetch_one(change.db()).await?;
    announce(change, row.into()).await
}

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

    let mut change = Change::begin(&app, actor.workspace).await?;
    let existing: Option<ChannelId> = sqlx::query_scalar("select id from channels where workspace_id = $1 and dm_key = $2")
        .bind(actor.workspace)
        .bind(&key)
        .fetch_optional(change.db())
        .await?;
    if let Some(id) = existing {
        return entry(change.db(), id, actor.member).await;
    }
    let found: i64 = sqlx::query_scalar("select count(*) from members where workspace_id = $1 and id = any($2) and deactivated_at is null")
        .bind(actor.workspace)
        .bind(&members)
        .fetch_one(change.db())
        .await?;
    if usize::try_from(found) != Ok(members.len()) {
        return Err(ApiError::not_found("Someone you chose isn't in this workspace any more.").into());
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
    for member in members {
        add(&mut change, id, member).await?;
    }
    let entry = entry(change.db(), id, actor.member).await?;
    change.commit().await?;
    Ok(entry)
}

async fn mark_read(app: App, actor: Actor, req: MarkRead) -> Result<Membership> {
    let mut change = Change::begin(&app, actor.workspace).await?;
    // Reading ahead of the log would hide messages nobody has written yet.
    let read = req.seq.clamp(EventSeq::ZERO, change.position());
    let updated = sqlx::query("update channel_members set last_read = $3 where channel_id = $1 and member_id = $2")
        .bind(req.channel)
        .bind(actor.member)
        .bind(read)
        .execute(change.db())
        .await?;
    if updated.rows_affected() == 0 {
        return Err(Error::from(ApiError::not_found("You aren't in that channel.")));
    }
    let membership = entry(change.db(), req.channel, actor.member).await?.membership;
    let event = Event::MembershipUpdated { channel: req.channel, membership: membership.clone() };
    change.log(Audience::Member(actor.member), &event).await?;
    change.commit().await?;
    Ok(membership)
}
