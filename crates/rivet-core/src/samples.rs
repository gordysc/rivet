//! Sample values for tests. Each call uses the same IDs and time.
//!
//! Set a different `id` when a test needs more than one member, channel or message.

use jiff::Timestamp;
use uuid::Uuid;

use crate::apps::{BotApp, BotScope, BotTokenInfo, WebhookInfo};
use crate::channel::{Channel, ChannelEntry, ChannelKind, Membership};
use crate::compliance::{ExportProgress, ExportStatus, WorkspaceExport};
use crate::file::{File, FileKind};
use crate::group::Group;
use crate::member::Member;
use crate::message::{Message, MessageKind};
use crate::workspace::{BootOutput, Role, Workspace, WorkspaceSettings};
use crate::{BotAppId, BotTokenId, ChannelId, EventSeq, ExportId, FileId, GroupId, MemberId, MessageId, OrgId, WebhookId, WorkspaceId};

/// The caller in the sample workspace and the author of the sample message.
const MEMBER: MemberId = MemberId(Uuid::from_u128(1));
/// The channel that holds the sample message.
const CHANNEL: ChannelId = ChannelId(Uuid::from_u128(2));
/// The sample workspace app ID.
const BOT_APP: BotAppId = BotAppId(Uuid::from_u128(7));
/// The sample app's bot member ID.
const BOT_MEMBER: MemberId = MemberId(Uuid::from_u128(8));

/// An active member with no special permissions.
#[must_use]
pub fn member() -> Member {
    Member {
        id: MEMBER,
        display_name: "Ada".into(),
        full_name: "Ada User".into(),
        title: String::new(),
        pronouns: String::new(),
        phone: String::new(),
        time_zone: None,
        status: None,
        paused_until: None,
        dnd_schedule: None,
        role: Role::Member,
        bot: false,
        deactivated: false,
        guest_expires_at: None,
        joined_at: Timestamp::UNIX_EPOCH,
    }
}

/// A workspace with the default permissions.
#[must_use]
pub fn workspace() -> Workspace {
    Workspace {
        id: WorkspaceId(Uuid::from_u128(3)),
        org_id: OrgId(Uuid::from_u128(4)),
        name: "Acme".into(),
        slug: "acme".into(),
        icon_file: None,
        settings: WorkspaceSettings::default(),
        created_at: Timestamp::UNIX_EPOCH,
    }
}

/// A public channel with one member and one message.
#[must_use]
pub fn channel() -> Channel {
    Channel {
        id: CHANNEL,
        kind: ChannelKind::Public,
        name: "general".into(),
        topic: String::new(),
        purpose: String::new(),
        created_by: None,
        created_at: Timestamp::UNIX_EPOCH,
        archived: false,
        is_default: false,
        member_count: 1,
        dm_members: Vec::new(),
        last_seq: EventSeq(1),
        retention: None,
    }
}

/// A channel that the caller has read up to its latest message.
#[must_use]
pub fn channel_entry(channel: Channel) -> ChannelEntry {
    ChannelEntry {
        membership: Membership {
            last_read: channel.last_seq,
            mentions: 0,
            muted: false,
            starred: false,
            notifications: Default::default(),
        },
        channel,
    }
}

/// A top-level text message from the sample member in the sample channel.
#[must_use]
pub fn message(text: &str) -> Message {
    Message {
        id: MessageId(Uuid::from_u128(5)),
        channel: CHANNEL,
        seq: EventSeq(1),
        author: MEMBER,
        text: text.into(),
        blocks: Vec::new(),
        kind: MessageKind::Text,
        thread: None,
        broadcast: false,
        replies: None,
        reactions: Vec::new(),
        files: Vec::new(),
        previews: Vec::new(),
        forwarded: None,
        created_at: Timestamp::UNIX_EPOCH,
        edited_at: None,
        deleted: false,
    }
}

/// An enabled user group with one member and no default channels.
#[must_use]
pub fn group() -> Group {
    Group {
        id: GroupId(Uuid::from_u128(6)),
        name: "Design".into(),
        handle: "design".into(),
        description: String::new(),
        default_channels: Vec::new(),
        member_count: 1,
        created_by: Some(MEMBER),
        created_at: Timestamp::UNIX_EPOCH,
        updated_at: Timestamp::UNIX_EPOCH,
        disabled: false,
    }
}

/// A pending public-channel workspace export requested by the sample member.
#[must_use]
pub fn workspace_export() -> WorkspaceExport {
    WorkspaceExport {
        id: ExportId(Uuid::from_u128(6)),
        requested_by: MEMBER,
        status: ExportStatus::Pending,
        from: None,
        to: None,
        channels: Vec::new(),
        include_private: false,
        include_files: false,
        include_held: false,
        snapshot_at: Timestamp::UNIX_EPOCH,
        progress: ExportProgress::default(),
        size_bytes: None,
        failure_reason: None,
        created_at: Timestamp::UNIX_EPOCH,
        updated_at: Timestamp::UNIX_EPOCH,
        started_at: None,
        finished_at: None,
        cancelled_by: None,
        cancelled_at: None,
        expires_at: None,
    }
}

/// A sample uploaded text file from the sample member.
#[must_use]
pub fn file() -> File {
    File {
        id: FileId(Uuid::from_u128(7)),
        name: "notes.txt".into(),
        size: 128,
        media_type: "text/plain".into(),
        kind: FileKind::Text,
        width: None,
        height: None,
        has_thumbnail: false,
        uploaded_by: MEMBER,
        created_at: Timestamp::UNIX_EPOCH,
    }
}

/// An active workspace app with read/write message scopes.
#[must_use]
pub fn bot_app() -> BotApp {
    BotApp {
        id: BOT_APP,
        name: "Build Bot".into(),
        description: String::new(),
        bot_member: BOT_MEMBER,
        created_by: MEMBER,
        scopes: vec![BotScope::ChannelsRead, BotScope::MessagesWrite],
        enabled: true,
        created_at: Timestamp::UNIX_EPOCH,
        updated_at: Timestamp::UNIX_EPOCH,
    }
}

/// Metadata for an active bot token belonging to the sample app.
#[must_use]
pub fn bot_token_info() -> BotTokenInfo {
    BotTokenInfo {
        id: BotTokenId(Uuid::from_u128(9)),
        app: BOT_APP,
        name: "CI runner".into(),
        created_by: MEMBER,
        created_at: Timestamp::UNIX_EPOCH,
        last_used_at: None,
        revoked_at: None,
    }
}

/// Metadata for an active incoming webhook belonging to the sample app in the sample channel.
#[must_use]
pub fn webhook_info() -> WebhookInfo {
    WebhookInfo {
        id: WebhookId(Uuid::from_u128(10)),
        app: BOT_APP,
        channel: CHANNEL,
        name: "Deploy alerts".into(),
        created_by: MEMBER,
        created_at: Timestamp::UNIX_EPOCH,
        rotated_at: None,
        last_used_at: None,
        revoked_at: None,
    }
}

/// A workspace as seen by its only member, with one channel and no unread threads.
#[must_use]
pub fn boot() -> BootOutput {
    BootOutput {
        workspace: workspace(),
        me: MEMBER,
        away: false,
        members: vec![member()],
        channels: vec![channel_entry(channel())],
        groups: Vec::new(),
        unread_threads: 0,
        followed_threads: Vec::new(),
        unread_activity: 0,
        activity_last_read: EventSeq::ZERO,
        sections: Default::default(),
        max_file_bytes: None,
        emoji: Vec::new(),
        notifications: Default::default(),
        seq: EventSeq(1),
    }
}
