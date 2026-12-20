//! An invented team, for snapshots, tests and trying the app without a server.

use std::collections::BTreeMap;

use jiff::civil::date;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use rivet_client::session::{SavedAccount, SavedServer, SavedState};
use rivet_client::store::{ReminderNotice, Store};
use rivet_core::account::{Account, Secret};
use rivet_core::apps::{BotApp, BotScope, BotTokenInfo, WebhookInfo};
use rivet_core::channel::{BrowseEntry, Channel, ChannelEntry, ChannelKind, Membership};
use rivet_core::drafts::{self, Draft};
use rivet_core::emoji::{CustomEmoji, EmojiImage, EmojiSource};
use rivet_core::event::{Mentions, Presence, Signal};
use rivet_core::file::{File, FileKind};
use rivet_core::group::Group;
use rivet_core::links::{LinkPreview, MessageExpansion, MessageLink};
use rivet_core::member::{DndSchedule, Member, Status, Weekday};
use rivet_core::message::{Anchor, Forwarded, History, HistoryOutput, MAX_PAGE, Message, MessageKind, Post, Reaction, ThreadSummary};
use rivet_core::pins::{self, Pin};
use rivet_core::reminders::{self, Reminder};
use rivet_core::saved::{self, SavedItem, SavedState as CoreSavedState};
use rivet_core::scheduled::{self, ScheduledMessage, ScheduledStatus};
use rivet_core::search::{Excerpt, FileHit, Highlight, MessageHit, QuickChannel};
use rivet_core::sections::{BuiltInGroup, BuiltInSection, Section, SectionSort, SidebarSections};
use rivet_core::workspace::{BootOutput, Role, WhoCan, Workspace, WorkspaceEntry, WorkspaceSettings};
use rivet_core::{
    AccountId, ApiError, BotAppId, BotTokenId, ChannelId, EmojiId, ErrorCode, Event, EventSeq, FileId, GroupId, MemberId, MessageId, OrgId,
    ReminderId, ScheduledMessageId, SectionId, WebhookId, WorkspaceId,
};
use rune::{TextEdit, Tx};
use url::Url;
use uuid::Uuid;

use crate::app::{App, Connection, Place};
use crate::attach::{Attachment, Renaming, UploadState, demo_preview_pixels};
use crate::backend::Backend;
use crate::compose::ComposerTarget;
use crate::emoji_images::demo_badge_pixels;
use crate::emoji_manager::{AddImageForm, ManagerMode, StagedEmojiImage};
use crate::emoji_picker::Category;
use crate::find::{QuickItemId, SearchTab, SearchViewMode};
use crate::later::{self, ForwardDialog, ForwardSource, ForwardTarget, LaterTab, RemindDialog, RemindMode, ScheduleDialog};
use crate::link_previews::{DemoImage, demo_card_image};
use crate::models::{Catalog, Effort, Model};
use crate::pages::apps::{RevealedToken, RevealedWebhook};
use crate::pages::message_actions::{JUMP_HIGHLIGHT_DURATION, MenuAnchor};
use crate::pages::transcript::Transcript;
use crate::pages::{details, profile};
use crate::preferences::{Density, Section as PrefSection, ThemeId};
use crate::providers::{self, Provider, Readiness};
use crate::sidebar::{MenuTarget, SectionDialog, SidebarMenu, SidebarSubmenu};
use crate::ui::dialogs::InviteCode;

/// IDs that never change, so faces keep their colours from one snapshot to the next.
fn id(kind: u128, n: u128) -> Uuid {
    Uuid::from_u128(0x0197_a5f0_0000_7000_8000_0000_0000_0000 | (kind << 32) | n)
}

/// Builds a stable demo [`MemberId`] from index `n`.
fn member_id(n: u128) -> MemberId {
    MemberId(id(1, n))
}

/// Builds a stable demo [`ChannelId`] from index `n`.
fn channel_id(n: u128) -> ChannelId {
    ChannelId(id(2, n))
}

/// Builds a stable demo [`SectionId`] from index `n`.
fn section_id(n: u128) -> SectionId {
    SectionId(id(5, n))
}

/// Builds a stable demo [`EmojiId`] from index `n`.
fn emoji_id(n: u128) -> EmojiId {
    EmojiId(id(6, n))
}

/// Sample custom workspace emoji and aliases loaded in the demo workspace.
fn demo_custom_emoji() -> Vec<CustomEmoji> {
    vec![
        CustomEmoji {
            id: emoji_id(1),
            name: "northwind".into(),
            source: EmojiSource::Image(EmojiImage {
                media_type: "image/png".into(),
                size: 4_820,
                width: 128,
                height: 128,
                animated: false,
            }),
            created_by: member_id(MAYA),
            created_at: ago(60 * 24 * 14),
        },
        CustomEmoji {
            id: emoji_id(2),
            name: "party_parrot".into(),
            source: EmojiSource::Image(EmojiImage {
                media_type: "image/gif".into(),
                size: 18_420,
                width: 128,
                height: 128,
                animated: true,
            }),
            created_by: member_id(YUKI),
            created_at: ago(60 * 24 * 5),
        },
        CustomEmoji {
            id: emoji_id(3),
            name: "ship_it".into(),
            source: EmojiSource::Image(EmojiImage {
                media_type: "image/png".into(),
                size: 6_140,
                width: 128,
                height: 128,
                animated: false,
            }),
            created_by: member_id(TOMAS),
            created_at: ago(60 * 24 * 2),
        },
        CustomEmoji {
            id: emoji_id(4),
            name: "polly".into(),
            source: EmojiSource::Alias { target: "party_parrot".into() },
            created_by: member_id(DEV),
            created_at: ago(60 * 24),
        },
        CustomEmoji {
            id: emoji_id(5),
            name: "celebrate".into(),
            source: EmojiSource::Alias { target: "tada".into() },
            created_by: member_id(NOOR),
            created_at: ago(60 * 6),
        },
    ]
}

/// Inserts deterministic demo [`rune::Pixels`] for each sample custom image emoji.
fn seed_demo_emoji_images(home: &mut crate::app::Home) {
    let nw = demo_badge_pixels([184, 78, 36], [250, 240, 230], [136, 52, 20]);
    let parrot = demo_badge_pixels([42, 168, 128], [255, 224, 96], [24, 124, 92]);
    let ship = demo_badge_pixels([38, 118, 186], [242, 248, 255], [24, 84, 140]);
    home.emoji_images.insert_demo(emoji_id(1), nw.clone(), nw, false);
    home.emoji_images.insert_demo(emoji_id(2), parrot.clone(), parrot, true);
    home.emoji_images.insert_demo(emoji_id(3), ship.clone(), ship, false);
}

/// The people: display name, full name and title. The first is the reader.
const PEOPLE: [(&str, &str, &str); 9] = [
    ("Maya", "Maya Okafor", "Product lead"),
    ("Tomás", "Tomás Rivera", "Hardware engineer"),
    ("Ingrid", "Ingrid Solberg", "Operations"),
    ("Dev", "Dev Patel", "Firmware engineer"),
    ("Yuki", "Yuki Tanaka", "Industrial designer"),
    ("Sam", "Sam Whitfield", "Support lead"),
    ("Amara", "Amara Nwosu", "Supply chain"),
    ("Luca", "Luca Bianchi", "Quality"),
    ("Noor", "Noor Haddad", "Marketing"),
];
/// Index of Maya (the signed-in demo reader) in [`PEOPLE`].
const MAYA: u128 = 0;
/// Index of Tomás in [`PEOPLE`].
const TOMAS: u128 = 1;
/// Index of Ingrid in [`PEOPLE`].
const INGRID: u128 = 2;
/// Index of Dev in [`PEOPLE`].
const DEV: u128 = 3;
/// Index of Yuki in [`PEOPLE`].
const YUKI: u128 = 4;
/// Index of Sam in [`PEOPLE`].
const SAM: u128 = 5;
/// Index of Amara in [`PEOPLE`].
const AMARA: u128 = 6;
/// Index of Luca in [`PEOPLE`].
const LUCA: u128 = 7;
/// Index of Noor in [`PEOPLE`].
const NOOR: u128 = 8;

/// Index of the `#general` demo channel.
const GENERAL: u128 = 0;
/// Index of the `#launch-mk2` demo channel.
const LAUNCH: u128 = 1;
/// Index of the `#firmware` demo channel.
const FIRMWARE: u128 = 2;

/// The moment every snapshot shows: a Wednesday morning.
fn now() -> Timestamp {
    TimeZone::UTC.to_timestamp(date(2026, 6, 10).at(10, 42, 0, 0)).unwrap_or(Timestamp::UNIX_EPOCH)
}

/// Returns the fixed demo timestamp `minutes` before [`now`].
fn ago(minutes: i64) -> Timestamp {
    now().saturating_sub(SignedDuration::from_mins(minutes)).unwrap_or(Timestamp::UNIX_EPOCH)
}

/// Builds the full list of demo workspace members from [`PEOPLE`].
fn members() -> Vec<Member> {
    let people = PEOPLE.iter().zip(0..);
    people
        .map(|((display_name, full_name, title), n)| {
            let (pronouns, phone, time_zone, status, dnd_schedule, role) = match n {
                MAYA => (
                    "she/her",
                    "+44 20 7946 0182",
                    Some("Europe/London"),
                    Some(Status {
                        emoji: "sparkles".into(),
                        text: "Reviewing Mk II launch checklist".into(),
                        until: now().checked_add(SignedDuration::from_hours(3)).ok(),
                        pause_notifications: false,
                    }),
                    Some(DndSchedule {
                        start: jiff::civil::Time::constant(22, 0, 0, 0),
                        end: jiff::civil::Time::constant(8, 0, 0, 0),
                        days: vec![Weekday::Mon, Weekday::Tue, Weekday::Wed, Weekday::Thu, Weekday::Fri],
                    }),
                    Role::Owner,
                ),
                TOMAS => (
                    "he/him",
                    "+1 415 555 0148",
                    Some("America/New_York"),
                    Some(Status {
                        emoji: "headphones".into(),
                        text: "In the thermal lab".into(),
                        until: now().checked_add(SignedDuration::from_hours(2)).ok(),
                        pause_notifications: false,
                    }),
                    None,
                    Role::Admin,
                ),
                YUKI => ("she/her", "+81 3 5555 0190", Some("Asia/Tokyo"), None, None, Role::Member),
                INGRID => ("she/her", "", Some("Europe/Oslo"), None, None, Role::Member),
                DEV => ("he/him", "", Some("Asia/Kolkata"), None, None, Role::Member),
                SAM => ("", "", Some("Europe/London"), None, None, Role::Member),
                AMARA => ("", "", Some("Africa/Lagos"), None, None, Role::Member),
                LUCA => ("", "", Some("Europe/Rome"), None, None, Role::Member),
                NOOR => ("", "", Some("America/Los_Angeles"), None, None, Role::Guest),
                _ => ("", "", None, None, None, Role::Member),
            };
            Member {
                id: member_id(n),
                display_name: (*display_name).into(),
                full_name: (*full_name).into(),
                title: (*title).into(),
                pronouns: pronouns.into(),
                phone: phone.into(),
                time_zone: time_zone.map(str::to_owned),
                status,
                paused_until: None,
                dnd_schedule,
                role,
                bot: false,
                deactivated: false,
                guest_expires_at: None,
                joined_at: ago(60 * 24 * 90),
            }
        })
        .collect()
}

/// How a channel stands with the reader.
#[derive(Clone, Copy)]
enum Standing {
    /// Caught up to the newest message.
    Read,
    /// Has unread messages and zero mentions.
    Unread,
    /// Has unread messages with this many mentions.
    Mentions(i64),
    /// Has unread messages but notifications are muted.
    Muted,
}

/// Builds a demo public or private [`ChannelEntry`] with the given `(topic, purpose)` and unread `standing`.
fn channel(n: u128, kind: ChannelKind, name: &str, about: (&str, &str), standing: Standing) -> ChannelEntry {
    let last_seq = EventSeq(1_000);
    let last_read = if matches!(standing, Standing::Read) { last_seq } else { EventSeq(900) };
    ChannelEntry {
        channel: Channel {
            id: channel_id(n),
            kind,
            name: name.into(),
            topic: about.0.into(),
            purpose: about.1.into(),
            created_by: Some(member_id(MAYA)),
            created_at: ago(60 * 24 * 90),
            archived: false,
            is_default: n == GENERAL,
            member_count: i64::try_from(PEOPLE.len()).unwrap_or_default(),
            dm_members: Vec::new(),
            last_seq,
            retention: None,
        },
        membership: Membership {
            last_read,
            mentions: if let Standing::Mentions(count) = standing { count } else { 0 },
            muted: matches!(standing, Standing::Muted),
            starred: n == LAUNCH,
            notifications: rivet_core::notify::ChannelOverride::default(),
        },
    }
}

/// Builds a demo direct message or group DM with `people` (plus Maya), last active `minutes` ago.
fn direct(n: u128, people: &[u128], minutes: i64, standing: Standing) -> ChannelEntry {
    let kind = if people.len() > 1 { ChannelKind::Group } else { ChannelKind::Dm };
    let mut entry = channel(n, kind, "", ("", ""), standing);
    entry.channel.dm_members = std::iter::once(&MAYA).chain(people).map(|n| member_id(*n)).collect();
    entry.channel.member_count = i64::try_from(entry.channel.dm_members.len()).unwrap_or_default();
    // The newest conversation comes first.
    entry.channel.last_seq = EventSeq(1_000 - minutes);
    if matches!(standing, Standing::Read) {
        entry.membership.last_read = entry.channel.last_seq;
    }
    entry
}

/// Builds the full list of demo channels and direct messages for the sidebar.
fn channels() -> Vec<ChannelEntry> {
    use ChannelKind::{Private, Public};
    vec![
        channel(GENERAL, Public, "general", ("Company news. Keep it short.", "Announcements for everyone at Northwind."), Standing::Read),
        channel(LAUNCH, Public, "launch-mk2", ("Ships June 24 · plan is pinned", "Getting the Mk II out of the door."), Standing::Unread),
        channel(FIRMWARE, Public, "firmware", ("2.4 freezes on Friday", "Firmware, bootloader and the update service."), Standing::Read),
        channel(3, Public, "design", ("", "Work in progress. Critique welcome."), Standing::Unread),
        channel(4, Public, "support", ("On call: Sam", "What customers are telling us."), Standing::Mentions(2)),
        channel(5, Public, "supply-chain", ("", "Parts, lead times and prices."), Standing::Read),
        channel(6, Public, "random", ("", "Everything else."), Standing::Muted),
        channel(7, Private, "leadership", ("", "Planning and people."), Standing::Read),
        direct(20, &[TOMAS], 3, Standing::Mentions(1)),
        direct(21, &[YUKI], 60, Standing::Read),
        direct(22, &[INGRID, AMARA, LUCA], 120, Standing::Read),
        direct(23, &[SAM], 300, Standing::Read),
        direct(24, &[], 900, Standing::Read),
    ]
}

/// A message by `author`, `minutes` ago. Later ones have higher positions, as on a server.
fn message(n: u128, channel: u128, author: u128, minutes: i64, text: &str) -> Message {
    Message {
        id: MessageId(id(3, n)),
        channel: channel_id(channel),
        seq: EventSeq(1_000 - minutes.min(999)),
        author: member_id(author),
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
        created_at: ago(minutes),
        edited_at: None,
        deleted: false,
    }
}

/// Builds a [`Reaction`] for `emoji` from the given indices in [`PEOPLE`].
fn reaction(emoji: &str, people: &[u128]) -> Reaction {
    Reaction { emoji: emoji.into(), members: people.iter().map(|n| member_id(*n)).collect() }
}

/// The user group that [`group_mention_scene`] mentions.
fn design_group() -> Group {
    Group {
        id: GroupId(id(5, 1)),
        name: "Design".into(),
        handle: "design".into(),
        description: "Enclosures, print and the web".into(),
        default_channels: vec![channel_id(LAUNCH), channel_id(3)],
        member_count: 3,
        created_by: Some(member_id(MAYA)),
        created_at: ago(60 * 24 * 30),
        updated_at: ago(60 * 24 * 30),
        disabled: false,
    }
}

/// Active engineering user group shown alongside [`design_group`] in demo scenes.
fn firmware_group() -> Group {
    Group {
        id: GroupId(id(5, 3)),
        name: "Firmware".into(),
        handle: "firmware".into(),
        description: "Bootloader, sensors and OTA updates".into(),
        default_channels: vec![channel_id(FIRMWARE)],
        member_count: 3,
        created_by: Some(member_id(MAYA)),
        created_at: ago(60 * 24 * 25),
        updated_at: ago(60 * 24 * 12),
        disabled: false,
    }
}

/// Disabled user group kept in demo data to show disabled cards and list separation.
fn legacy_group() -> Group {
    Group {
        id: GroupId(id(5, 4)),
        name: "Mk I Support".into(),
        handle: "mk1-support".into(),
        description: "Retired first-generation field escalation".into(),
        default_channels: Vec::new(),
        member_count: 2,
        created_by: Some(member_id(INGRID)),
        created_at: ago(60 * 24 * 80),
        updated_at: ago(60 * 24 * 5),
        disabled: true,
    }
}

/// The message whose thread the demo opens.
const THREAD: u128 = 5;

/// Builds the sample messages shown in `#launch-mk2`.
fn launch_messages() -> Vec<Message> {
    let mention = |n| format!("<@{}>", member_id(n));
    let firmware = format!("<#{}>", channel_id(FIRMWARE));
    let mut all = vec![
        Message { kind: MessageKind::Joined, ..message(1, LAUNCH, NOOR, 990, "") },
        message(2, LAUNCH, NOOR, 985, "Hi all! I'll be running the launch page and the press list from here."),
        message(3, LAUNCH, INGRID, 980, "Welcome, Noor :wave: The plan is pinned, and the dates in it are current."),
        message(4, LAUNCH, AMARA, 105, "Enclosures cleared customs this morning. *All 4,000 units*, two days early."),
        message(
            THREAD,
            LAUNCH,
            TOMAS,
            64,
            &format!(
                "Thermal results are in. With the new pad the regulator stays at *61 °C* under full load, down from 78.\n> Target was 70 °C or lower\nI'd like to lock the board today. {} are you happy with it?",
                mention(MAYA)
            ),
        ),
        message(
            6,
            LAUNCH,
            DEV,
            52,
            &format!(
                "Firmware side is ready too. `2.4.0-rc2` is on the bench units, notes are in {firmware}. Two things left:\n1. Battery gauge drifts by ~2% when it's cold\n2. The status light should dim at night"
            ),
        ),
        message(
            7,
            LAUNCH,
            DEV,
            51,
            "```\ngauge: raw=3712mV temp=-4C soc=41% (expected 43%)\ngauge: raw=3698mV temp=-6C soc=38% (expected 41%)\n```",
        ),
        message(
            8,
            LAUNCH,
            YUKI,
            33,
            "Packaging proofs arrived and the orange is right this time. Photos here: <https://files.northwind.example/mk2/proofs|proof photos>",
        ),
        message(9, LAUNCH, NOOR, 12, "The page is ready to read. I need a final yes on the headline by Thursday."),
        message(10, LAUNCH, NOOR, 11, "Current favourite: _“Quiet power, anywhere.”_"),
        message(11, LAUNCH, SAM, 4, ":tada:"),
    ];
    // `&dyn Fn` uses dynamic dispatch so one local closure can accept several distinct closures below.
    let mut set = |n: u128, change: &dyn Fn(&mut Message)| {
        all.iter_mut().filter(|message| message.id == MessageId(id(3, n))).for_each(change);
    };
    set(4, &|m| m.reactions = vec![reaction("tada", &[MAYA, TOMAS, YUKI, SAM]), reaction("ship", &[DEV, LUCA])]);
    set(THREAD, &|m| {
        m.replies = Some(ThreadSummary {
            count: 4,
            last_seq: EventSeq(962),
            last_at: ago(38),
            members: [LUCA, DEV, TOMAS].map(member_id).to_vec(),
        });
        m.reactions = vec![reaction("fire", &[INGRID, DEV])];
    });
    set(8, &|m| m.edited_at = Some(ago(30)));
    set(10, &|m| m.reactions = vec![reaction("heart", &[YUKI, MAYA]), reaction("+1", &[TOMAS])]);
    all
}

/// Builds the demo thread rooted at [`THREAD`], including its root message and replies.
fn thread_messages() -> Vec<Message> {
    let root = MessageId(id(3, THREAD));
    let reply = |n, author, minutes, text: &str| Message { thread: Some(root), ..message(n, LAUNCH, author, minutes, text) };
    let mut all: Vec<Message> = launch_messages().into_iter().filter(|message| message.id == root).collect();
    all.extend([
        reply(50, LUCA, 58, "Was that with the enclosure closed? The last run had it open."),
        reply(51, TOMAS, 55, "Closed, at 35 °C ambient, for four hours. The log is on the bench machine."),
        reply(52, DEV, 47, "That gives us room to raise the charge current later. :eyes:"),
        reply(53, LUCA, 38, "Then I have nothing against it. I'll sign the test report after lunch."),
    ]);
    all
}

/// Builds the sample messages shown in `#general`.
fn general_messages() -> Vec<Message> {
    vec![
        message(30, GENERAL, INGRID, 700, "Reminder: the office is closed on Friday. The lab stays open for whoever needs it."),
        message(31, GENERAL, MAYA, 200, "We signed the lease for the second floor :tada: Desk plans by the end of the month."),
    ]
}

/// Builds the sample messages shown in the direct message with Tomás.
fn direct_messages() -> Vec<Message> {
    vec![
        message(40, 20, MAYA, 1_500, "Could you bring one of the bench units to the review tomorrow?"),
        message(41, 20, TOMAS, 1_490, "Sure. I'll bring two, in case one sulks."),
        message(42, 20, TOMAS, 3, "Do you have ten minutes before lunch? I'd like to show you something on the board."),
    ]
}

/// Builds the default custom sections shown in the demo sidebar.
fn demo_sections() -> SidebarSections {
    SidebarSections {
        custom: vec![
            Section {
                id: section_id(1),
                name: "Hardware".into(),
                emoji: Some("rocket".into()),
                position: 0,
                collapsed: false,
                sort: SectionSort::Manual,
                channels: vec![channel_id(FIRMWARE), channel_id(3)],
            },
            Section {
                id: section_id(2),
                name: "Operations".into(),
                emoji: Some("briefcase".into()),
                position: 1,
                collapsed: false,
                sort: SectionSort::Alphabetical,
                channels: vec![channel_id(5), channel_id(7)],
            },
        ],
        built_in: vec![
            BuiltInSection::default_for(BuiltInGroup::Starred),
            BuiltInSection::default_for(BuiltInGroup::Channels),
            BuiltInSection::default_for(BuiltInGroup::DirectMessages),
        ],
    }
}

/// The workspace's history as a server would send it, everything loaded.
fn store() -> Option<Store> {
    let workspace = Workspace {
        id: WorkspaceId(id(0, 1)),
        org_id: OrgId(id(0, 2)),
        name: "Northwind".into(),
        slug: "northwind".into(),
        icon_file: None,
        settings: WorkspaceSettings::default(),
        created_at: ago(60 * 24 * 90),
    };
    let boot = BootOutput {
        workspace,
        me: member_id(MAYA),
        away: false,
        members: members(),
        channels: channels(),
        groups: vec![design_group(), firmware_group(), legacy_group()],
        unread_threads: 0,
        followed_threads: Vec::new(),
        unread_activity: 0,
        activity_last_read: EventSeq::ZERO,
        sections: demo_sections(),
        max_file_bytes: Some(rivet_core::file::DEFAULT_MAX_FILE_BYTES),
        emoji: demo_custom_emoji(),
        notifications: rivet_core::notify::Preferences::default(),
        seq: EventSeq(1_000),
    };
    let mut store = Store::new(boot).ok()?;
    let pages = [
        (LAUNCH, None, launch_messages()),
        (LAUNCH, Some(MessageId(id(3, THREAD))), thread_messages()),
        (GENERAL, None, general_messages()),
        (20, None, direct_messages()),
    ];
    for (channel, thread, messages) in pages {
        let request = History { channel: channel_id(channel), thread, from: Anchor::Latest, limit: MAX_PAGE };
        store.add_page(
            request,
            HistoryOutput { messages, more_before: false, more_after: false, seq: EventSeq(1_000), expansions: Vec::new() },
        );
    }
    let launch_msgs = launch_messages();
    if let Some(pinned_msg) = launch_msgs.iter().find(|m| m.id == MessageId(id(3, 8))).cloned() {
        store.set_pins(
            channel_id(LAUNCH),
            pins::ListOutput {
                pins: vec![Pin { channel: channel_id(LAUNCH), message: pinned_msg, pinned_by: member_id(INGRID), pinned_at: ago(25) }],
                seq: EventSeq(1_000),
            },
        );
    }
    store.set_pins(channel_id(GENERAL), pins::ListOutput { pins: Vec::new(), seq: EventSeq(1_000) });
    store.set_pins(channel_id(20), pins::ListOutput { pins: Vec::new(), seq: EventSeq(1_000) });
    if let Some(saved_msg) = launch_msgs.iter().find(|m| m.id == MessageId(id(3, 9))).cloned() {
        store.add_saved_page(saved::ListOutput {
            items: vec![SavedItem {
                message: saved_msg,
                state: CoreSavedState::InProgress,
                due_at: None,
                saved_at: ago(10),
                updated_at: ago(10),
            }],
            next: None,
            seq: EventSeq(1_000),
        });
    }
    store.set_reminders(reminders::ListOutput { reminders: Vec::new(), seq: EventSeq(1_000) });
    store.set_scheduled(None, scheduled::ListOutput { messages: Vec::new(), seq: EventSeq(1_000) });
    store.set_drafts(drafts::ListOutput { drafts: Vec::new(), seq: EventSeq(1_000) });
    store.set_active([MAYA, TOMAS, DEV, YUKI, NOOR].map(member_id).to_vec());
    Some(store)
}

/// The app, signed in to the invented workspace, with its launch channel open.
#[must_use]
pub fn app(backend: Backend) -> App {
    let mut app = signed_out(backend);
    let Some(store) = store() else { return app };
    let workspace = store.workspace().id;
    let seq = store.seq();
    let acc = account();
    if let Ok(server_url) = Url::parse("https://chat.northwind.example") {
        app.saved.last_server = Some(server_url.clone());
        app.saved.servers = vec![SavedServer {
            url: server_url,
            last_account: Some(acc.id),
            accounts: vec![SavedAccount {
                id: acc.id,
                email: acc.email.clone(),
                name: acc.name.clone(),
                last_workspace: Some(workspace),
                last_channels: BTreeMap::from([(workspace, channel_id(LAUNCH))]),
                drafts: BTreeMap::new(),
                recent_searches: BTreeMap::new(),
                recent_emoji: Vec::new(),
            }],
        }];
    }
    app.account = Some(acc);
    app.workspaces = workspaces();
    app.backend.set_workspace(Some(workspace));
    app.show(store);
    app.open_channel(channel_id(LAUNCH));
    app.backend.follow(seq);
    if let Some(home) = &mut app.home {
        home.connection = Connection::Online;
        home.saved_loaded = true;
        seed_demo_emoji_images(home);
    }
    app
}

/// Builds the signed-in demo [`Account`] for Maya.
fn account() -> Account {
    Account {
        id: AccountId(id(0, 3)),
        email: "maya@northwind.example".into(),
        name: "Maya Okafor".into(),
        email_verified: true,
        totp_enabled: false,
        created_at: ago(60 * 24 * 90),
    }
}

/// Builds the list of demo workspaces shown in the workspace switcher and picker.
fn workspaces() -> Vec<WorkspaceEntry> {
    let entry = |n, name: &str, org: &str| WorkspaceEntry {
        workspace: Workspace {
            id: WorkspaceId(id(0, n)),
            org_id: OrgId(id(0, 2)),
            name: name.into(),
            slug: name.to_lowercase(),
            icon_file: None,
            settings: WorkspaceSettings::default(),
            created_at: ago(60 * 24 * 90),
        },
        org_name: org.into(),
        member_id: member_id(MAYA),
        role: Role::Owner,
    };
    vec![entry(1, "Northwind", "Northwind Power"), entry(4, "Field Trials", "Northwind Power")]
}

/// Builds a signed-out demo [`App`] pinned to the fixed snapshot clock and UTC.
pub(crate) fn signed_out(backend: Backend) -> App {
    App::new(backend, SavedState::new(), now(), TimeZone::UTC)
}

// Scenes

/// The launch channel, with someone writing.
pub fn channel_scene(app: &mut App) {
    let now = app.now;
    if let Some(home) = &mut app.home {
        home.store.signal(Signal::Typing { channel: channel_id(LAUNCH), thread: None, member: member_id(TOMAS) }, now);
    }
}

/// A thread beside its channel.
pub fn thread_scene(app: &mut App) {
    app.open_thread(MessageId(id(3, THREAD)));
}

/// A direct message.
pub fn direct_scene(app: &mut App) {
    app.open_channel(channel_id(20));
}

/// A channel nobody has written in, or whose messages are still on their way.
pub fn loading_scene(app: &mut App) {
    app.open_channel(channel_id(3));
}

/// A channel whose older history failed to load, showing the error and a retry button at the top.
pub fn older_failed_scene(app: &mut App) {
    let channel = channel_id(5);
    let messages = vec![
        message(60, 5, AMARA, 320, "Lead time on the revised connectors moved to three weeks."),
        message(61, 5, INGRID, 140, "Locked in the backup supplier so June production stays on schedule."),
    ];
    let request = History { channel, thread: None, from: Anchor::Latest, limit: MAX_PAGE };
    if let Some(home) = &mut app.home {
        home.store.add_page(
            request,
            HistoryOutput { messages, more_before: true, more_after: false, seq: EventSeq(1_000), expansions: Vec::new() },
        );
    }
    app.open_channel(channel);
    if let Some(home) = &mut app.home {
        home.transcript.finish_loading(Some("The server can't be reached.".into()));
    }
}

/// A channel without a single message.
pub fn empty_channel_scene(app: &mut App) {
    let request = History { channel: channel_id(5), thread: None, from: Anchor::Latest, limit: MAX_PAGE };
    if let Some(home) = &mut app.home {
        home.store.add_page(
            request,
            HistoryOutput { messages: Vec::new(), more_before: false, more_after: false, seq: EventSeq(1_000), expansions: Vec::new() },
        );
    }
    app.open_channel(channel_id(5));
}

/// A channel just made: no messages and no description yet.
pub fn new_channel_scene(app: &mut App) {
    empty_channel_scene(app);
    let Some(home) = &mut app.home else { return };
    let Some(mut channel) = home.store.channel(channel_id(5)).map(|entry| entry.channel.clone()) else { return };
    channel.purpose.clear();
    let next_seq = EventSeq(home.store.seq().0 + 1);
    home.store.apply(next_seq, Event::ChannelUpdated { channel });
}

/// Someone who is in no channel and has no direct messages.
pub fn no_channels_scene(app: &mut App) {
    let Some(home) = &mut app.home else { return };
    // The IDs are collected first, because the loop changes the store that `channels` borrows.
    let channels: Vec<ChannelId> = home.store.channels().map(|entry| entry.channel.id).collect();
    for channel in channels {
        let next_seq = EventSeq(home.store.seq().0 + 1);
        home.store.apply(next_seq, Event::ChannelDeleted { channel });
    }
    home.thread = None;
    home.transcript = Transcript::nowhere();
}

/// A message being sent, one that failed, and no connection.
pub fn offline_scene(app: &mut App) {
    let now = app.now;
    let place = Place { channel: channel_id(LAUNCH), thread: None };
    let post = |n: u128, text: &str| Post {
        channel: place.channel,
        text: text.into(),
        thread: None,
        broadcast: false,
        nonce: id(4, n),
        files: Vec::new(),
        kind: Default::default(),
        blocks: Vec::new(),
    };
    if let Some(home) = &mut app.home {
        home.connection = Connection::Offline;
        home.store.signal(Signal::Presence { member: member_id(TOMAS), presence: Presence::Away }, now);
        home.store.post_started(&post(1, "Yes from me on the headline."), now);
        home.store.post_failed(id(4, 1), ApiError::new(ErrorCode::Unreachable, "The server can't be reached."));
        home.store.post_started(&post(2, "Tomás, please go ahead and lock the board."), now);
    }
    app.changed();
}

/// A saved copy opened offline with its calm timestamp notice, a message waiting to go out, and
/// one refused by the server.
pub fn offline_cached_scene(app: &mut App) {
    let now = app.now;
    let place = Place { channel: channel_id(LAUNCH), thread: None };
    let post = |n: u128, text: &str| Post {
        channel: place.channel,
        text: text.into(),
        thread: None,
        broadcast: false,
        nonce: id(4, 10 + n),
        files: Vec::new(),
        kind: Default::default(),
        blocks: Vec::new(),
    };
    if let Some(home) = &mut app.home {
        home.connection = Connection::Offline;
        home.showing_cached = true;
        home.synced_at = Some(ago(27));
        home.store.signal(Signal::Presence { member: member_id(TOMAS), presence: Presence::Away }, now);
        home.store.post_started(&post(1, "I checked the hinge tolerance on the flight—looks good."), ago(4));
        home.store.post_started(&post(2, "Let's freeze the silkscreen once I'm back on Wi-Fi."), ago(1));
        home.store.post_failed(id(4, 11), ApiError::new(ErrorCode::Forbidden, "You can't post in an archived channel."));
    }
    app.changed();
}

/// A message being edited, and one half written.
pub fn writing_scene(app: &mut App) {
    let place = Place { channel: channel_id(GENERAL), thread: None };
    let mine = general_messages().into_iter().find(|message| message.author == member_id(MAYA));
    app.open_channel(channel_id(GENERAL));
    if let Some(message) = mine {
        app.start_editing(place, &message);
    }
    if let Some(home) = &mut app.home {
        *home.draft(place) = TextEdit::new("The plans are on the wall by the kitchen.\nBring a pen if you have opinions.");
    }
}

/// The pointer over one of the reader's own messages.
pub fn hover_scene(app: &mut App) {
    app.open_channel(channel_id(GENERAL));
    let mine = general_messages().into_iter().find(|message| message.author == member_id(MAYA));
    if let (Some(home), Some(message)) = (&mut app.home, mine) {
        home.transcript.hover(message.id);
    }
}

/// A message that mentions a user group, and one that mentions a group the app doesn't know.
pub fn group_mention_scene(app: &mut App) {
    app.open_channel(channel_id(GENERAL));
    let known = design_group().id;
    let unknown = GroupId(id(5, 2));
    let text = format!("<!subteam^{known}> the new enclosure photos are up. <!subteam^{unknown}> can pick the ones for print.");
    if let Some(home) = &mut app.home {
        let message = Message { seq: EventSeq(1_001), ..message(90, GENERAL, TOMAS, 1, &text) };
        home.store.apply(EventSeq(1_001), Event::MessagePosted { message, mentions: Mentions::default(), nonce: None });
    }
}

/// The menu under the workspace's name.
pub fn menu_scene(app: &mut App) {
    app.workspace_menu = true;
}

/// The list of channels to join.
pub fn find_scene(app: &mut App) {
    let joined = channels().into_iter().filter(|entry| !entry.channel.kind.is_direct());
    let mut found: Vec<BrowseEntry> = joined.map(|entry| BrowseEntry { channel: entry.channel, joined: true }).collect();
    let others = [(10, "book-club", "One book a month, no homework."), (11, "cycling", "Routes, repairs and Thursday rides.")];
    found.extend(others.map(|(n, name, purpose)| BrowseEntry {
        channel: channel(n, ChannelKind::Public, name, ("", purpose), Standing::Read).channel,
        joined: false,
    }));
    let mut archived = channel(12, ChannelKind::Public, "launch-mk1", ("", "First generation launch archive."), Standing::Read).channel;
    archived.archived = true;
    archived.member_count = 6;
    found.push(BrowseEntry { channel: archived, joined: false });
    found.sort_by(|a, b| a.channel.name.cmp(&b.channel.name));
    app.browser.show_find();
    app.browser.show_found(found);
}

/// The form for a new channel.
pub fn create_scene(app: &mut App) {
    app.browser.show_create();
}

/// Choosing who to write to.
pub fn people_scene(app: &mut App) {
    app.browser.show_people(vec![member_id(DEV), member_id(LUCA)]);
}

/// Searching for one more person to write to, with the chosen people still in view.
pub fn people_search_scene(app: &mut App) {
    people_scene(app);
    *app.browser.query_mut() = TextEdit::new("yu");
}

/// Writing to eight people, the most a group can have, so that their chips need a second line.
pub fn people_many_scene(app: &mut App) {
    app.browser.show_people([DEV, LUCA, AMARA, INGRID, NOOR, SAM, TOMAS, YUKI].map(member_id).to_vec());
}

/// An invite to send.
pub fn invite_scene(app: &mut App) {
    let expires = now().saturating_add(SignedDuration::from_hours(24 * 14)).unwrap_or(Timestamp::MAX);
    app.invite = Some(InviteCode::member(Secret::new("northwind-7f3k-q2mx-84tz"), expires));
}

/// A question before deleting.
pub fn confirm_scene(app: &mut App) {
    app.ask_to_delete(MessageId(id(3, 31)));
}

/// Notices of both kinds.
pub fn notices_scene(app: &mut App) {
    app.toast("Invite code copied.");
    app.toast_error("You can only edit your own messages.");
}

/// A prefilled join form with a fresh, disposable code that never appears in the scene.
pub fn join_invite_scene(app: &mut App) {
    if let Some((server, _)) = app.cache_identity() {
        app.open_join_form(crate::link::InviteLink { server, code: Secret::new(Uuid::new_v4().to_string()) });
    }
}

/// An invite that requires sign-in before the reader can join.
pub fn invite_sign_in_scene(app: &mut App) {
    let server = app.saved.last_server.clone();
    sign_in_scene(app);
    if let Some(server) = server {
        app.open_join_form(crate::link::InviteLink { server, code: Secret::new(Uuid::new_v4().to_string()) });
    }
}

/// A new window.
pub fn sign_in_scene(app: &mut App) {
    *app = signed_out(Backend::null());
}

/// Making an account, after a mistake.
pub fn sign_up_scene(app: &mut App) {
    sign_in_scene(app);
    app.sign_in.new_account = true;
    app.sign_in.name = TextEdit::new("Maya Okafor");
    app.sign_in.email = TextEdit::new("maya@northwind.example");
    app.sign_in.error = Some("Choose a password of at least 10 characters.".into());
}

/// Asked for a code after the password, and the first one was wrong.
pub fn second_step_scene(app: &mut App) {
    sign_in_scene(app);
    app.sign_in.challenge = Some(Secret::new("demo"));
    app.sign_in.error = Some("That code didn't match. Try again.".into());
}

/// Signed in, with workspaces to choose from.
pub fn workspaces_scene(app: &mut App) {
    sign_in_scene(app);
    app.account = Some(account());
    app.workspaces = workspaces();
}

/// Signed in, and in no workspace yet.
pub fn first_workspace_scene(app: &mut App) {
    sign_in_scene(app);
    app.account = Some(account());
}

/// Composer toolbar shown with formatted text, a mention pill, and a channel link.
pub fn composer_toolbar_scene(app: &mut App) {
    let place = Place { channel: channel_id(LAUNCH), thread: None };
    if let Some(home) = &mut app.home {
        let mut edit = crate::compose::from_markup(
            &format!(
                "Update for <@{}> on <#{}>:\n- *Thermal test* passed at `61 °C`\n- _Proofs_ look good in <https://files.northwind.example/mk2|the deck>\n> Ready to lock the board today.",
                member_id(TOMAS),
                channel_id(FIRMWARE),
            ),
            home,
        );
        edit.focused = true;
        // Put caret inside `*Thermal test*` so Bold lights up in the toolbar.
        if let Some(pos) = edit.text.find("Thermal") {
            edit.set_caret(pos + 2);
        }
        home.drafts.insert(place, edit);
        home.toolbar_visible = true;
    }
}

/// Mention suggestion popup open while typing `@`.
pub fn suggest_mention_scene(app: &mut App) {
    let place = Place { channel: channel_id(LAUNCH), thread: None };
    if let Some(home) = &mut app.home {
        let mut edit = TextEdit::new("Looping in @");
        edit.focused = true;
        home.drafts.insert(place, edit);
    }
}

/// Channel suggestion popup open while typing `#`.
pub fn suggest_channel_scene(app: &mut App) {
    let place = Place { channel: channel_id(LAUNCH), thread: None };
    if let Some(home) = &mut app.home {
        let mut edit = TextEdit::new("Full notes are over in #");
        edit.focused = true;
        home.drafts.insert(place, edit);
    }
}

/// Emoji suggestion popup open while typing `:ta`.
pub fn suggest_emoji_scene(app: &mut App) {
    let place = Place { channel: channel_id(LAUNCH), thread: None };
    if let Some(home) = &mut app.home {
        let mut edit = TextEdit::new("Ships on schedule :ta");
        edit.focused = true;
        home.drafts.insert(place, edit);
    }
}

/// A long multi-paragraph draft that reaches the composer height cap and scrolls.
pub fn composer_long_scene(app: &mut App) {
    let place = Place { channel: channel_id(LAUNCH), thread: None };
    let body = [
        "*Launch readiness checklist*",
        "1. Lock Mk II board revision with hardware and quality sign-off.",
        "2. Freeze firmware `2.4.0-rc2` once the cold-temperature battery gauge drift is calibrated.",
        "3. Confirm final packaging colour proofs with the printer before Friday noon.",
        "4. Publish updated spec sheet and press photos to the launch page.",
        "5. Brief support on the night-dimming status light behaviour and replacement policy.",
        "",
        "> Target ship date remains June 24. Flag any supplier delay in #supply-chain right away.",
        "",
        "Open questions for tomorrow's review:",
        "- Do we include the braided USB-C cable in the first 4,000 units?",
        "- Who owns the live status checklist during the morning rollout?",
        "- Are the bench logs archived for every unit in the burn-in batch?",
        "- Should we stage the firmware update service 24 hours ahead of the announcement?",
    ]
    .join("\n");
    if let Some(home) = &mut app.home {
        let mut edit = TextEdit::new(body);
        edit.focused = true;
        home.drafts.insert(place, edit);
    }
}

/// The message box dragged taller than its short draft.
pub fn composer_resized_scene(app: &mut App) {
    composer_toolbar_scene(app);
    app.preferences.composer_height = Some(240);
}

/// The message box dragged shorter than its long draft, which scrolls.
pub fn composer_resized_small_scene(app: &mut App) {
    composer_long_scene(app);
    app.preferences.composer_height = Some(56);
}

/// The message box dragged as tall as it goes, with more attached files than fit on one row.
pub fn composer_resized_files_scene(app: &mut App) {
    let place = Place { channel: channel_id(LAUNCH), thread: None };
    if let Some(home) = &mut app.home {
        for n in 1..=12 {
            let name = format!("bench-log-{n}.csv");
            let file = demo_file(20 + u128::from(n), &name, 48_120, "text/csv", FileKind::Text, MAYA);
            home.attach.push_demo(place, Attachment::demo(n, &name, 48_120, FileKind::Text, UploadState::Ready(file), None));
        }
        *home.draft(place) = TextEdit::new("Every log from the burn-in batch.");
    }
    app.preferences.composer_height = Some(u16::MAX);
}

/// Editing your own message in place with the inline composer.
pub fn editing_scene(app: &mut App) {
    let place = Place { channel: channel_id(GENERAL), thread: None };
    let mine = general_messages().into_iter().find(|message| message.author == member_id(MAYA));
    app.open_channel(channel_id(GENERAL));
    if let Some(message) = mine {
        app.start_editing(place, &message);
    }
}

/// Inline edit after a failed save: edited text stays intact with the error shown.
pub fn failed_edit_scene(app: &mut App) {
    editing_scene(app);
    if let Some(editing) = app.home.as_mut().and_then(|home| home.editing.as_mut()) {
        editing.edit = TextEdit::new("We signed the lease for the second floor :tada: Desk plans by *Monday*.");
        editing.edit.focused = true;
        editing.error = Some("The server couldn't be reached. Your changes were kept—try saving again.".into());
    }
}

/// Sidebar marking channels that hold unsent drafts while reading another channel.
pub fn channel_draft_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        home.drafts.insert(Place { channel: channel_id(GENERAL), thread: None }, TextEdit::new("Quick note about Friday's lab hours…"));
        home.drafts.insert(Place { channel: channel_id(FIRMWARE), thread: None }, TextEdit::new("Checking `2.4.0-rc2` on unit 14."));
        home.drafts
            .insert(Place { channel: channel_id(20), thread: None }, TextEdit::new("Free at 11:30 if you want to look at the board."));
    }
}

/// Preferences open to the Appearance section.
pub fn preferences_appearance_scene(app: &mut App) {
    app.open_preferences(PrefSection::Appearance);
}

/// Preferences open to the Accessibility section.
pub fn preferences_accessibility_scene(app: &mut App) {
    app.open_preferences(PrefSection::Accessibility);
}

/// Agents cannot read Rivet by default.
pub fn agents_scene(app: &mut App) {
    app.agents.program = Some("/usr/bin/rivet".into());
    app.open_preferences(PrefSection::Agents);
}

/// The switch shows that local agents can read Rivet.
pub fn agents_enabled_scene(app: &mut App) {
    app.preferences.mcp = true;
    agents_scene(app);
}

/// Preferences open to the Keyboard shortcuts section.
pub fn preferences_shortcuts_scene(app: &mut App) {
    app.open_preferences(PrefSection::Shortcuts);
}

/// Opens Writing help with `provider` chosen. `readiness` is what was found about Claude, Codex and
/// Antigravity, and those that are ready have invented models.
fn writing_help(app: &mut App, provider: Provider, readiness: [Readiness; 3]) {
    use Effort::{High, Low, Max, Medium, XHigh};

    app.preferences.refine_with = Some(provider);
    app.open_preferences(PrefSection::Writing);
    let model = |id: &str, label: &str, efforts: &[Effort]| Model { id: id.into(), label: label.into(), efforts: efforts.into() };
    // Opening starts the checks, which never end in the demo.
    for (provider, readiness) in Provider::ALL.into_iter().zip(readiness) {
        let models = match provider {
            Provider::Claude => vec![
                model("claude-opus-5-5", "Claude Opus 5.5", &[Low, Medium, High, XHigh, Max]),
                model("claude-sonnet-5-5", "Claude Sonnet 5.5", &[Low, Medium, High, XHigh, Max]),
                model("claude-haiku-4-5", "Claude Haiku 4.5", &[]),
            ],
            Provider::Codex => vec![
                model("gpt-6.3-astra", "GPT-6.3-Astra", &[Low, Medium, High, XHigh, Max]),
                model("gpt-6-luna", "GPT-6-Luna", &[Low, Medium, High]),
            ],
            Provider::Antigravity => vec![
                model("gemini-4-neon", "Gemini Neon", &[Low, Medium, High, XHigh]),
                model("gemini-4-carbon", "Gemini Carbon", &[Low, Medium, High]),
            ],
        };
        let setup = app.writing.of_mut(provider);
        if !readiness.needs_setup() {
            setup.catalog = Catalog::Ready(models);
        }
        setup.readiness = readiness;
    }
}

/// Writing help with Claude chosen and no provider set up.
pub fn preferences_writing_scene(app: &mut App) {
    writing_help(app, Provider::Claude, [Readiness::NoKey, Readiness::SignedOut, Readiness::NotInstalled]);
}

/// Writing help with all three providers set up, and a model and an effort chosen for Codex.
pub fn preferences_writing_key_scene(app: &mut App) {
    writing_help(app, Provider::Claude, [Readiness::Ready, Readiness::Ready, Readiness::Installed]);
    app.choose_model(Provider::Codex, "gpt-6-luna");
    app.choose_effort(Provider::Codex, Some(Effort::Medium));
}

/// The same with the menu of Claude's models open.
pub fn preferences_writing_models_scene(app: &mut App) {
    preferences_writing_key_scene(app);
    app.writing.of_mut(Provider::Claude).model_menu.open();
}

/// Writing help with a saved key that Anthropic refuses.
pub fn preferences_writing_refused_key_scene(app: &mut App) {
    writing_help(app, Provider::Claude, [Readiness::Ready, Readiness::Ready, Readiness::Installed]);
    app.writing.of_mut(Provider::Claude).catalog = Catalog::Failed(providers::KEY_REFUSED.to_owned());
}

/// Writing help with Codex installed and nobody signed in to it.
pub fn preferences_writing_signed_out_scene(app: &mut App) {
    writing_help(app, Provider::Codex, [Readiness::Ready, Readiness::SignedOut, Readiness::Installed]);
}

/// A draft that a provider is refining.
pub fn refining_scene(app: &mut App) {
    let place = Place { channel: channel_id(GENERAL), thread: None };
    app.open_channel(place.channel);
    app.preferences.refine_with = Some(Provider::Claude);
    *app.draft(place) =
        TextEdit::new("hey all, lab hours is moved to friday becuase of the fire drill, see <https://wiki.example/lab|the rota>");
    app.composer_refine(ComposerTarget::Place(place));
}

/// The same draft after it was refined, with a way to undo it.
pub fn refined_scene(app: &mut App) {
    refining_scene(app);
    let target = ComposerTarget::Place(Place { channel: channel_id(GENERAL), thread: None });
    let answer = "Hi all, lab hours move to Friday because of the fire drill. See [[1]].";
    if let Some(id) = app.refining(target) {
        app.refine_finished(target, id, Ok(answer.to_owned()));
    }
}

/// The main channel in compact message layout.
pub fn compact_scene(app: &mut App) {
    app.preferences.density = Density::Compact;
}

/// The main channel at 150% text size with underlined links enabled.
pub fn large_text_scene(app: &mut App) {
    app.preferences.text_size = 150;
    app.preferences.underline_links = true;
}

/// The main channel using the Forest theme.
pub fn theme_forest_scene(app: &mut App) {
    app.preferences.theme = ThemeId::Forest;
}

/// The main channel using the Aubergine theme.
pub fn theme_aubergine_scene(app: &mut App) {
    app.preferences.theme = ThemeId::Aubergine;
}

/// The main channel using the Ocean theme.
pub fn theme_ocean_scene(app: &mut App) {
    app.preferences.theme = ThemeId::Ocean;
}

/// Composer toolbar at 150% text size for verifying large-text layout in small windows.
pub fn composer_large_text_scene(app: &mut App) {
    composer_toolbar_scene(app);
    app.preferences.text_size = 150;
    app.preferences.underline_links = true;
}

/// Mention suggestion popup at 150% text size for verifying popup layout in small windows.
pub fn suggest_mention_large_text_scene(app: &mut App) {
    suggest_mention_scene(app);
    app.preferences.text_size = 150;
}

/// Composer toolbar using the Forest theme.
pub fn composer_forest_scene(app: &mut App) {
    composer_toolbar_scene(app);
    app.preferences.theme = ThemeId::Forest;
}

/// Mention suggestion popup using the Forest theme.
pub fn suggest_mention_forest_scene(app: &mut App) {
    suggest_mention_scene(app);
    app.preferences.theme = ThemeId::Forest;
}

/// Collapsed sidebar sections still showing unread conversations and the currently open one.
pub fn sidebar_collapsed_scene(app: &mut App) {
    let firmware = channel_id(FIRMWARE);
    let messages = vec![
        message(70, FIRMWARE, DEV, 180, "`2.4.0-rc2` is flashed on bench units 12 through 18. Cold-soak run starts at noon."),
        message(71, FIRMWARE, TOMAS, 95, "Looks clean on the scope. Night-dimming PWM curve drops smoothly below 8 lux."),
    ];
    let request = History { channel: firmware, thread: None, from: Anchor::Latest, limit: MAX_PAGE };
    if let Some(home) = &mut app.home {
        home.store.add_page(
            request,
            HistoryOutput { messages, more_before: false, more_after: false, seq: EventSeq(1_000), expansions: Vec::new() },
        );
    }
    app.open_channel(firmware);
    if let Some(home) = &mut app.home {
        home.store.sections_mut().set_local_section(section_id(1), None, None, Some(true), None);
        home.store.sections_mut().set_local_section(section_id(2), None, None, Some(true), None);
        home.store.sections_mut().set_local_built_in(BuiltInGroup::Channels, Some(true), None);
        home.store.sections_mut().set_local_built_in(BuiltInGroup::DirectMessages, Some(true), None);
    }
}

/// Sidebar filtered to show unread conversations only.
pub fn sidebar_unread_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        home.sidebar.unread_only = true;
    }
}

/// Context menu open on a channel with its "Move to" submenu expanded.
pub fn sidebar_channel_menu_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        home.sidebar.menu = Some(SidebarMenu {
            target: MenuTarget::Channel(channel_id(4)),
            at: Some((160.0, 505.0)),
            anchor: None,
            submenu: Some(SidebarSubmenu::MoveTo),
        });
    }
}

/// Context menu open on a custom section header with its "Sort by" submenu expanded.
pub fn sidebar_section_menu_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        home.sidebar.menu = Some(SidebarMenu {
            target: MenuTarget::CustomSection(section_id(1)),
            at: Some((160.0, 265.0)),
            anchor: None,
            submenu: Some(SidebarSubmenu::Sort),
        });
    }
}

/// Dialog open to create a new custom sidebar section with a chosen emoji.
pub fn sidebar_new_section_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        let mut dialog = SectionDialog::create(None);
        dialog.name = TextEdit::new("Customer launch");
        dialog.name.focused = true;
        dialog.emoji = TextEdit::new("sparkles");
        home.sidebar.dialog = Some(dialog);
    }
}

/// New section dialog and organised sidebar at 150% text size for verifying small-window layout.
pub fn sidebar_large_text_scene(app: &mut App) {
    sidebar_new_section_scene(app);
    app.preferences.text_size = 150;
}

/// Context menu open on one of the reader's own messages, showing every action and its shortcut.
pub fn message_menu_scene(app: &mut App) {
    app.open_channel(channel_id(GENERAL));
    let place = Place { channel: channel_id(GENERAL), thread: None };
    let mine = general_messages().into_iter().find(|message| message.author == member_id(MAYA));
    if let Some(message) = mine {
        app.open_message_menu(place, message.id, MenuAnchor::Toolbar);
    }
}

/// Context menu at 150% text size for verifying menu layout in small windows.
pub fn message_menu_large_text_scene(app: &mut App) {
    message_menu_scene(app);
    app.preferences.text_size = 150;
}

/// Context menu using the Forest theme.
pub fn message_menu_forest_scene(app: &mut App) {
    message_menu_scene(app);
    app.preferences.theme = ThemeId::Forest;
}

/// Emoji reaction picker popover open on a message.
pub fn reaction_picker_scene(app: &mut App) {
    let place = Place { channel: channel_id(LAUNCH), thread: None };
    let target = MessageId(id(3, 10));
    if let Some(home) = &mut app.home {
        home.transcript.hover(target);
    }
    let mut tx = Tx::default();
    app.open_reaction_picker(place, target, "message-react".to_owned(), &mut tx);
}

/// Pinned and saved marks on messages, alongside keyboard focus selection in the message list.
pub fn pinned_saved_scene(app: &mut App) {
    let target_both = MessageId(id(3, 9));
    let selected = MessageId(id(3, 10));
    if let Some(home) = &mut app.home {
        for draft in home.drafts.values_mut() {
            draft.focused = false;
        }
        if let Some(msg) = home.store.find_message(channel_id(LAUNCH), None, target_both).cloned() {
            let next_seq = EventSeq(home.store.seq().0 + 1);
            home.store.apply(
                next_seq,
                rivet_core::Event::PinAdded {
                    pin: Pin { channel: channel_id(LAUNCH), message: msg, pinned_by: member_id(INGRID), pinned_at: ago(8) },
                },
            );
        }
        home.transcript.select(Some(selected));
        home.transcript.set_list_focused(true);
    }
}

/// A message momentarily highlighted after jumping to it from a `rivet://` link.
pub fn jump_highlight_scene(app: &mut App) {
    let until = app.now.saturating_add(JUMP_HIGHLIGHT_DURATION).unwrap_or(Timestamp::MAX);
    if let Some(home) = &mut app.home {
        home.transcript.highlight_message(MessageId(id(3, 8)), until);
    }
}

/// Thread pane with "Also send to #launch-mk2" checked and a reply ready to broadcast.
pub fn thread_broadcast_scene(app: &mut App) {
    let root = MessageId(id(3, THREAD));
    app.open_thread(root);
    let place = Place { channel: channel_id(LAUNCH), thread: Some(root) };
    app.toggle_broadcast(place);
    if let Some(home) = &mut app.home {
        *home.draft(place) = TextEdit::new("Thermal sign-off is complete — locking the board revision today.");
    }
}

/// Builds a deterministic demo [`File`] record.
fn demo_file(n: u128, name: &str, size: i64, media_type: &str, kind: FileKind, uploader: u128) -> File {
    File {
        id: FileId(id(5, n)),
        name: name.into(),
        size,
        media_type: media_type.into(),
        kind,
        width: (kind == FileKind::Image).then_some(1600),
        height: (kind == FileKind::Image).then_some(1200),
        has_thumbnail: kind == FileKind::Image,
        uploaded_by: member_id(uploader),
        created_at: ago(5),
    }
}

/// Composer with staged image preview, in-progress upload, failed upload, and messages carrying files.
pub fn composer_attachments_scene(app: &mut App) {
    let place = Place { channel: channel_id(LAUNCH), thread: None };
    let ready_file = demo_file(1, "board-rev3.png", 1_480_200, "image/png", FileKind::Image, MAYA);
    let posted_pdf = demo_file(2, "mk2-thermal-report.pdf", 2_621_440, "application/pdf", FileKind::Pdf, TOMAS);
    let posted_img = demo_file(3, "enclosure-proof.jpg", 940_032, "image/jpeg", FileKind::Image, YUKI);
    if let Some(home) = &mut app.home {
        // Append two confirmed messages carrying files (one with text, one file-only) to the timeline.
        let mut with_files = message(80, LAUNCH, TOMAS, 2, "Here is the signed thermal report.");
        with_files.seq = EventSeq(1_001);
        with_files.files = vec![posted_pdf];
        let mut files_only = message(81, LAUNCH, YUKI, 1, "");
        files_only.seq = EventSeq(1_002);
        files_only.files = vec![posted_img];
        home.store
            .apply(EventSeq(1_001), rivet_core::Event::MessagePosted { message: with_files, mentions: Default::default(), nonce: None });
        home.store
            .apply(EventSeq(1_002), rivet_core::Event::MessagePosted { message: files_only, mentions: Default::default(), nonce: None });

        let preview = demo_preview_pixels([204, 118, 66], [236, 179, 134]);
        home.attach.push_demo(
            place,
            Attachment::demo(1, "board-rev3.png", 1_480_200, FileKind::Image, UploadState::Ready(ready_file), Some(preview)),
        );
        home.attach.push_demo(
            place,
            Attachment::demo(
                2,
                "thermal-log.pdf",
                3_145_728,
                FileKind::Pdf,
                UploadState::Uploading { sent: 1_950_351, total: 3_145_728 },
                None,
            ),
        );
        home.attach.push_demo(
            place,
            Attachment::demo(
                3,
                "bench-capture.zip",
                8_388_608,
                FileKind::Other,
                UploadState::Failed("The connection to the server was lost.".into()),
                None,
            ),
        );
        *home.draft(place) = TextEdit::new("Attaching the latest board photo and thermal run.");
    }
    app.changed();
}

/// Composer with one staged attachment open in inline rename mode.
pub fn composer_attach_rename_scene(app: &mut App) {
    let place = Place { channel: channel_id(LAUNCH), thread: None };
    let ready_file = demo_file(4, "IMG_4821.png", 1_120_000, "image/png", FileKind::Image, MAYA);
    if let Some(home) = &mut app.home {
        let preview = demo_preview_pixels([72, 134, 108], [132, 186, 160]);
        home.attach.push_demo(
            place,
            Attachment::demo(1, "IMG_4821.png", 1_120_000, FileKind::Image, UploadState::Ready(ready_file), Some(preview)),
        );
        let mut edit = TextEdit::new("packaging-proof-v2.png");
        edit.focused = true;
        for draft in home.drafts.values_mut() {
            draft.focused = false;
        }
        home.attach.renaming = Some(Renaming { place, id: 1, edit, error: None });
    }
}

/// Composer waiting for an active upload to finish before sending automatically.
pub fn composer_attach_waiting_scene(app: &mut App) {
    let place = Place { channel: channel_id(LAUNCH), thread: None };
    if let Some(home) = &mut app.home {
        home.attach.push_demo(
            place,
            Attachment::demo(
                1,
                "firmware-2.4.0-rc2.bin",
                6_291_456,
                FileKind::Other,
                UploadState::Uploading { sent: 2_831_155, total: 6_291_456 },
                None,
            ),
        );
        if let Some(draft) = home.attach.drafts.get_mut(&place) {
            draft.waiting_to_send = true;
        }
        *home.draft(place) = TextEdit::new("Uploading the candidate build now.");
    }
}

/// External file drag hovering over the main conversation showing the drop target overlay.
pub fn composer_drop_scene(app: &mut App) {
    let place = Place { channel: channel_id(LAUNCH), thread: None };
    app.set_drop_hover(place, true);
}

/// Thread pane open beside its channel with attachments in both a thread reply and the thread composer.
pub fn thread_attachments_scene(app: &mut App) {
    thread_scene(app);
    let place = Place { channel: channel_id(LAUNCH), thread: Some(MessageId(id(3, THREAD))) };
    let reply_file = demo_file(5, "burn-in-curve.csv", 48_120, "text/csv", FileKind::Text, TOMAS);
    let staged_file = demo_file(6, "bench-photo.png", 812_400, "image/png", FileKind::Image, MAYA);
    if let Some(home) = &mut app.home {
        let mut reply = message(82, LAUNCH, TOMAS, 2, "Attached the four-hour burn-in log.");
        reply.thread = place.thread;
        reply.seq = EventSeq(1_001);
        reply.files = vec![reply_file];
        home.store.apply(EventSeq(1_001), rivet_core::Event::MessagePosted { message: reply, mentions: Default::default(), nonce: None });
        let preview = demo_preview_pixels([84, 118, 176], [140, 172, 224]);
        home.attach.push_demo(
            place,
            Attachment::demo(1, "bench-photo.png", 812_400, FileKind::Image, UploadState::Ready(staged_file), Some(preview)),
        );
        home.attach.push_demo(
            place,
            Attachment::demo(
                2,
                "signoff-checklist.pdf",
                420_000,
                FileKind::Pdf,
                UploadState::Uploading { sent: 210_000, total: 420_000 },
                None,
            ),
        );
    }
    app.changed();
}

/// Staged attachments at 150% text size to verify responsive wrapping in small windows.
pub fn composer_attachments_large_text_scene(app: &mut App) {
    composer_attachments_scene(app);
    app.preferences.text_size = 150;
}

/// Staged attachments in compact density using the Forest theme.
pub fn composer_attachments_compact_scene(app: &mut App) {
    composer_attachments_scene(app);
    app.preferences.density = Density::Compact;
    app.preferences.theme = ThemeId::Forest;
}

/// Builds sample pinned messages for `#launch-mk2`, including an attachment, link preview, and
/// forwarded message so the Pins tab exercises every message content shape.
fn demo_pins() -> Vec<Pin> {
    let msgs = launch_messages();
    let files = demo_files();
    let first = msgs.iter().find(|m| m.id == MessageId(id(3, THREAD))).cloned().map(|mut message| {
        message.files = vec![files[0].clone()];
        message.previews = vec![LinkPreview {
            url: "https://foundry.example/mk2/thermal-spec".into(),
            site_name: Some("Foundry Docs".into()),
            title: Some("Mk2 Thermal Sign-off Checklist".into()),
            description: Some("Continuous 4-hour soak limits and enclosure tolerances for Rev 3 boards.".into()),
            image: None,
            image_width: None,
            image_height: None,
        }];
        Pin { channel: channel_id(LAUNCH), message, pinned_by: member_id(MAYA), pinned_at: ago(40) }
    });
    let second = msgs.iter().find(|m| m.id == MessageId(id(3, 4))).cloned().map(|mut message| {
        message.forwarded = Some(Box::new(Forwarded {
            message: MessageId(id(3, 99)),
            channel: channel_id(3),
            author: member_id(YUKI),
            created_at: ago(180),
            text: "Packaging sign-off is locked for Monday's print run.".into(),
            blocks: Vec::new(),
            files: vec![files[1].clone()],
        }));
        Pin { channel: channel_id(LAUNCH), message, pinned_by: member_id(INGRID), pinned_at: ago(95) }
    });
    [first, second].into_iter().flatten().collect()
}

/// Builds sample shared files for `#launch-mk2`.
fn demo_files() -> Vec<File> {
    vec![
        File {
            id: FileId(id(5, 11)),
            name: "mk2-thermal-report-rev3.pdf".into(),
            size: 2_480_128,
            media_type: "application/pdf".into(),
            kind: FileKind::Pdf,
            width: None,
            height: None,
            has_thumbnail: false,
            uploaded_by: member_id(TOMAS),
            created_at: ago(62),
        },
        File {
            id: FileId(id(5, 12)),
            name: "packaging-orange-proof.png".into(),
            size: 1_842_900,
            media_type: "image/png".into(),
            kind: FileKind::Image,
            width: Some(2400),
            height: Some(1600),
            has_thumbnail: true,
            uploaded_by: member_id(YUKI),
            created_at: ago(33),
        },
        File {
            id: FileId(id(5, 13)),
            name: "battery-cold-chamber.csv".into(),
            size: 18_432,
            media_type: "text/csv".into(),
            kind: FileKind::Text,
            width: None,
            height: None,
            has_thumbnail: false,
            uploaded_by: member_id(DEV),
            created_at: ago(51),
        },
        File {
            id: FileId(id(5, 14)),
            name: "enclosure-drop-test.mp4".into(),
            size: 14_680_064,
            media_type: "video/mp4".into(),
            kind: FileKind::Video,
            width: Some(1920),
            height: Some(1080),
            has_thumbnail: true,
            uploaded_by: member_id(LUCA),
            created_at: ago(210),
        },
    ]
}

/// Channel details dialog on the About tab.
pub fn details_about_scene(app: &mut App) {
    app.details.show_demo(channel_id(LAUNCH), details::Tab::About);
}

/// Channel details dialog editing the channel name in place.
pub fn details_about_edit_scene(app: &mut App) {
    app.details.show_demo(channel_id(LAUNCH), details::Tab::About);
    app.details.show_demo_edit(details::AboutField::Name, "Launch Mk2 Final");
}

/// Channel details dialog on the Members tab.
pub fn details_members_scene(app: &mut App) {
    app.details.show_demo(channel_id(LAUNCH), details::Tab::Members);
    app.details.set_demo_members([MAYA, TOMAS, INGRID, DEV, YUKI, SAM, AMARA, LUCA, NOOR].map(member_id).to_vec());
}

/// Channel details Members tab with the "Add people" picker open.
pub fn details_add_members_scene(app: &mut App) {
    app.details.show_demo(channel_id(LAUNCH), details::Tab::Members);
    app.details.set_demo_members([MAYA, TOMAS, INGRID].map(member_id).to_vec());
    app.details.show_demo_add_members(vec![member_id(DEV), member_id(YUKI)]);
}

/// The "Add people" picker when the channel's members can't be loaded.
pub fn details_add_members_failed_scene(app: &mut App) {
    app.details.show_demo(channel_id(LAUNCH), details::Tab::Members);
    app.details.members.error = Some("Can't reach the server. Check your connection.".into());
    app.details.show_demo_add_members(Vec::new());
}

/// Channel details dialog on the Pins tab.
pub fn details_pins_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        home.store.set_pins(channel_id(LAUNCH), pins::ListOutput { pins: demo_pins(), seq: EventSeq(1_000) });
    }
    app.details.show_demo(channel_id(LAUNCH), details::Tab::Pins);
}

/// Channel details dialog on the Files tab.
pub fn details_files_scene(app: &mut App) {
    app.details.show_demo(channel_id(LAUNCH), details::Tab::Files);
    app.details.set_demo_files(demo_files());
}

/// Channel details dialog on the Settings tab.
pub fn details_settings_scene(app: &mut App) {
    app.details.show_demo(channel_id(LAUNCH), details::Tab::Settings);
}

/// Create-channel dialog showing live name rules and Public/Private explanations.
pub fn create_filled_scene(app: &mut App) {
    app.browser.show_create();
    app.browser.fill_create("Design Crit", "Weekly hardware and packaging reviews.", true);
}

/// Follow-up "Add people" dialog straight after creating a channel.
pub fn create_add_people_scene(app: &mut App) {
    app.browser.show_add_people(channel_id(3), "design-crit", true, vec![member_id(DEV), member_id(INGRID)]);
}

/// Right-hand profile pane open for Tomás.
pub fn profile_scene(app: &mut App) {
    app.open_profile(member_id(TOMAS));
}

/// Right-hand profile pane open for Tomás while his status pauses his notifications.
pub fn profile_paused_scene(app: &mut App) {
    if let Some(home) = &mut app.home
        && let Some(mut member) = home.store.member(member_id(TOMAS)).cloned()
    {
        if let Some(status) = &mut member.status {
            status.pause_notifications = true;
        }
        let next_seq = EventSeq(home.store.seq().0 + 1);
        home.store.apply(next_seq, Event::MemberUpdated { member });
    }
    app.open_profile(member_id(TOMAS));
}

/// Right-hand profile pane open for a deactivated colleague.
pub fn profile_deactivated_scene(app: &mut App) {
    if let Some(home) = &mut app.home
        && let Some(mut member) = home.store.member(member_id(LUCA)).cloned()
    {
        member.deactivated = true;
        let next_seq = EventSeq(home.store.seq().0 + 1);
        home.store.apply(next_seq, Event::MemberUpdated { member });
    }
    app.open_profile(member_id(LUCA));
}

/// Floating hover card anchored to Tomás's author name in `#launch-mk2`.
pub fn hover_card_scene(app: &mut App) {
    let msg_id = MessageId(id(3, THREAD));
    app.profile.show_hover_card(member_id(TOMAS), profile::HoverAnchor::Key(format!("msg-author-{msg_id}")));
}

/// The reader's own avatar menu open in the toolbar.
pub fn self_menu_scene(app: &mut App) {
    app.profile.self_menu = true;
}

/// The "Set a status" dialog with presets and clear-after options.
pub fn set_status_scene(app: &mut App) {
    let zone = app.status_zone();
    app.profile.scheduled.load = crate::status::ScheduledLoadState::Loaded;
    app.profile.status_dialog = Some(profile::StatusDialog {
        emoji: "calendar".into(),
        text: TextEdit::new("In a meeting"),
        start_dt: crate::ui::when::WhenState::new(crate::status::default_start_datetime(app.now, &zone)),
        clear_after: profile::ClearAfter::OneHour,
        ..profile::StatusDialog::default()
    });
}

/// "Set a status" dialog with the emoji picker open over it, showing every category.
pub fn set_status_emoji_scene(app: &mut App) {
    set_status_scene(app);
    let mut tx = Tx::default();
    app.open_status_emoji_picker(&mut tx);
}

/// "Set a status" dialog with the emoji picker filtered by a search.
pub fn set_status_emoji_search_scene(app: &mut App) {
    set_status_emoji_scene(app);
    let mut query = TextEdit::new("beach");
    query.focused = true;
    *app.reaction_picker_query_mut() = query;
    app.emoji_picker_query_changed();
}

/// Opens the "Edit profile" dialog on Maya's profile and hands it to `change`.
fn edit_profile(app: &mut App, change: impl FnOnce(&mut profile::EditProfileDialog)) {
    let Some(home) = &app.home else { return };
    let mut dialog = profile::EditProfileDialog::new(home.store.me(), &app.zone);
    change(&mut dialog);
    app.profile.edit_dialog = Some(dialog);
}

/// The "Edit profile" dialog pre-filled with Maya's profile details.
pub fn edit_profile_scene(app: &mut App) {
    edit_profile(app, |_| {});
}

/// The "Edit profile" dialog with its time zone picker open on a search.
pub fn edit_profile_zones_scene(app: &mut App) {
    edit_profile(app, |dialog| {
        let current = dialog.time_zone.clone();
        dialog.zone_picker.step(rune_kit::ComboboxEvent::Toggle { current: current.as_deref() });
        *dialog.zone_picker.search_mut() = TextEdit::new("ist");
        dialog.zone_picker.step(rune_kit::ComboboxEvent::Edited);
    });
}

/// The "Edit profile" dialog after a save with no display name and too long a title.
pub fn edit_profile_error_scene(app: &mut App) {
    edit_profile(app, |dialog| {
        dialog.display_name = TextEdit::default();
        dialog.title = TextEdit::new("Product lead ".repeat(20));
        dialog.time_zone = None;
        dialog.tried = true;
    });
}

/// The "Edit profile" dialog asking what to do with unsaved edits.
pub fn edit_profile_discard_scene(app: &mut App) {
    edit_profile(app, |dialog| {
        dialog.title = TextEdit::new("Head of product");
        dialog.confirm_discard = true;
    });
}

/// The "Edit profile" dialog at 150% text size, where the preview has no room in a small window.
pub fn edit_profile_large_text_scene(app: &mut App) {
    edit_profile_scene(app);
    app.preferences.text_size = 150;
}

/// Channel details dialog at 150% text size for verifying large-text layout in small windows.
pub fn details_large_text_scene(app: &mut App) {
    details_about_scene(app);
    app.preferences.text_size = 150;
}

/// Profile pane at 150% text size for verifying large-text layout in small windows.
pub fn profile_large_text_scene(app: &mut App) {
    profile_scene(app);
    app.preferences.text_size = 150;
}

/// Builds sample message and file hits for demo search scenes.
fn sample_search_data() -> (Vec<MessageHit>, Vec<FileHit>, Vec<QuickChannel>, Vec<Member>) {
    let launch_ch = channels().into_iter().find(|e| e.channel.id == channel_id(LAUNCH)).map(|e| e.channel).expect("launch channel");
    let firmware_ch = channels().into_iter().find(|e| e.channel.id == channel_id(FIRMWARE)).map(|e| e.channel).expect("firmware channel");
    let msgs = launch_messages();
    let thermal_msg = msgs.iter().find(|m| m.id == MessageId(id(3, THREAD))).cloned().expect("thermal message");
    let firmware_msg = msgs.iter().find(|m| m.id == MessageId(id(3, 6))).cloned().expect("firmware message");
    let proofs_msg = msgs.iter().find(|m| m.id == MessageId(id(3, 8))).cloned().expect("proofs message");

    let message_hits = vec![
        MessageHit {
            message: thermal_msg,
            channel: launch_ch.clone(),
            excerpt: Excerpt {
                text: "Thermal results are in. With the new pad the regulator stays at 61 °C under full load, down from 78.".into(),
                highlights: vec![Highlight { start: 0, end: 7 }],
            },
        },
        MessageHit {
            message: firmware_msg,
            channel: launch_ch.clone(),
            excerpt: Excerpt {
                text:
                    "Firmware side is ready too. 2.4.0-rc2 is on the bench units, notes are in #firmware. Battery gauge drifts when cold."
                        .into(),
                highlights: vec![Highlight { start: 0, end: 8 }, Highlight { start: 75, end: 83 }],
            },
        },
        MessageHit {
            message: proofs_msg,
            channel: launch_ch.clone(),
            excerpt: Excerpt {
                text: "Packaging proofs arrived and the orange is right this time. Photos here: proof photos".into(),
                highlights: vec![Highlight { start: 10, end: 16 }],
            },
        },
    ];

    let mut file1 = demo_file(11, "mk2-thermal-report.pdf", 482_304, "application/pdf", FileKind::Pdf, TOMAS);
    file1.created_at = ago(62);
    let mut file2 = demo_file(12, "firmware-2.4.0-rc2-notes.md", 18_420, "text/markdown", FileKind::Text, DEV);
    file2.created_at = ago(50);
    let file_hits = vec![
        FileHit {
            file: file1,
            channel: launch_ch.clone(),
            message: MessageId(id(3, THREAD)),
            thread: None,
            seq: Some(EventSeq(900 + THREAD as i64)),
            excerpt: Excerpt { text: "mk2-thermal-report.pdf".into(), highlights: vec![Highlight { start: 4, end: 11 }] },
        },
        FileHit {
            file: file2,
            channel: firmware_ch.clone(),
            message: MessageId(id(3, 6)),
            thread: None,
            seq: Some(EventSeq(906)),
            excerpt: Excerpt { text: "firmware-2.4.0-rc2-notes.md".into(), highlights: vec![Highlight { start: 0, end: 8 }] },
        },
    ];

    let quick_channels = vec![
        QuickChannel { channel: launch_ch, joined: true },
        QuickChannel { channel: firmware_ch, joined: true },
        QuickChannel {
            channel: channel(10, ChannelKind::Public, "book-club", ("", "One book a month, no homework."), Standing::Read).channel,
            joined: false,
        },
    ];
    let quick_members: Vec<Member> = members().into_iter().filter(|m| m.id == member_id(TOMAS) || m.id == member_id(DEV)).collect();
    (message_hits, file_hits, quick_channels, quick_members)
}

/// Quick switcher opened with unread and recent conversations from the store.
pub fn quick_switcher_scene(app: &mut App) {
    app.quick_switcher.open = true;
    app.quick_switcher.query = TextEdit::default();
    app.quick_switcher.selected = Some(QuickItemId::Channel(channel_id(4)));
}

/// Quick switcher while typing, showing store matches joined by server channels, files, and the
/// trailing "Search messages" row.
pub fn quick_switcher_typing_scene(app: &mut App) {
    let (_, files, chans, _) = sample_search_data();
    app.quick_switcher.open = true;
    app.quick_switcher.query = TextEdit::new("mk2");
    app.quick_switcher.selected = Some(QuickItemId::Channel(channel_id(LAUNCH)));
    app.quick_switcher.server_channels = vec![chans[2].clone()];
    app.quick_switcher.server_files = vec![files[0].clone()];
}

/// Message search open with empty query, showing saved recent searches and filter tips.
pub fn search_recent_scene(app: &mut App) {
    app.record_recent_search("in:#launch-mk2 thermal");
    app.record_recent_search("from:@Tomás has:file");
    app.record_recent_search("battery gauge is:thread");
    app.search.mode = Some(SearchViewMode::Page);
    app.search.query = TextEdit::default();
}

/// Message search full results page with active filter chips, tabs with counts, and highlighted hits.
pub fn search_results_scene(app: &mut App) {
    let (messages, files, chans, people) = sample_search_data();
    app.search.mode = Some(SearchViewMode::Page);
    app.search.tab = SearchTab::Messages;
    app.search.query = TextEdit::new("in:#launch-mk2 from:@Tomás has:link thermal");
    app.search.submitted_query = app.search.query.text.clone();
    app.search.messages.hits = messages;
    app.search.messages.next = Some("cursor-2".into());
    app.search.files.hits = files;
    app.search.server_channels = chans;
    app.search.server_members = people;
    app.search.selected = Some(0);
}

/// Message search docked beside `#launch-mk2` after opening a hit in place with highlight.
pub fn search_docked_scene(app: &mut App) {
    search_results_scene(app);
    app.search.mode = Some(SearchViewMode::Docked);
    app.search.messages.next = None;
    let target = MessageId(id(3, 8));
    app.search.active_message = Some(target);
    app.search.selected = Some(2);
    let until = app.now.saturating_add(JUMP_HIGHLIGHT_DURATION).unwrap_or(Timestamp::MAX);
    if let Some(home) = &mut app.home {
        home.transcript.highlight_message(target, until);
    }
}

/// Message search on the Files tab with highlighted filenames.
pub fn search_files_scene(app: &mut App) {
    search_results_scene(app);
    app.search.tab = SearchTab::Files;
}

/// Message search showing a helpful empty state with a "Clear filters" action.
pub fn search_empty_scene(app: &mut App) {
    app.search.mode = Some(SearchViewMode::Page);
    app.search.tab = SearchTab::Messages;
    app.search.query = TextEdit::new("in:#launch-mk2 has:file quantum-flux");
    app.search.submitted_query = app.search.query.text.clone();
}

/// Message search showing an in-place error with a "Try again" button.
pub fn search_error_scene(app: &mut App) {
    app.search.mode = Some(SearchViewMode::Page);
    app.search.tab = SearchTab::Messages;
    app.search.query = TextEdit::new("thermal");
    app.search.submitted_query = "thermal".into();
    app.search.messages.error = Some("The server can't be reached. Check your connection and try again.".into());
}

/// Message search results at 150% text size for verifying narrow and large-text layout.
pub fn search_large_text_scene(app: &mut App) {
    search_results_scene(app);
    app.preferences.text_size = 150;
}

/// Read-only preview of an unjoined public channel before joining.
pub fn channel_preview_scene(app: &mut App) {
    let preview = channel(
        10,
        ChannelKind::Public,
        "book-club",
        ("Monthly read: The Design of Everyday Things", "One book a month, no homework."),
        Standing::Read,
    )
    .channel;
    let preview_msgs = vec![
        message(90, 10, YUKI, 180, "Chapters 1–3 discussion is on Thursday at 4 PM."),
        message(91, 10, INGRID, 120, "Loved the section on affordances and signifiers — bringing coffee."),
    ];
    if let Some(home) = &mut app.home {
        let req = History { channel: preview.id, thread: None, from: Anchor::Latest, limit: MAX_PAGE };
        home.store.add_page(
            req,
            HistoryOutput { messages: preview_msgs, more_before: false, more_after: false, seq: EventSeq(1_000), expansions: Vec::new() },
        );
    }
    app.preview_channel(preview);
}

/// People directory showing roles, titles, active statuses, and local times.
pub fn people_directory_scene(app: &mut App) {
    app.directory.open = true;
}

/// People directory in compact density using the Forest theme.
pub fn people_directory_compact_scene(app: &mut App) {
    app.directory.open = true;
    app.preferences.density = Density::Compact;
    app.preferences.theme = ThemeId::Forest;
}

/// Mention suggestions matching both a person (`Dev`) and an enabled group (`@design`).
pub fn suggest_mention_groups_scene(app: &mut App) {
    let place = Place { channel: channel_id(LAUNCH), thread: None };
    if let Some(home) = &mut app.home {
        let mut edit = TextEdit::new("Looping in @de");
        edit.focused = true;
        home.drafts.insert(place, edit);
    }
}

/// Floating group card opened from a `@design` mention, showing members and current membership.
pub fn group_card_scene(app: &mut App) {
    group_mention_scene(app);
    if let Some(home) = &mut app.home {
        home.groups.show_card_demo(design_group().id, vec![member_id(MAYA), member_id(YUKI), member_id(NOOR)]);
    }
}

/// Floating group card for a disabled user group, showing its disabled state and non-membership.
pub fn group_card_disabled_scene(app: &mut App) {
    group_mention_scene(app);
    if let Some(home) = &mut app.home {
        home.groups.show_card_demo(legacy_group().id, vec![member_id(SAM), member_id(INGRID)]);
    }
}

/// Workspace user groups dialog listing active groups and disabled groups apart.
pub fn groups_list_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        home.groups.show_list_demo("");
    }
}

/// Workspace user groups dialog when no groups exist yet.
pub fn groups_empty_scene(app: &mut App) {
    let workspace = Workspace {
        id: WorkspaceId(id(0, 1)),
        org_id: OrgId(id(0, 2)),
        name: "Northwind".into(),
        slug: "northwind".into(),
        icon_file: None,
        settings: WorkspaceSettings::default(),
        created_at: ago(60 * 24 * 90),
    };
    let boot = BootOutput {
        workspace,
        me: member_id(MAYA),
        away: false,
        members: members(),
        channels: channels(),
        groups: Vec::new(),
        unread_threads: 0,
        followed_threads: Vec::new(),
        unread_activity: 0,
        activity_last_read: EventSeq::ZERO,
        sections: demo_sections(),
        max_file_bytes: Some(rivet_core::file::DEFAULT_MAX_FILE_BYTES),
        emoji: Vec::new(),
        notifications: rivet_core::notify::Preferences::default(),
        seq: EventSeq(1_000),
    };
    if let Ok(store) = Store::new(boot) {
        app.show(store);
        if let Some(home) = &mut app.home {
            home.connection = Connection::Online;
            home.groups.show_list_demo("");
        }
    }
}

/// Create user group form showing an inline server error beneath the taken handle field.
pub fn groups_form_error_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        home.groups.show_form_demo(
            None,
            "Design Systems",
            "design",
            "Shared components and typography",
            vec![channel_id(LAUNCH), channel_id(3)],
            Some("There's already a group called @design."),
        );
    }
}

/// Group members editor with a new member checked and the default-channel auto-join notice visible.
pub fn groups_members_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        let initial = vec![member_id(MAYA), member_id(YUKI), member_id(NOOR)];
        let chosen = vec![member_id(MAYA), member_id(YUKI), member_id(NOOR), member_id(TOMAS)];
        home.groups.show_members_demo(design_group().id, initial, chosen);
    }
}

/// User groups list as a regular member who is not allowed to manage groups.
pub fn groups_readonly_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        let mut me = home.store.me().clone();
        me.role = Role::Member;
        home.store.apply(EventSeq(1_001), Event::MemberUpdated { member: me });
        home.groups.show_list_demo("");
    }
}

/// Builds a demo external [`LinkPreview`] with optional server image path and dimensions.
fn demo_link_preview(
    url: &str,
    site_name: Option<&str>,
    title: Option<&str>,
    description: Option<&str>,
    image: Option<&str>,
) -> LinkPreview {
    LinkPreview {
        url: url.into(),
        site_name: site_name.map(str::to_owned),
        title: title.map(str::to_owned),
        description: description.map(str::to_owned),
        image: image.map(str::to_owned),
        image_width: image.map(|_| 1200),
        image_height: image.map(|_| 630),
    }
}

/// Page preview with a loaded picture under a message.
pub fn link_preview_scene(app: &mut App) {
    let image_path = "/links/images/0197a5f0-0000-7000-8000-000000000901";
    if let Some(home) = &mut app.home {
        home.link_previews.seed_ready(image_path, demo_card_image(DemoImage::WarmHorizon));
        let mut msg =
            message(90, LAUNCH, MAYA, 2, "The thermal enclosure write-up is live: https://hardware.example.com/mk2/thermal-guide");
        msg.seq = EventSeq(1_010);
        msg.previews = vec![demo_link_preview(
            "https://hardware.example.com/mk2/thermal-guide",
            Some("Northstar Hardware Journal"),
            Some("Designing passive heat spreaders for compact sealed enclosures"),
            Some(
                "Bench notes from our 40 °C soak tests, pad thickness trade-offs, and how a 1.5 mm copper bridge shaved nine degrees off the regulator.",
            ),
            Some(image_path),
        )];
        home.store.apply(EventSeq(1_010), Event::MessagePosted { message: msg, mentions: Mentions::default(), nonce: None });
    }
    app.changed();
}

/// Page preview without a picture under a message.
pub fn link_preview_no_image_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        let mut msg = message(91, LAUNCH, TOMAS, 2, "Full checklist is published here: https://specs.example.com/rev3/fcc-precheck");
        msg.seq = EventSeq(1_011);
        msg.previews = vec![demo_link_preview(
            "https://specs.example.com/rev3/fcc-precheck",
            Some("Compliance Docs"),
            Some("Pre-certification EMC and radiated emissions checklist"),
            Some("Required shielding measurements, cable ferrite placement, and lab sign-off criteria before the final chamber run."),
            None,
        )];
        home.store.apply(EventSeq(1_011), Event::MessagePosted { message: msg, mentions: Mentions::default(), nonce: None });
    }
    app.changed();
}

/// Several link preview cards stacked under one message, mixing pictured and text-only links.
pub fn link_previews_stacked_scene(app: &mut App) {
    let image_two = "/links/images/0197a5f0-0000-7000-8000-000000000903";
    if let Some(home) = &mut app.home {
        home.link_previews.seed_ready(image_two, demo_card_image(DemoImage::CoastalChart));
        let mut msg = message(
            92,
            LAUNCH,
            MAYA,
            2,
            "Three references for tomorrow's launch review:\nhttps://specs.example.com/rev3/fcc-precheck\nhttps://notes.example.com/battery-curve\nhttps://hardware.example.com/mk2/bom-freeze",
        );
        msg.seq = EventSeq(1_012);
        msg.previews = vec![
            demo_link_preview(
                "https://specs.example.com/rev3/fcc-precheck",
                Some("Compliance Docs"),
                Some("Pre-certification EMC checklist"),
                Some("Required shielding measurements and lab sign-off criteria before chamber testing."),
                None,
            ),
            demo_link_preview(
                "https://notes.example.com/battery-curve",
                Some("Field Telemetry"),
                Some("Cold-weather discharge curves across firmware 2.3 and 2.4"),
                Some("Comparing cell voltage sag at -10 °C under continuous radio transmission."),
                Some(image_two),
            ),
            demo_link_preview(
                "https://hardware.example.com/mk2/bom-freeze",
                Some("Northstar Hardware Journal"),
                Some("Revision 3 bill of materials sign-off"),
                Some("Approved second-source regulators and enclosure fasteners for the pilot build."),
                None,
            ),
        ];
        home.store.apply(EventSeq(1_012), Event::MessagePosted { message: msg, mentions: Mentions::default(), nonce: None });
    }
    app.changed();
}

/// Page preview whose image is still loading, keeping vertical space reserved.
pub fn link_preview_loading_scene(app: &mut App) {
    let image_path = "/links/images/0197a5f0-0000-7000-8000-000000000904";
    if let Some(home) = &mut app.home {
        home.link_previews.seed_loading(image_path);
        let mut msg = message(93, LAUNCH, MAYA, 2, "Fresh photos from the pilot line: https://factory.example.com/runs/pilot-04");
        msg.seq = EventSeq(1_013);
        msg.previews = vec![demo_link_preview(
            "https://factory.example.com/runs/pilot-04",
            Some("Assembly Log"),
            Some("Pilot run #4 fixture calibration and optical inspection"),
            Some("First twenty enclosures passed seam tolerance checks with zero cosmetic rejects."),
            Some(image_path),
        )];
        home.store.apply(EventSeq(1_013), Event::MessagePosted { message: msg, mentions: Mentions::default(), nonce: None });
    }
    app.changed();
}

/// Page preview whose image failed to load, showing the calm text-only card without an error box.
pub fn link_preview_failed_scene(app: &mut App) {
    let image_path = "/links/images/0197a5f0-0000-7000-8000-000000000905";
    if let Some(home) = &mut app.home {
        home.link_previews.seed_failed(image_path);
        let mut msg = message(94, LAUNCH, MAYA, 2, "Release summary is up: https://status.example.com/releases/2-4");
        msg.seq = EventSeq(1_014);
        msg.previews = vec![demo_link_preview(
            "https://status.example.com/releases/2-4",
            Some("Release Notes"),
            Some("Firmware 2.4.0-rc2 changelog and rollout schedule"),
            Some("Includes lower standby draw, faster wake-from-sleep handshake, and updated calibration tables."),
            Some(image_path),
        )];
        home.store.apply(EventSeq(1_014), Event::MessagePosted { message: msg, mentions: Mentions::default(), nonce: None });
    }
    app.changed();
}

/// Same-workspace message expansion card under a message quoting an earlier message.
pub fn link_expansion_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        let workspace = home.store.workspace().id;
        let target_channel = channel_id(FIRMWARE);
        let target_msg = MessageId(id(3, 500));
        let link = MessageLink { workspace, channel: target_channel, message: target_msg, thread: None, seq: Some(EventSeq(400)) };
        let url = link.to_url_string();
        let mut msg = message(95, LAUNCH, MAYA, 2, &format!("Here is the exact firmware sign-off from earlier: {url}"));
        msg.seq = EventSeq(1_015);
        let source_id = msg.id;
        home.store.apply(EventSeq(1_015), Event::MessagePosted { message: msg, mentions: Mentions::default(), nonce: None });
        home.store.set_expansions(
            source_id,
            vec![MessageExpansion {
                source: source_id,
                url,
                message: target_msg,
                channel: target_channel,
                channel_name: "firmware".into(),
                author: member_id(TOMAS),
                created_at: ago(48),
                text: "Cut `2.4.0-rc2` with the corrected regulator table. Four-hour soak stayed below 62 °C across all five test units."
                    .into(),
            }],
        );
    }
    app.changed();
}

/// Composer emoji picker open above the composer, showing categories, recent, custom, and preview.
pub fn emoji_picker_scene(app: &mut App) {
    let place = Place { channel: channel_id(LAUNCH), thread: None };
    let mut tx = Tx::default();
    app.open_composer_emoji_picker(ComposerTarget::Place(place), "insert-emoji".to_owned(), &mut tx);
}

/// Emoji picker filtered by search query showing custom and built-in matches.
pub fn emoji_picker_search_scene(app: &mut App) {
    emoji_picker_scene(app);
    let mut query = TextEdit::new("parrot");
    query.focused = true;
    *app.reaction_picker_query_mut() = query;
    app.emoji_picker_query_changed();
}

/// Emoji picker scrolled to the Custom category with the skin-tone chooser expanded.
pub fn emoji_picker_skin_tones_scene(app: &mut App) {
    emoji_picker_scene(app);
    let mut tx = Tx::default();
    app.emoji_picker_jump_category(Category::Custom, &mut tx);
    app.emoji_picker_toggle_skin_tone();
}

/// Channel showcasing inline custom emoji, jumbo custom emoji, custom reactions, member status
/// emoji, and `:removed_emoji:` fallback text.
pub fn custom_emoji_messages_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        // Give Tomás an active custom emoji status so status rendering shows in the transcript.
        if let Some(mut tomas) = home.store.member(member_id(TOMAS)).cloned() {
            tomas.status =
                Some(Status { emoji: "ship_it".into(), text: "Testing Mk II units".into(), until: None, pause_notifications: false });
            home.store.apply(EventSeq(1_001), Event::MemberUpdated { member: tomas });
        }
        let mut inline_msg =
            message(90, LAUNCH, TOMAS, 2, "Bench build passed :northwind: :polly: — ready to tag release! (Old icon: :removed_emoji:)");
        inline_msg.seq = EventSeq(1_002);
        inline_msg.reactions =
            vec![reaction("party_parrot", &[MAYA, YUKI, DEV]), reaction("ship_it", &[TOMAS, NOOR]), reaction("celebrate", &[MAYA])];
        let mut jumbo_msg = message(91, LAUNCH, YUKI, 1, ":party_parrot: :northwind: :tada:");
        jumbo_msg.seq = EventSeq(1_003);
        home.store.apply(EventSeq(1_002), Event::MessagePosted { message: inline_msg, mentions: Mentions::default(), nonce: None });
        home.store.apply(EventSeq(1_003), Event::MessagePosted { message: jumbo_msg, mentions: Mentions::default(), nonce: None });
    }
    app.changed();
}

/// Returns a demo timestamp `minutes` after [`now`].
fn in_future(minutes: i64) -> Timestamp {
    now().saturating_add(SignedDuration::from_mins(minutes)).unwrap_or(Timestamp::MAX)
}

/// Populates sample saved items, reminders, scheduled messages, and synced drafts for Later scenes.
fn seed_later_items(app: &mut App) {
    let launch_msgs = launch_messages();
    let general_msgs = general_messages();
    let Some(home) = &mut app.home else { return };

    if let (Some(m9), Some(m5)) = (
        launch_msgs.iter().find(|m| m.id == MessageId(id(3, 9))).cloned(),
        launch_msgs.iter().find(|m| m.id == MessageId(id(3, THREAD))).cloned(),
    ) {
        home.store.add_saved_page(saved::ListOutput {
            items: vec![
                SavedItem {
                    message: m9,
                    state: CoreSavedState::InProgress,
                    due_at: Some(in_future(90)),
                    saved_at: ago(10),
                    updated_at: ago(5),
                },
                SavedItem { message: m5, state: CoreSavedState::InProgress, due_at: None, saved_at: ago(45), updated_at: ago(45) },
            ],
            next: None,
            seq: EventSeq(1_001),
        });
    }
    if let Some(m30) = general_msgs.first().cloned() {
        home.store.add_saved_page(saved::ListOutput {
            items: vec![SavedItem {
                message: m30,
                state: CoreSavedState::Completed,
                due_at: None,
                saved_at: ago(200),
                updated_at: ago(60),
            }],
            next: None,
            seq: EventSeq(1_001),
        });
    }

    home.store.set_reminders(reminders::ListOutput {
        reminders: vec![
            Reminder {
                id: ReminderId(id(7, 1)),
                text: "Sign off on Mk II launch headline before press embargo".into(),
                channel: Some(channel_id(LAUNCH)),
                message: Some(MessageId(id(3, 9))),
                due_at: ago(5),
                fired_at: Some(ago(5)),
                completed_at: None,
                created_at: ago(90),
                updated_at: ago(5),
            },
            Reminder {
                id: ReminderId(id(7, 2)),
                text: "Send updated shipping schedule to warehouse team".into(),
                channel: None,
                message: None,
                due_at: in_future(120),
                fired_at: None,
                completed_at: None,
                created_at: ago(30),
                updated_at: ago(30),
            },
            Reminder {
                id: ReminderId(id(7, 3)),
                text: String::new(),
                channel: Some(channel_id(LAUNCH)),
                message: Some(MessageId(id(3, 8))),
                due_at: in_future(60 * 22),
                fired_at: None,
                completed_at: None,
                created_at: ago(15),
                updated_at: ago(15),
            },
        ],
        seq: EventSeq(1_001),
    });

    home.store.set_scheduled(
        None,
        scheduled::ListOutput {
            messages: vec![
                ScheduledMessage {
                    id: ScheduledMessageId(id(8, 1)),
                    channel: channel_id(LAUNCH),
                    thread: None,
                    broadcast: false,
                    text: "Good morning team! Board lock is confirmed — moving to pre-production checklist.".into(),
                    files: vec![FileId(id(6, 1))],
                    send_at: in_future(60 * 22),
                    status: ScheduledStatus::Pending,
                    failure_reason: None,
                    message: None,
                    created_at: ago(20),
                    updated_at: ago(20),
                },
                ScheduledMessage {
                    id: ScheduledMessageId(id(8, 2)),
                    channel: channel_id(LAUNCH),
                    thread: Some(MessageId(id(3, THREAD))),
                    broadcast: true,
                    text: "Sharing the final burn-in sign-off with the whole channel.".into(),
                    files: Vec::new(),
                    send_at: in_future(60 * 26),
                    status: ScheduledStatus::Pending,
                    failure_reason: None,
                    message: None,
                    created_at: ago(15),
                    updated_at: ago(15),
                },
                ScheduledMessage {
                    id: ScheduledMessageId(id(8, 3)),
                    channel: channel_id(GENERAL),
                    thread: None,
                    broadcast: false,
                    text: "Reminder: second floor desk plans close at 5 PM.".into(),
                    files: Vec::new(),
                    send_at: ago(10),
                    status: ScheduledStatus::Failed,
                    failure_reason: Some("The channel was archived before this message could be sent.".into()),
                    message: None,
                    created_at: ago(120),
                    updated_at: ago(10),
                },
            ],
            seq: EventSeq(1_001),
        },
    );

    home.store.set_drafts(drafts::ListOutput {
        drafts: vec![
            Draft {
                channel: channel_id(GENERAL),
                thread: None,
                text: "Quick note about Friday's lab hours — keys are with Ingrid.".into(),
                version: EventSeq(1_001),
                updated_at: ago(8),
            },
            Draft {
                channel: channel_id(LAUNCH),
                thread: Some(MessageId(id(3, THREAD))),
                text: "Thanks Tomás, let's also capture a 40 °C curve on rev 3.".into(),
                version: EventSeq(1_001),
                updated_at: ago(2),
            },
        ],
        seq: EventSeq(1_001),
    });
    home.drafts
        .insert(Place { channel: channel_id(20), thread: None }, TextEdit::new("Free at 11:30 if you want to look at the board together."));
}

/// Channel transcript displaying forwarded messages from both an accessible and an inaccessible channel.
pub fn forwarded_message_scene(app: &mut App) {
    let report = demo_file(10, "thermal-summary.pdf", 2_450_000, "application/pdf", FileKind::Pdf, TOMAS);
    if let Some(home) = &mut app.home {
        let mut msg1 = message(91, LAUNCH, INGRID, 2, "Sharing Tomás's thermal numbers for the launch checklist.");
        msg1.seq = EventSeq(1_001);
        msg1.forwarded = Some(Box::new(Forwarded {
            message: MessageId(id(3, THREAD)),
            channel: channel_id(LAUNCH),
            author: member_id(TOMAS),
            created_at: ago(64),
            text: "Thermal results are in. With the new pad the regulator stays at *61 °C* under full load, down from 78.".into(),
            blocks: Vec::new(),
            files: vec![report],
        }));

        let mut msg2 = message(92, LAUNCH, AMARA, 1, "Supplier confirmed the air-freight slot:");
        msg2.seq = EventSeq(1_002);
        msg2.forwarded = Some(Box::new(Forwarded {
            message: MessageId(id(3, 99)),
            channel: channel_id(99),
            author: member_id(LUCA),
            created_at: ago(180),
            text: "Customs paperwork cleared; pallet arrives at the warehouse Tuesday at 8 AM.".into(),
            blocks: Vec::new(),
            files: Vec::new(),
        }));

        home.store.apply(EventSeq(1_001), Event::MessagePosted { message: msg1, mentions: Mentions::default(), nonce: None });
        home.store.apply(EventSeq(1_002), Event::MessagePosted { message: msg2, mentions: Mentions::default(), nonce: None });
    }
    app.changed();
}

/// Custom emoji management dialog showing searchable list, attribution, aliases, and controls.
pub fn emoji_manager_scene(app: &mut App) {
    let mut tx = Tx::default();
    app.open_emoji_manager(&mut tx);
}

/// Custom emoji management dialog open on the "Add custom emoji" form with a staged image preview.
pub fn emoji_manager_add_scene(app: &mut App) {
    emoji_manager_scene(app);
    let preview = demo_badge_pixels([184, 78, 36], [255, 244, 232], [136, 52, 20]);
    if let Some(home) = &mut app.home {
        home.emoji_manager.mode = ManagerMode::AddImage(Box::new(AddImageForm {
            form_id: 1,
            inspect_id: 0,
            staged: Some(StagedEmojiImage {
                file_name: "launch_badge.png".into(),
                size: 14_280,
                source: rivet_client::upload::UploadSource::Bytes(std::sync::Arc::from(&[][..])),
                preview: Some(preview),
            }),
            name: TextEdit::new("launch_badge"),
            drop_hover: false,
            checking: false,
            busy_label: None,
            upload_id: None,
            error: None,
        }));
    }
}

/// Custom emoji management dialog open on the "Add emoji alias" form with a live target preview.
pub fn emoji_manager_alias_scene(app: &mut App) {
    emoji_manager_scene(app);
    let mut tx = Tx::default();
    app.emoji_manager_start_add_alias(Some("party_parrot".into()), &mut tx);
    *app.emoji_alias_name_mut() = TextEdit::new("disco");
}

/// Custom emoji management dialog in a workspace with no custom emoji yet.
pub fn emoji_manager_empty_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        let existing: Vec<(EmojiId, String)> = home.store.custom_emojis().map(|e| (e.id, e.name.clone())).collect();
        let mut seq = home.store.seq().0;
        for (id, name) in existing {
            seq += 1;
            home.store.apply(EventSeq(seq), Event::EmojiRemoved { emoji: id, name });
        }
    }
    emoji_manager_scene(app);
}

/// Custom emoji management dialog viewed by a regular member when only admins may add emoji.
pub fn emoji_manager_readonly_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        let mut ws = home.store.workspace().clone();
        ws.settings.add_emoji = WhoCan::Admins;
        let seq1 = EventSeq(home.store.seq().0 + 1);
        home.store.apply(seq1, Event::WorkspaceUpdated { workspace: ws });
        let mut me = home.store.me().clone();
        me.role = Role::Member;
        let seq2 = EventSeq(home.store.seq().0 + 1);
        home.store.apply(seq2, Event::MemberUpdated { member: me });
    }
    emoji_manager_scene(app);
}

/// Preferences open to the Notifications section with sample keywords.
pub fn preferences_notifications_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        home.store.begin_notifications_keywords(vec!["deploy".into(), "thermal".into(), "on-call".into()]);
    }
    app.open_preferences(PrefSection::Notifications);
}

/// Preferences > Notifications while paused with an active daily schedule.
pub fn preferences_notifications_paused_scene(app: &mut App) {
    let now = app.now;
    let until = now.saturating_add(jiff::SignedDuration::from_hours(1)).unwrap_or(now);
    let schedule = rivet_core::member::DndSchedule {
        start: jiff::civil::time(22, 0, 0, 0),
        end: jiff::civil::time(8, 0, 0, 0),
        days: vec![
            rivet_core::member::Weekday::Mon,
            rivet_core::member::Weekday::Tue,
            rivet_core::member::Weekday::Wed,
            rivet_core::member::Weekday::Thu,
            rivet_core::member::Weekday::Fri,
        ],
    };
    if let Some(home) = &mut app.home {
        let me = home.store.me().id;
        home.store.begin_notifications_keywords(vec!["deploy".into(), "thermal".into()]);
        home.store.begin_member_update(
            me,
            rivet_client::store::MemberPatch {
                time_zone: Some(Some("America/Chicago".into())),
                paused_until: Some(Some(until)),
                dnd_schedule: Some(Some(schedule)),
                ..rivet_client::store::MemberPatch::default()
            },
        );
    }
    app.open_preferences(PrefSection::Notifications);
}

/// Preferences > Notifications when no desktop notification service answered.
pub fn preferences_notifications_unavailable_scene(app: &mut App) {
    app.set_notifier(Box::new(crate::notifier::NullNotifier::with_availability(crate::notifier::Availability::Unavailable)));
    app.open_preferences(PrefSection::Notifications);
}

/// Preferences > Notifications paused with schedule at 150% text size.
pub fn preferences_notifications_large_text_scene(app: &mut App) {
    preferences_notifications_paused_scene(app);
    app.preferences.text_size = 150;
}

/// Workspace view with notifications paused, showing the sidebar's paused indicator.
pub fn sidebar_paused_scene(app: &mut App) {
    let until = app.now.saturating_add(jiff::SignedDuration::from_hours(1)).unwrap_or(app.now);
    if let Some(home) = &mut app.home {
        let me = home.store.me().id;
        home.store.begin_member_update(
            me,
            rivet_client::store::MemberPatch { paused_until: Some(Some(until)), ..rivet_client::store::MemberPatch::default() },
        );
    }
}

/// Channel context menu on `#firmware` with the Notifications submenu expanded.
pub fn sidebar_channel_notifications_scene(app: &mut App) {
    let firmware = channel_id(FIRMWARE);
    if let Some(home) = &mut app.home {
        home.sidebar.menu = Some(SidebarMenu {
            target: MenuTarget::Channel(firmware),
            at: Some((210.0, 240.0)),
            anchor: None,
            submenu: Some(crate::sidebar::SidebarSubmenu::Notifications),
        });
    }
}

/// Builds sample upcoming scheduled statuses for Maya (in `Europe/London`).
fn demo_scheduled_statuses() -> Vec<rivet_core::member::ScheduledStatus> {
    let london = TimeZone::get("Europe/London").unwrap_or(TimeZone::UTC);
    let at = |y: i16, m: i8, d: i8, h: i8, min: i8| london.to_timestamp(jiff::civil::date(y, m, d).at(h, min, 0, 0)).unwrap_or(now());
    vec![
        rivet_core::member::ScheduledStatus {
            id: rivet_core::ScheduledStatusId(id(6, 1)),
            emoji: "headphones".into(),
            text: "Deep focus on Mk II review".into(),
            starts_at: at(2026, 6, 10, 14, 0),
            ends_at: Some(at(2026, 6, 10, 16, 30)),
            pause_notifications: true,
            created_at: ago(30),
            updated_at: ago(30),
        },
        rivet_core::member::ScheduledStatus {
            id: rivet_core::ScheduledStatusId(id(6, 2)),
            emoji: "airplane".into(),
            text: "Travelling to Oslo".into(),
            starts_at: at(2026, 6, 11, 8, 30),
            ends_at: Some(at(2026, 6, 11, 13, 0)),
            pause_notifications: true,
            created_at: ago(25),
            updated_at: ago(25),
        },
        rivet_core::member::ScheduledStatus {
            id: rivet_core::ScheduledStatusId(id(6, 3)),
            emoji: "palm_tree".into(),
            text: "Summer holiday".into(),
            starts_at: at(2026, 6, 15, 9, 0),
            ends_at: None,
            pause_notifications: false,
            created_at: ago(20),
            updated_at: ago(20),
        },
    ]
}

/// Forward message dialog open with a selected destination, optional note, and message preview.
pub fn forward_dialog_scene(app: &mut App) {
    let source_msg = launch_messages().into_iter().find(|m| m.id == MessageId(id(3, THREAD)));
    if let (Some(home), Some(msg)) = (&mut app.home, source_msg) {
        home.later.forward = Some(ForwardDialog {
            id: 1,
            source: ForwardSource::from_message(&msg),
            query: TextEdit::default(),
            target: Some(ForwardTarget::Channel(channel_id(GENERAL))),
            note: TextEdit::new("FYI for tomorrow's all-hands — thermal tests passed."),
            busy: false,
            error: None,
        });
    }
}

/// Message context menu open with the "Remind me about this" submenu expanded.
pub fn remind_submenu_scene(app: &mut App) {
    let place = Place { channel: channel_id(LAUNCH), thread: None };
    app.open_message_menu(place, MessageId(id(3, 9)), MenuAnchor::Point(520.0, 320.0));
    if let Some(home) = &mut app.home {
        home.later.remind_submenu_open = true;
    }
}

/// Standalone "New reminder" dialog open with note, quick-pick chips, and date-time picker.
pub fn remind_dialog_scene(app: &mut App) {
    let default_at = later::default_custom_time(app.now, &app.zone);
    let zone = app.zone.clone();
    if let Some(home) = &mut app.home {
        home.later.remind = Some(RemindDialog {
            id: 1,
            mode: RemindMode::Create { message: None, channel: None, preview: None, replace: None },
            note: TextEdit::new("Follow up with Ingrid on final freight tracking"),
            when: later::date_time_state(default_at, &zone),
            busy: false,
            error: None,
        });
    }
}

/// Interactive due-reminder toast with Open, Complete, and Remind me later buttons.
pub fn reminder_due_scene(app: &mut App) {
    seed_later_items(app);
    let notice = ReminderNotice::Reminder(Reminder {
        id: ReminderId(id(7, 1)),
        text: "Sign off on Mk II launch headline before press embargo".into(),
        channel: Some(channel_id(LAUNCH)),
        message: Some(MessageId(id(3, 9))),
        due_at: ago(1),
        fired_at: Some(app.now),
        completed_at: None,
        created_at: ago(90),
        updated_at: app.now,
    });
    app.push_due_toast(notice);
}

/// Composer with draft text, single-line scheduled banner above it, and quick-schedule menu open.
pub fn schedule_menu_scene(app: &mut App) {
    seed_later_items(app);
    let place = Place { channel: channel_id(LAUNCH), thread: None };
    if let Some(home) = &mut app.home {
        *home.draft(place) = TextEdit::new("Heads up: we lock the Mk II enclosure drawings at 4 PM.");
        home.later.schedule_menu = Some(place);
    }
}

/// Custom-time "Schedule message" modal dialog open over a composer with a draft and staged file.
pub fn schedule_dialog_scene(app: &mut App) {
    let place = Place { channel: channel_id(LAUNCH), thread: None };
    let default_at = later::default_custom_time(app.now, &app.zone);
    let zone = app.zone.clone();
    let ready_file = demo_file(11, "mk2-launch-brief.pdf", 940_000, "application/pdf", FileKind::Pdf, MAYA);
    if let Some(home) = &mut app.home {
        *home.draft(place) = TextEdit::new("Sending the final launch brief to everyone ahead of Friday.");
        home.attach
            .push_demo(place, Attachment::demo(1, "mk2-launch-brief.pdf", 940_000, FileKind::Pdf, UploadState::Ready(ready_file), None));
        home.later.schedule_dialog =
            Some(ScheduleDialog { id: 1, place, when: later::date_time_state(default_at, &zone), busy: false, error: None });
    }
}

/// Later page open on the Saved tab with due and undated saved messages.
pub fn later_saved_scene(app: &mut App) {
    seed_later_items(app);
    app.open_later(Some(LaterTab::Saved));
}

/// Later page open on the Reminders tab with due, upcoming, and message-linked reminders.
pub fn later_reminders_scene(app: &mut App) {
    seed_later_items(app);
    app.open_later(Some(LaterTab::Reminders));
}

/// Later page open on the Scheduled tab with pending and failed scheduled messages.
pub fn later_scheduled_scene(app: &mut App) {
    seed_later_items(app);
    app.open_later(Some(LaterTab::Scheduled));
}

/// Later page open on the Drafts tab with channel and thread drafts.
pub fn later_drafts_scene(app: &mut App) {
    seed_later_items(app);
    app.open_later(Some(LaterTab::Drafts));
}

/// Later page showing the empty state for Scheduled messages.
pub fn later_empty_scene(app: &mut App) {
    app.open_later(Some(LaterTab::Scheduled));
}

/// Later page at 150% text scale to verify alignment and readability.
pub fn later_large_text_scene(app: &mut App) {
    later_scheduled_scene(app);
    app.preferences.text_size = 150;
}

/// Stable demo bot member ID for Build Bot.
fn build_bot_member_id() -> MemberId {
    MemberId(id(1, 50))
}

/// Stable demo bot member ID for Release Helper.
fn release_bot_member_id() -> MemberId {
    MemberId(id(1, 51))
}

/// Stable demo bot member ID for Pager Bot.
fn pager_bot_member_id() -> MemberId {
    MemberId(id(1, 52))
}

/// Sample demo apps (two enabled, one turned off) for the workspace apps scenes.
fn demo_apps() -> Vec<BotApp> {
    vec![
        BotApp {
            id: BotAppId(id(7, 1)),
            name: "Build Bot".into(),
            description: "Posts CI build status and release alerts to engineering channels.".into(),
            bot_member: build_bot_member_id(),
            created_by: member_id(MAYA),
            scopes: vec![BotScope::ChannelsRead, BotScope::MessagesRead, BotScope::MessagesWrite, BotScope::ReactionsWrite],
            enabled: true,
            created_at: ago(60 * 24 * 24),
            updated_at: ago(60 * 6),
        },
        BotApp {
            id: BotAppId(id(7, 2)),
            name: "Release Helper".into(),
            description: "Summarises release notes and uploads firmware checksums.".into(),
            bot_member: release_bot_member_id(),
            created_by: member_id(TOMAS),
            scopes: vec![BotScope::MessagesWrite, BotScope::FilesWrite],
            enabled: true,
            created_at: ago(60 * 24 * 12),
            updated_at: ago(60 * 24 * 2),
        },
        BotApp {
            id: BotAppId(id(7, 3)),
            name: "Pager Bot".into(),
            description: "Legacy incident relay kept off after moving to the new on-call bridge.".into(),
            bot_member: pager_bot_member_id(),
            created_by: member_id(MAYA),
            scopes: Vec::new(),
            enabled: false,
            created_at: ago(60 * 24 * 60),
            updated_at: ago(60 * 24 * 5),
        },
    ]
}

/// Populates Maya's demo scheduled statuses in the store and marks them loaded.
fn load_demo_scheduled_statuses(app: &mut App) {
    if let Some(home) = &mut app.home {
        let seq = home.store.seq();
        home.store.set_scheduled_statuses(rivet_core::member::ScheduledStatusesOutput { statuses: demo_scheduled_statuses(), seq });
    }
    app.profile.scheduled.load = crate::status::ScheduledLoadState::Loaded;
}

/// "Set a status" dialog configured to schedule a future status with custom end and paused notifications.
pub fn set_status_schedule_scene(app: &mut App) {
    load_demo_scheduled_statuses(app);
    let zone = app.status_zone();
    let london = TimeZone::get("Europe/London").unwrap_or(zone.clone());
    let start_ts = london.to_timestamp(date(2026, 6, 11).at(9, 0, 0, 0)).unwrap_or(app.now);
    let end_ts = london.to_timestamp(date(2026, 6, 11).at(17, 0, 0, 0)).unwrap_or(app.now);
    app.profile.status_dialog = Some(profile::StatusDialog {
        emoji: "palm_tree".into(),
        text: TextEdit::new("Out of office"),
        start: profile::StartAt::Later,
        start_dt: crate::ui::when::WhenState::new(crate::status::datetime_value_from_timestamp(start_ts, &zone)),
        clear_after: profile::ClearAfter::Custom,
        end_dt: crate::ui::when::WhenState::new(crate::status::datetime_value_from_timestamp(end_ts, &zone)),
        pause_notifications: true,
        ..profile::StatusDialog::default()
    });
}

/// "Set a status" dialog with the end date's calendar open.
pub fn set_status_calendar_scene(app: &mut App) {
    set_status_schedule_scene(app);
    if let Some(dialog) = &mut app.profile.status_dialog {
        dialog.end_dt.open_calendar(dialog.start_dt.value());
    }
}

/// "Set a status" dialog with the list of end times open.
pub fn set_status_times_scene(app: &mut App) {
    set_status_schedule_scene(app);
    let zone = app.status_zone();
    if let Some(dialog) = &mut app.profile.status_dialog {
        dialog.end_dt.open_times(dialog.start_dt.value(), &zone);
    }
}

/// "Set a status" dialog showing field-level errors for a skipped DST time and an invalid end time.
pub fn set_status_error_scene(app: &mut App) {
    set_status_schedule_scene(app);
    if let Some(dialog) = &mut app.profile.status_dialog {
        // 2026-03-29 01:30 is skipped when Europe/London springs forward from 01:00 GMT to 02:00 BST.
        let skipped =
            rune_kit::DateValue::new(2026, 3, 29).zip(rune_kit::TimeValue::hm(1, 30)).map(|(d, t)| rune_kit::DateTimeValue::new(d, t));
        let earlier =
            rune_kit::DateValue::new(2026, 3, 29).zip(rune_kit::TimeValue::hm(0, 30)).map(|(d, t)| rune_kit::DateTimeValue::new(d, t));
        dialog.start_dt.set_value(skipped);
        dialog.end_dt.set_value(earlier);
        dialog.start_error = Some("Clocks skip that time in Europe/London. Choose a time before or after the change.".into());
        dialog.end_error = Some("Choose an end time after the start time.".into());
    }
}

/// Scheduled statuses tab inside the status dialog with upcoming entries.
pub fn set_status_scheduled_scene(app: &mut App) {
    load_demo_scheduled_statuses(app);
    app.profile.status_dialog = Some(profile::StatusDialog { tab: profile::StatusTab::Scheduled, ..profile::StatusDialog::default() });
}

/// Scheduled statuses tab with the inline edit form open for one scheduled status.
pub fn set_status_scheduled_edit_scene(app: &mut App) {
    load_demo_scheduled_statuses(app);
    let items = demo_scheduled_statuses();
    let first = &items[0];
    let zone = app.status_zone();
    app.profile.status_dialog = Some(profile::StatusDialog {
        tab: profile::StatusTab::Compose,
        editing: Some(first.id),
        emoji: first.emoji.clone(),
        text: TextEdit::new(first.text.clone()),
        start: profile::StartAt::Later,
        start_dt: crate::ui::when::WhenState::new(crate::status::datetime_value_from_timestamp(first.starts_at, &zone)),
        clear_after: profile::ClearAfter::Custom,
        end_dt: crate::ui::when::WhenState::new(first.ends_at.and_then(|ts| crate::status::datetime_value_from_timestamp(ts, &zone))),
        pause_notifications: first.pause_notifications,
        ..profile::StatusDialog::default()
    });
}

/// Scheduled statuses tab with inline cancellation confirmation open on the first entry.
pub fn set_status_scheduled_cancel_scene(app: &mut App) {
    load_demo_scheduled_statuses(app);
    let first_id = demo_scheduled_statuses()[0].id;
    app.profile.status_dialog = Some(profile::StatusDialog {
        tab: profile::StatusTab::Scheduled,
        confirm_cancel: Some(first_id),
        ..profile::StatusDialog::default()
    });
}

/// Scheduled statuses tab in its empty state.
pub fn set_status_scheduled_empty_scene(app: &mut App) {
    app.profile.scheduled.load = crate::status::ScheduledLoadState::Loaded;
    app.profile.status_dialog = Some(profile::StatusDialog { tab: profile::StatusTab::Scheduled, ..profile::StatusDialog::default() });
}

/// Scheduled statuses tab while loading from the server.
pub fn set_status_scheduled_loading_scene(app: &mut App) {
    app.profile.scheduled.load = crate::status::ScheduledLoadState::Loading;
    app.profile.status_dialog = Some(profile::StatusDialog { tab: profile::StatusTab::Scheduled, ..profile::StatusDialog::default() });
}

/// Scheduled statuses tab after a failed load, showing the error and retry button.
pub fn set_status_scheduled_failed_scene(app: &mut App) {
    app.profile.scheduled.load = crate::status::ScheduledLoadState::Failed("The server can't be reached.".into());
    app.profile.status_dialog = Some(profile::StatusDialog { tab: profile::StatusTab::Scheduled, ..profile::StatusDialog::default() });
}

/// "Set a status" dialog with schedule controls at 150% text size.
pub fn set_status_large_text_scene(app: &mut App) {
    set_status_schedule_scene(app);
    app.preferences.text_size = 150;
}

/// Maya's own profile pane showing her active status and her next scheduled status.
pub fn self_profile_scheduled_scene(app: &mut App) {
    load_demo_scheduled_statuses(app);
    app.open_profile(member_id(MAYA));
}

/// Maya's own profile pane as it looks just after she joins: no status, and nothing filled in.
pub fn self_profile_new_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        let member = Member {
            title: String::new(),
            pronouns: String::new(),
            phone: String::new(),
            time_zone: None,
            status: None,
            dnd_schedule: None,
            ..home.store.me().clone()
        };
        let next_seq = EventSeq(home.store.seq().0 + 1);
        home.store.apply(next_seq, Event::MemberUpdated { member });
    }
    app.open_profile(member_id(MAYA));
}

/// Maya's own avatar menu open, showing her next scheduled status.
pub fn self_menu_scheduled_scene(app: &mut App) {
    load_demo_scheduled_statuses(app);
    app.profile.self_menu = true;
}

/// Workspace apps list showing enabled and turned-off apps with plain-word scopes.
pub fn apps_list_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        home.apps.show_list_demo(demo_apps(), "");
    }
}

/// Workspace apps dialog while the app list is loading.
pub fn apps_loading_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        home.apps.show_loading_demo();
    }
}

/// Workspace apps dialog when no apps have been created yet.
pub fn apps_empty_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        home.apps.show_list_demo(Vec::new(), "");
    }
}

/// Workspace apps dialog showing a load error with a Try again button.
pub fn apps_error_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        home.apps.show_error_demo("Couldn't reach the server to load workspace apps.");
    }
}

/// Workspace apps dialog as a regular member who is not allowed to manage apps.
pub fn apps_no_permission_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        let mut me = home.store.me().clone();
        me.role = Role::Member;
        home.store.apply(EventSeq(1_001), Event::MemberUpdated { member: me });
        home.apps.show_no_permission_demo();
    }
}

/// Create app form with scope checkboxes and an inline name validation error.
pub fn apps_form_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        home.apps.show_form_demo(
            None,
            "",
            "Posts deployment status and release checklists to #launch-mk2.",
            vec![BotScope::ChannelsRead, BotScope::MessagesWrite, BotScope::FilesRead],
            Some("Give the app a name, in up to 80 characters."),
        );
    }
}

/// App detail on the Tokens tab with existing tokens and a one-time placeholder token revealed.
pub fn apps_tokens_scene(app: &mut App) {
    let apps = demo_apps();
    let app_id = apps[0].id;
    let fresh = BotTokenInfo {
        id: BotTokenId(id(8, 1)),
        app: app_id,
        name: "GitHub Actions release".into(),
        created_by: member_id(MAYA),
        created_at: ago(1),
        last_used_at: None,
        revoked_at: None,
    };
    let existing = BotTokenInfo {
        id: BotTokenId(id(8, 2)),
        app: app_id,
        name: "Nightly firmware runner".into(),
        created_by: member_id(TOMAS),
        created_at: ago(60 * 24 * 18),
        last_used_at: Some(ago(14)),
        revoked_at: None,
    };
    let revealed = RevealedToken { info: fresh.clone(), token: Secret::new("example-bot-token-shown-once-copy-now") };
    if let Some(home) = &mut app.home {
        home.apps.show_tokens_demo(apps, app_id, vec![fresh, existing], Some(revealed));
    }
}

/// App detail on the Webhooks tab with webhooks grouped by channel, a one-time placeholder URL,
/// and the copyable `curl` example.
pub fn apps_webhooks_scene(app: &mut App) {
    let apps = demo_apps();
    let app_id = apps[0].id;
    let fresh = WebhookInfo {
        id: WebhookId(id(9, 1)),
        app: app_id,
        channel: channel_id(LAUNCH),
        name: "Release deploys".into(),
        created_by: member_id(MAYA),
        created_at: ago(2),
        rotated_at: None,
        last_used_at: None,
        revoked_at: None,
    };
    let firmware_hook = WebhookInfo {
        id: WebhookId(id(9, 2)),
        app: app_id,
        channel: channel_id(FIRMWARE),
        name: "Bench CI alerts".into(),
        created_by: member_id(TOMAS),
        created_at: ago(60 * 24 * 14),
        rotated_at: Some(ago(60 * 24 * 2)),
        last_used_at: Some(ago(40)),
        revoked_at: None,
    };
    let revealed = RevealedWebhook {
        info: fresh.clone(),
        url: Secret::new("https://chat.northwind.example/hooks/example/placeholder-secret-shown-once"),
        rotated: false,
    };
    if let Some(home) = &mut app.home {
        home.apps.show_webhooks_demo(apps, app_id, vec![fresh, firmware_hook], Some(revealed), false, Vec::new());
    }
}

/// App detail on the Webhooks tab with the searchable channel-picker creation form open.
pub fn apps_webhook_form_scene(app: &mut App) {
    let apps = demo_apps();
    let app_id = apps[0].id;
    let browsed: Vec<Channel> = channels().into_iter().map(|e| e.channel).filter(|c| !c.kind.is_direct()).collect();
    if let Some(home) = &mut app.home {
        home.apps.show_webhooks_demo(apps, app_id, Vec::new(), None, true, browsed);
    }
}

/// Channel showing a bot message with the shared App badge and the bot's profile pane open.
pub fn bot_profile_scene(app: &mut App) {
    let bot_id = build_bot_member_id();
    let bot = build_bot();
    let bot_msg = Message {
        id: MessageId(id(3, 99)),
        channel: channel_id(LAUNCH),
        seq: EventSeq(1_002),
        author: bot_id,
        text: format!("Build #418 passed on `main`. Ready for <@{}> to tag v2.4.", member_id(TOMAS)),
        blocks: Vec::new(),
        kind: MessageKind::Text,
        thread: None,
        broadcast: false,
        replies: None,
        reactions: Vec::new(),
        files: Vec::new(),
        previews: Vec::new(),
        forwarded: None,
        created_at: ago(3),
        edited_at: None,
        deleted: false,
    };
    if let Some(home) = &mut app.home {
        home.store.apply(EventSeq(1_001), Event::MemberUpdated { member: bot });
        home.store.apply(EventSeq(1_002), Event::MessagePosted { message: bot_msg, mentions: Mentions::default(), nonce: None });
    }
    app.open_profile(bot_id);
}

/// Draws an offline administration example without a live credential.
pub(crate) fn settings_scene(app: &mut App, example: &str) {
    crate::workspace_settings::scenes::show(app, example);
}

/// Draws one archive workflow using only synthetic counts and filenames.
pub(crate) fn archive_scene(app: &mut App, example: &str) {
    settings_scene(app, "general");
    crate::workspace_settings::scenes::archive(app, example);
}

/// Seeds placeholder update configuration on `app` so demo update scenes render without network IO.
fn configure_demo_updates(app: &mut App) {
    use std::path::PathBuf;
    use std::sync::Arc;

    use crate::autostart::{LoginStartStatus, NullLoginStart};
    use crate::updater::{InstallKind, TrustedKey, UpdateConfig};

    let config = UpdateConfig {
        manifest_url: "https://updates.northwind.example/rivet/{channel}.json".into(),
        keys: vec![TrustedKey { id: "demo".into(), bytes: [0u8; 32] }],
        download_page: "https://updates.northwind.example/releases".into(),
    };
    app.set_autostart_backend(Arc::new(NullLoginStart::with_status(LoginStartStatus::Disabled)));
    app.autostart.status = LoginStartStatus::Disabled;
    app.updates.configure(Some(config), InstallKind::AppImage(PathBuf::from("/home/maya/Applications/Rivet.AppImage")), None, app.now);
    app.updates.last_checked = Some(ago(12));
}

/// Workspace showing a quiet sidebar notice that a verified update is ready to install.
pub fn update_ready_scene(app: &mut App) {
    use std::path::PathBuf;

    use crate::updater::UpdateStatus;

    configure_demo_updates(app);
    app.updates.status =
        UpdateStatus::ReadyToInstall { version: "0.2.0".into(), staged_path: PathBuf::from("/tmp/staged-0.2.0"), sha256: [0u8; 32] };
}

/// Workspace showing a quiet sidebar notice while a verified update downloads in the background.
pub fn update_downloading_scene(app: &mut App) {
    use crate::updater::UpdateStatus;

    configure_demo_updates(app);
    app.updates.status = UpdateStatus::Downloading { version: "0.2.0".into(), downloaded: 28_200_000, total: 44_000_000 };
}

/// The sidebar shows progress while a background worker installs the verified release.
pub fn update_installing_scene(app: &mut App) {
    configure_demo_updates(app);
    app.updates.status = crate::updater::UpdateStatus::Installing { version: "0.2.0".into() };
}

/// Workspace showing a quiet sidebar notice when an update check or verification fails.
pub fn update_failed_scene(app: &mut App) {
    use crate::updater::UpdateStatus;

    configure_demo_updates(app);
    app.updates.status = UpdateStatus::Failed { message: "The update signature wasn't valid, so Rivet refused the update.".into() };
}

/// Preferences dialog on the General section showing Start at login, version, channel, and updates.
pub fn preferences_updates_scene(app: &mut App) {
    use std::path::PathBuf;

    use crate::updater::UpdateStatus;

    configure_demo_updates(app);
    app.updates.status =
        UpdateStatus::ReadyToInstall { version: "0.2.0".into(), staged_path: PathBuf::from("/tmp/staged-0.2.0"), sha256: [0u8; 32] };
    app.open_preferences(PrefSection::General);
}

/// Looks up one built-in demo channel by numeric suffix, returning `None` if absent.
fn demo_channel(n: u128) -> Option<Channel> {
    channels().into_iter().find(|e| e.channel.id == channel_id(n)).map(|e| e.channel)
}

/// Builds representative sample activity items covering mentions (direct, group, `@here`),
/// followed-thread replies, grouped reactions, and a channel invitation.
fn demo_activity_items() -> Vec<rivet_core::activity::ActivityItem> {
    use rivet_core::activity::{ActivityItem, ActivityKind, MentionKind};

    let (Some(launch), Some(general), Some(firmware)) = (demo_channel(LAUNCH), demo_channel(GENERAL), demo_channel(FIRMWARE)) else {
        return Vec::new();
    };
    let design_gid = design_group().id;

    vec![
        ActivityItem {
            kind: ActivityKind::Mention,
            seq: EventSeq(998),
            message_seq: Some(EventSeq(998)),
            channel: launch.clone(),
            message: MessageId(id(3, 8)),
            thread: None,
            actor: member_id(TOMAS),
            created_at: ago(4),
            excerpt: format!("<@{}> can you sign off on the Mk II thermal test curve before we lock rev 3?", member_id(MAYA)),
            unread: true,
            mention: Some(MentionKind::Direct),
            reactions: Vec::new(),
            file_count: 0,
        },
        ActivityItem {
            kind: ActivityKind::Reaction,
            seq: EventSeq(995),
            message_seq: Some(EventSeq(949)),
            channel: launch.clone(),
            message: MessageId(id(3, 7)),
            thread: None,
            actor: member_id(AMARA),
            created_at: ago(11),
            excerpt: "Packaging proofs arrived — copper foil matches the swatch on both matte and gloss stocks.".into(),
            unread: true,
            mention: None,
            reactions: vec![
                Reaction { emoji: "tada".into(), members: vec![member_id(AMARA), member_id(INGRID)] },
                Reaction { emoji: "fire".into(), members: vec![member_id(TOMAS)] },
            ],
            file_count: 1,
        },
        ActivityItem {
            kind: ActivityKind::ThreadReply,
            seq: EventSeq(992),
            message_seq: Some(EventSeq(992)),
            channel: launch.clone(),
            message: MessageId(id(3, 52)),
            thread: Some(MessageId(id(3, THREAD))),
            actor: member_id(INGRID),
            created_at: ago(22),
            excerpt: "Confirmed with the fab — 1.2 mm pad is in stock and ships tomorrow morning.".into(),
            unread: true,
            mention: None,
            reactions: Vec::new(),
            file_count: 0,
        },
        ActivityItem {
            kind: ActivityKind::Mention,
            seq: EventSeq(985),
            message_seq: Some(EventSeq(985)),
            channel: firmware.clone(),
            message: MessageId(id(3, 61)),
            thread: None,
            actor: member_id(DEV),
            created_at: ago(48),
            excerpt: format!("<!subteam^{design_gid}|@design> updated OLED contrast tables are ready for a quick eye-check."),
            unread: false,
            mention: Some(MentionKind::Group { group: Some(design_gid) }),
            reactions: Vec::new(),
            file_count: 0,
        },
        ActivityItem {
            kind: ActivityKind::ChannelInvite,
            seq: EventSeq(972),
            message_seq: Some(EventSeq(972)),
            channel: firmware,
            message: MessageId(id(3, 62)),
            thread: None,
            actor: member_id(INGRID),
            created_at: ago(95),
            excerpt: String::new(),
            unread: false,
            mention: None,
            reactions: Vec::new(),
            file_count: 0,
        },
        ActivityItem {
            kind: ActivityKind::Mention,
            seq: EventSeq(960),
            message_seq: Some(EventSeq(960)),
            channel: general,
            message: MessageId(id(3, 63)),
            thread: None,
            actor: member_id(AMARA),
            created_at: ago(180),
            excerpt: "<!here> Friday's all-hands moves to 11:00 so Oslo and London can join live.".into(),
            unread: false,
            mention: Some(MentionKind::Here),
            reactions: Vec::new(),
            file_count: 0,
        },
    ]
}

/// Populates the demo store and Activity page with realistic unread and read activity items.
fn seed_activity_demo(app: &mut App) {
    let items = demo_activity_items();
    let unread = items.iter().filter(|i| i.unread).count() as i64;
    let output = rivet_core::activity::ListOutput {
        items: items.clone(),
        next: Some("960:mention:00000000-0000-0000-0000-000000000000".into()),
        last_read: EventSeq(990),
        unread_activity: unread,
        seq: EventSeq(1_000),
    };
    if let Some(home) = &mut app.home {
        home.store.add_activity_page(&output, true);
        home.store.apply(EventSeq(1_001), Event::ActivityUpdated { last_read: EventSeq(990), unread_activity: unread, read_item: None });
        home.activity.open = true;
        home.activity.loading = false;
        home.activity.error = None;
        home.activity.items = items;
        home.activity.next = output.next;
    }
}

/// Activity page showing unread and read mentions, thread replies, grouped reactions, and an invite.
pub fn activity_scene(app: &mut App) {
    seed_activity_demo(app);
}

/// Activity page filtered to unread items only.
pub fn activity_unread_scene(app: &mut App) {
    seed_activity_demo(app);
    if let Some(home) = &mut app.home {
        home.activity.unread_only = true;
        home.activity.items.retain(|i| i.unread);
        home.activity.next = None;
    }
}

/// Activity page in its initial loading state.
pub fn activity_loading_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        home.activity.open = true;
        home.activity.loading = true;
        home.activity.items.clear();
        home.activity.error = None;
    }
}

/// Activity page with no unread activity left ("All caught up").
pub fn activity_empty_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        home.activity.open = true;
        home.activity.loading = false;
        home.activity.unread_only = true;
        home.activity.items.clear();
        home.activity.error = None;
    }
}

/// Activity page showing a load failure with a Try again button.
pub fn activity_error_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        home.activity.open = true;
        home.activity.loading = false;
        home.activity.items.clear();
        home.activity.error = Some("Can't reach the server right now. Check your connection and try again.".into());
    }
}

/// Activity page at 150% text scale.
pub fn activity_large_text_scene(app: &mut App) {
    seed_activity_demo(app);
    app.preferences.text_size = 150;
}

/// Builds sample followed-thread entries (two unread, one read) for the Threads page demo scenes.
fn seed_threads_demo(app: &mut App) {
    use rivet_core::thread::{List as ThreadList, ListOutput as ThreadListOutput, ThreadEntry};

    let (Some(launch), Some(firmware), Some(general)) = (demo_channel(LAUNCH), demo_channel(FIRMWARE), demo_channel(GENERAL)) else {
        return;
    };

    let mut root1 = message(
        THREAD,
        LAUNCH,
        TOMAS,
        64,
        "Thermal results are in. With the new pad the regulator stays at *61 °C* under full load, down from 78.",
    );
    root1.seq = EventSeq(940);
    root1.replies = Some(ThreadSummary {
        count: 5,
        last_seq: EventSeq(996),
        last_at: ago(6),
        members: vec![member_id(INGRID), member_id(AMARA), member_id(MAYA)],
    });
    let mut r1a = message(71, LAUNCH, MAYA, 32, "That gives us plenty of headroom for the enclosed stand.");
    r1a.thread = Some(root1.id);
    r1a.seq = EventSeq(980);
    let mut r1b = message(72, LAUNCH, INGRID, 14, "Confirmed with the fab — 1.2 mm pad is in stock and ships tomorrow.");
    r1b.thread = Some(root1.id);
    r1b.seq = EventSeq(991);
    let mut r1c = message(73, LAUNCH, AMARA, 6, &format!("<@{}> want me to update the BOM before tonight's freeze?", member_id(MAYA)));
    r1c.thread = Some(root1.id);
    r1c.seq = EventSeq(996);

    let mut root2 = message(74, FIRMWARE, DEV, 110, "Bootloader CRC check now finishes in 18 ms on rev 3 boards.");
    root2.seq = EventSeq(930);
    root2.replies =
        Some(ThreadSummary { count: 2, last_seq: EventSeq(994), last_at: ago(19), members: vec![member_id(TOMAS), member_id(DEV)] });
    let mut r2a = message(75, FIRMWARE, TOMAS, 19, "Nice speedup! Does cold boot still clear the watchdog margin?");
    r2a.thread = Some(root2.id);
    r2a.seq = EventSeq(994);

    let mut root3 = message(76, GENERAL, AMARA, 260, "Who is joining the Oslo hardware review next Wednesday?");
    root3.seq = EventSeq(910);
    root3.replies =
        Some(ThreadSummary { count: 2, last_seq: EventSeq(955), last_at: ago(140), members: vec![member_id(MAYA), member_id(INGRID)] });
    let mut r3a = message(77, GENERAL, INGRID, 140, "Count me in — I'll bring two production-sample enclosures.");
    r3a.thread = Some(root3.id);
    r3a.seq = EventSeq(955);

    let entries = vec![
        ThreadEntry { channel: launch, root: root1, replies: vec![r1a, r1b, r1c], last_read: EventSeq(980), unread: 2, has_mention: true },
        ThreadEntry { channel: firmware, root: root2, replies: vec![r2a], last_read: EventSeq(930), unread: 1, has_mention: false },
        ThreadEntry { channel: general, root: root3, replies: vec![r3a], last_read: EventSeq(955), unread: 0, has_mention: false },
    ];
    let page = ThreadListOutput { threads: entries, next: None, unread_threads: 2, seq: EventSeq(1_000) };
    if let Some(home) = &mut app.home {
        home.store.add_threads_page(ThreadList::default(), page);
        home.threads_page.open = true;
        home.threads_page.loading = false;
        home.threads_page.error = None;
    }
}

/// Threads page with unread threads first (including mentions and inline reply boxes) and read
/// threads below.
pub fn threads_scene(app: &mut App) {
    seed_threads_demo(app);
}

/// Threads page in its initial loading state.
pub fn threads_loading_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        home.threads_page.open = true;
        home.threads_page.loading = true;
        home.threads_page.error = None;
    }
}

/// Threads page with no followed threads yet.
pub fn threads_empty_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        home.threads_page.open = true;
        home.threads_page.loading = false;
        home.threads_page.error = None;
    }
}

/// Threads page showing a load failure with a Try again button.
pub fn threads_error_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        home.threads_page.open = true;
        home.threads_page.loading = false;
        home.threads_page.error = Some("Can't load your threads right now. Try again in a moment.".into());
    }
}

/// Threads page at 150% text scale.
pub fn threads_large_text_scene(app: &mut App) {
    seed_threads_demo(app);
    app.preferences.text_size = 150;
}

/// Later page open on the Sent tab showing recently sent messages across channels and threads.
pub fn later_sent_scene(app: &mut App) {
    seed_later_items(app);
    let (Some(launch), Some(general)) = (demo_channel(LAUNCH), demo_channel(GENERAL)) else {
        return;
    };
    let mut sent1 = message(81, LAUNCH, MAYA, 12, "Signed off on the matte foil proof — ready to release to the print house.");
    sent1.seq = EventSeq(997);
    sent1.edited_at = Some(ago(10));
    let mut sent2 = message(82, LAUNCH, MAYA, 38, "That gives us plenty of headroom for the enclosed stand.");
    sent2.thread = Some(MessageId(id(3, THREAD)));
    sent2.seq = EventSeq(980);
    let mut sent3 = message(83, GENERAL, MAYA, 150, "Shared the updated Q3 hardware milestones deck ahead of Friday's meeting.");
    sent3.seq = EventSeq(945);
    sent3.files = vec![demo_file(12, "q3-milestones.pdf", 1_840_000, "application/pdf", FileKind::Pdf, MAYA)];

    let hits = vec![
        rivet_core::search::MessageHit {
            excerpt: rivet_core::search::Excerpt { text: sent1.text.clone(), highlights: Vec::new() },
            message: sent1,
            channel: launch.clone(),
        },
        rivet_core::search::MessageHit {
            excerpt: rivet_core::search::Excerpt { text: sent2.text.clone(), highlights: Vec::new() },
            message: sent2,
            channel: launch,
        },
        rivet_core::search::MessageHit {
            excerpt: rivet_core::search::Excerpt { text: sent3.text.clone(), highlights: Vec::new() },
            message: sent3,
            channel: general,
        },
    ];
    if let Some(home) = &mut app.home {
        home.later.open = true;
        home.later.tab = LaterTab::Sent;
        home.later.sent_loading = false;
        home.later.sent_error = None;
        home.later.sent_hits = hits;
    }
}

/// Seeds links of different widths, with built-in emoji, a workspace image and plain links.
fn seed_bookmarks(app: &mut App, count: usize) {
    let Some(home) = &mut app.home else { return };
    let Some(channel) = home.channel().map(|ch| ch.id) else { return };
    let bookmarks = [
        ("Launch plan", "rocket"),
        ("Design files", ""),
        ("Brand kit", "northwind"),
        ("Field notes", "notebook"),
        ("Production checklist for the first shipment", ""),
        ("Test results", "bar_chart"),
        ("Release notes", ""),
        ("Assembly guide", "wrench"),
        ("Warehouse map", ""),
        ("Customer support", "speech_balloon"),
        ("Schedule", "calendar"),
        ("Photos", "camera"),
    ]
    .into_iter()
    .take(count)
    .zip(0_u32..)
    .map(|((title, emoji), position)| rivet_core::bookmarks::Bookmark {
        id: rivet_core::BookmarkId(id(44, position.into())),
        channel,
        position,
        title: title.into(),
        url: format!("https://northwind.example/launch/{}", title.to_lowercase().replace(' ', "-")),
        emoji: (!emoji.is_empty()).then(|| emoji.into()),
        created_by: home.store.me().id,
        created_at: ago(60),
        updated_at: ago(60),
    })
    .collect();
    home.store.set_bookmarks(channel, rivet_core::bookmarks::ListOutput { bookmarks, seq: home.store.seq() });
    app.changed();
}

/// The bookmark bar in the launch channel.
pub fn bookmarks_scene(app: &mut App) {
    seed_bookmarks(app, 4);
}

/// The scrollable list of bookmarks beyond the right edge.
pub fn bookmarks_overflow_scene(app: &mut App) {
    seed_bookmarks(app, 12);
    if let Some(home) = &mut app.home {
        home.bookmarks.menu = Some(crate::app::bookmarks::Menu::More);
    }
}

/// Actions and the address for one bookmark.
pub fn bookmarks_menu_scene(app: &mut App) {
    bookmarks_scene(app);
    if let Some(home) = &mut app.home {
        home.bookmarks.menu = Some(crate::app::bookmarks::Menu::Item(rivet_core::BookmarkId(id(44, 1))));
    }
}

/// The bookmark editor.
pub fn bookmarks_dialog_scene(app: &mut App) {
    bookmarks_scene(app);
    let bookmark = rivet_core::BookmarkId(id(44, 0));
    app.open_bookmark_form(Some(bookmark), false, format!("bookmark-options-{bookmark}"), &mut Tx::default());
}

/// Confirmation before a bookmark disappears for everyone.
pub fn bookmarks_remove_scene(app: &mut App) {
    bookmarks_scene(app);
    let bookmark = rivet_core::BookmarkId(id(44, 0));
    app.open_bookmark_form(Some(bookmark), true, format!("bookmark-options-{bookmark}"), &mut Tx::default());
}

/// The workspace emoji picker above the editor.
pub fn bookmarks_picker_scene(app: &mut App) {
    bookmarks_dialog_scene(app);
    app.open_emoji_picker(crate::emoji_picker::PickerTarget::Bookmark, "bookmark-emoji".into(), &mut Tx::default());
}

/// A compact direct message at the largest text size.
pub fn bookmarks_large_scene(app: &mut App) {
    direct_scene(app);
    compact_scene(app);
    large_text_scene(app);
    seed_bookmarks(app, 12);
}

/// A saved copy still permits the reader to open links.
pub fn bookmarks_offline_scene(app: &mut App) {
    offline_cached_scene(app);
    seed_bookmarks(app, 4);
}

/// The first bookmark starts in channel details, with space for both field errors.
pub fn bookmarks_add_scene(app: &mut App) {
    details_about_scene(app);
    app.open_bookmark_form(None, false, "details-add-bookmark".into(), &mut Tx::default());
    app.submit_bookmark(&mut Tx::default());
}

/// A public channel preview permits an ordinary member to read links.
pub fn bookmarks_preview_scene(app: &mut App) {
    channel_preview_scene(app);
    if let Some(home) = &mut app.home {
        let mut member = home.store.me().clone();
        member.role = Role::Member;
        home.store.apply(EventSeq(home.store.seq().0 + 1), Event::MemberUpdated { member });
    }
    seed_bookmarks(app, 4);
}

/// Creates synthetic metadata for the canvas scenes without reading any saved document.
fn canvas_summary(index: u128, name: &str) -> rivet_core::canvas::CanvasSummary {
    rivet_core::canvas::CanvasSummary {
        id: rivet_core::CanvasId(id(30, index)),
        channel: None,
        owner: member_id(MAYA),
        title: name.into(),
        seq: rivet_core::CanvasSeq::ZERO,
        created_at: ago(360),
        updated_at: ago(18),
        updated_by: member_id(TOMAS),
    }
}

/// A collection with both channel and standalone canvases.
pub fn canvases_scene(app: &mut App) {
    app.canvases.visible = true;
    app.canvases.list =
        vec![canvas_summary(1, "Launch field guide"), canvas_summary(2, "Design review"), canvas_summary(3, "Team handbook")];
    app.canvases.list[1].channel = Some(channel_id(LAUNCH));
    app.canvases.list[2].owner = member_id(YUKI);
}

/// The first visit before anyone has shared a document.
pub fn canvases_empty_scene(app: &mut App) {
    app.canvases.visible = true;
}

/// Demonstrates every block kind using synthetic copy generated entirely in memory.
pub fn canvas_scene(app: &mut App) {
    use rivet_core::canvas::{BlockKind as Kind, CanvasAccess, CanvasView, EmbedTarget, ResolvedEmbed};
    let mut doc = rivet_client::CanvasDocument::new(id(33, 0));
    for (index, (kind, line)) in [
        (Kind::Heading1, "Flight plan"),
        (Kind::Paragraph, "Bring the team together for a *quiet launch* on Friday."),
        (Kind::Quote, "Make the first ten minutes count."),
        (Kind::Heading2, "Before the release"),
        (Kind::Checklist, "Review the _welcome_ screen"),
        (Kind::Checklist, "Confirm the support rotation"),
        (Kind::Bullet, "Keep the previous build ready"),
        (Kind::Heading3, "On launch day"),
        (Kind::Number, "Open the dashboard"),
        (Kind::Number, "Start the rollout"),
        (Kind::Code, "release --preview"),
        (Kind::Divider, ""),
    ]
    .into_iter()
    .enumerate()
    {
        let (block, _) = doc.insert_block(index, kind);
        doc.insert_text(block, 0, line);
        if index == 4 {
            doc.set_block_checked(block, true);
        }
    }
    let url = "https://example.com/guide".to_owned();
    let target = EmbedTarget::Link { url: url.clone(), title: None };
    doc.insert_embed_block(12, target.clone());
    doc.insert_embed_block(13, EmbedTarget::Message { message: MessageId(id(34, 0)) });
    app.install_canvas(CanvasView {
        canvas: canvas_summary(1, "Launch field guide"),
        access: CanvasAccess::Manage,
        snapshot: doc.to_snapshot(),
        blocks: vec![],
        shares: vec![],
    });
    if let Some(o) = &mut app.canvases.open {
        o.status = "";
        o.cards.insert(target, ResolvedEmbed::Link { url, title: Some("Release checklist".into()) });
    }
}

/// The same writing surface in the conversation inspector.
pub fn canvas_beside_scene(app: &mut App) {
    canvas_scene(app);
    app.canvases.beside = true;
    app.canvases.channel = Some(channel_id(LAUNCH));
    app.pane.set_open(true);
    if let Some(o) = &mut app.canvases.open {
        o.summary.channel = app.canvases.channel;
    }
}

/// Two readers with independent, character-anchored selections.
pub fn canvas_cursors_scene(app: &mut App) {
    canvas_scene(app);
    if let Some(o) = &mut app.canvases.open {
        let ids = o.editor.ids();
        for (member, index, a, b) in [(TOMAS, 1, 6, 14), (YUKI, 2, 9, 9)] {
            if let Some(&block) = ids.get(index) {
                o.viewers.insert(member_id(member), o.editor.doc.cursor_at(block, a, b));
            }
        }
    }
}

/// An open thread and one reply beside their paragraph.
pub fn canvas_comments_scene(app: &mut App) {
    use rivet_core::{
        CanvasCommentId,
        canvas::{CanvasComment, CanvasCommentThread},
    };
    canvas_scene(app);
    if let Some(o) = &app.canvases.open
        && let Some(&block) = o.editor.ids().get(1)
    {
        app.canvases.panel = Some(crate::canvases::Panel::Comments(block));
        let root = CanvasComment {
            id: CanvasCommentId(id(31, 0)),
            canvas: o.summary.id,
            block,
            parent: None,
            author: member_id(TOMAS),
            text: "Which time zone?".into(),
            resolved_at: None,
            resolved_by: None,
            created_at: ago(27),
            updated_at: ago(27),
        };
        let reply = CanvasComment {
            id: CanvasCommentId(id(31, 1)),
            parent: Some(root.id),
            author: member_id(YUKI),
            text: "Central time.".into(),
            created_at: ago(18),
            ..root.clone()
        };
        app.canvases.comments.push(CanvasCommentThread { root, replies: vec![reply] });
    }
}

/// Manual and automatic versions, with author and local time.
pub fn canvas_history_scene(app: &mut App) {
    canvas_scene(app);
    app.canvases.panel = Some(crate::canvases::Panel::History);
    if let Some(o) = &app.canvases.open {
        for (n, label) in [(1, "Ready for review"), (2, ""), (3, "First draft")] {
            app.canvases.versions.push(rivet_core::canvas::CanvasVersionSummary {
                id: rivet_core::CanvasVersionId(id(32, n)),
                canvas: o.summary.id,
                author: member_id(n),
                seq: o.summary.seq,
                title: o.summary.title.clone(),
                label: label.into(),
                created_at: ago(30 * n as i64),
            });
        }
    }
}

/// Share picker with an existing grant.
pub fn canvas_share_scene(app: &mut App) {
    use rivet_core::canvas::{CanvasShare, ShareAccess, ShareTarget};
    canvas_scene(app);
    if let Some(o) = &mut app.canvases.open {
        o.shares.push(CanvasShare {
            target: ShareTarget::Member { member: member_id(YUKI) },
            access: ShareAccess::Edit,
            shared_by: o.summary.owner,
            updated_at: ago(42),
        });
    }
    app.canvases.ask(crate::canvases::Dialog::Share);
}

/// A reader without write permission.
pub fn canvas_read_only_scene(app: &mut App) {
    canvas_scene(app);
    if let Some(o) = &mut app.canvases.open {
        o.access = rivet_core::canvas::CanvasAccess::View;
    }
}

/// An offline edit awaiting an acknowledgement.
pub fn canvas_unsaved_scene(app: &mut App) {
    canvas_scene(app);
    if let Some(o) = &mut app.canvases.open {
        o.status = "Offline";
        if let Some(&block) = o.editor.ids().get(5) {
            o.editor.check(block, true);
            o.editor.finish();
        }
    }
}

/// Shows list navigation and editing with fixed workspace members and no network requests.
pub(crate) fn lists_scene(app: &mut App, scene: &str) {
    crate::pages::lists::scenes::show(app, scene, [MAYA, TOMAS, INGRID, DEV].map(member_id));
}

/// A first connection requests read access.
pub fn agent_question_scene(app: &mut App) {
    crate::mcp::example(app, true);
}

/// An idle agent can be stopped from the conversation.
pub fn agent_connected_scene(app: &mut App) {
    crate::mcp::example(app, false);
}

/// Local choices include one hidden conversation.
pub fn agent_settings_scene(app: &mut App) {
    agent_connected_scene(app);
    app.agents.book.download_folder = Some("/home/maya/Downloads/Rivet".into());
    app.agents.book.channels.insert(channel_id(LAUNCH));
    agents_scene(app);
}

/// The settings for Claude Desktop, and a test that names the last agent.
pub fn agent_setup_scene(app: &mut App) {
    agent_settings_scene(app);
    app.agents.guide = crate::mcp::Client::ClaudeDesktop;
    let message = "Rivet is ready for agents. Desk assistant connected last, at 9:41 AM. It can only read.".into();
    app.agents.test = Some(crate::mcp::Test::Done(crate::mcp::Connection { ready: true, message }));
}

/// An owner turned agents off in the open workspace.
pub fn agent_settings_closed_scene(app: &mut App) {
    agent_settings_scene(app);
    let Some(home) = &mut app.home else { return };
    let mut workspace = home.store.workspace().clone();
    workspace.settings.local_agents = false;
    home.store.apply(EventSeq(home.store.seq().0 + 1), Event::WorkspaceUpdated { workspace });
}

/// Recent actions link to their results by ID.
pub fn agent_activity_scene(app: &mut App) {
    agent_settings_scene(app);
    app.agents.history_open = true;
    for (index, action) in ["channels.list", "messages.history", "files.list"].iter().enumerate() {
        let mut target = crate::mcp::Target::current(app);
        if *action == "messages.history" {
            target.channel = Some(channel_id(LAUNCH));
        }
        app.agents.book.history.push_back(crate::mcp::Entry {
            agent: 0,
            action: (*action).into(),
            at: app.now - jiff::SignedDuration::from_secs(index as i64 * 180),
            target,
        });
    }
}

/// The workspace app behind the build and release scenes.
fn build_bot() -> Member {
    Member {
        id: build_bot_member_id(),
        display_name: "Build Bot".into(),
        full_name: "Build Bot".into(),
        title: "Posts CI build status and release alerts to engineering channels.".into(),
        pronouns: String::new(),
        phone: String::new(),
        time_zone: None,
        status: None,
        paused_until: None,
        dnd_schedule: None,
        role: Role::Member,
        bot: true,
        deactivated: false,
        guest_expires_at: None,
        joined_at: ago(60 * 24 * 24),
    }
}

/// Creates a labelled text field shared by the message and the form.
fn release_field() -> rivet_core::blocks::Block {
    use rivet_core::blocks::{Block, InputElement, PlainTextInputElement, TextObject as T};
    Block::Input {
        block_id: Some("tag".into()),
        label: T::plain("Release tag"),
        optional: false,
        dispatch_action: false,
        hint: Some(T::plain("Use a version from the main branch.")),
        element: InputElement::PlainTextInput(PlainTextInputElement {
            action_id: "version".into(),
            initial_value: None,
            placeholder: Some(T::plain("v2.4.0")),
            multiline: false,
            min_length: None,
            max_length: None,
        }),
    }
}

/// The release environment picker used in both surfaces.
fn environments() -> rivet_core::blocks::StaticSelectElement {
    use rivet_core::blocks::{SelectOption, StaticSelectElement, TextObject as T};
    StaticSelectElement {
        action_id: "target".into(),
        initial_option: Some("Staging".into()),
        placeholder: Some(T::plain("Choose an environment")),
        confirm: None,
        options: ["Development", "Staging", "Production"]
            .map(|name| SelectOption { text: T::plain(name), value: name.into(), description: None })
            .into(),
    }
}

/// Adds a deterministic build with every block type and optionally activates a control.
fn build_card(app: &mut App, control: Option<(&str, &str)>) {
    use rivet_core::blocks::{
        ActionElement as A, Block as B, BlockImage, ButtonElement, ButtonStyle, ChannelSelectElement, CheckboxesElement, ConfirmDialog,
        ContextElement, DatePickerElement, MemberSelectElement, OverflowElement, OverflowOption, RadioButtonsElement, SectionAccessory,
        SelectOption, TextObject as T, TimePickerElement,
    };
    let path = format!("/apps/images/{}", id(31, 1));
    let button = |name: &str, style| ButtonElement {
        action_id: name.into(),
        text: T::plain(name),
        style: Some(style),
        value: None,
        url: None,
        confirm: if style == ButtonStyle::Danger {
            Some(ConfirmDialog {
                title: T::plain("Stop this build?"),
                text: T::plain("The release will stay on staging."),
                deny: T::plain("Keep running"),
                confirm: T::plain("Stop build"),
                style: Some(style),
            })
        } else {
            None
        },
    };
    let options = |names: [&str; 2]| names.map(|name| SelectOption { text: T::plain(name), value: name.into(), description: None }).into();
    let pickers = vec![
        A::StaticSelect(environments()),
        A::MemberSelect(MemberSelectElement {
            action_id: "reviewer".into(),
            initial_member: Some(member_id(AMARA)),
            placeholder: None,
            confirm: None,
        }),
        A::ChannelSelect(ChannelSelectElement {
            action_id: "channel".into(),
            initial_channel: Some(channel_id(LAUNCH)),
            placeholder: None,
            confirm: None,
        }),
        A::DatePicker(DatePickerElement {
            action_id: "date".into(),
            initial_date: Some("2026-06-12".into()),
            placeholder: None,
            confirm: None,
        }),
        A::TimePicker(TimePickerElement { action_id: "time".into(), initial_time: Some("14:30".into()), placeholder: None, confirm: None }),
        A::Overflow(OverflowElement {
            action_id: "more".into(),
            options: ["View logs", "Retry build", "Mute updates"]
                .map(|name| OverflowOption { text: T::plain(name), value: name.into(), url: None })
                .into(),
            confirm: None,
        }),
    ];
    let message_id = MessageId(id(3, 99));
    let mut blocks = vec![
        B::Header { block_id: None, text: T::plain("Firmware release · v2.4") },
        B::Section {
            block_id: None,
            text: Some(T::mrkdwn("*Build 418* passed all checks.")),
            fields: vec![T::plain("Branch · main"), T::plain("Duration · 3m 22s")],
            accessory: Some(SectionAccessory::Button(button("Review changes", ButtonStyle::Default))),
        },
        B::Image {
            block_id: None,
            title: None,
            image: BlockImage { image: Some(path.clone()), file_id: None, image_url: None, alt_text: "Preview of the new display".into() },
        },
        B::Context { block_id: None, elements: vec![ContextElement::PlainText { text: "Last run 12 minutes ago".into(), emoji: false }] },
        B::Divider { block_id: None },
        B::Actions { block_id: Some("options".into()), elements: pickers },
        B::Actions {
            block_id: None,
            elements: vec![
                A::Checkboxes(CheckboxesElement {
                    action_id: "alerts".into(),
                    options: options(["Notify team", "Save logs"]),
                    initial_options: vec!["Notify team".into()],
                    confirm: None,
                }),
                A::RadioButtons(RadioButtonsElement {
                    action_id: "speed".into(),
                    options: options(["Gradual", "Immediate"]),
                    initial_option: Some("Gradual".into()),
                    confirm: None,
                }),
            ],
        },
        release_field(),
        B::Actions {
            block_id: Some("build".into()),
            elements: vec![
                A::Button(button("Deploy", ButtonStyle::Primary)),
                A::Button(button("Reschedule", ButtonStyle::Default)),
                A::Button(button("Stop build", ButtonStyle::Danger)),
            ],
        },
    ];
    rivet_core::blocks::normalize_block_ids(&mut blocks);
    if let Some((block, action)) = control
        && let Some(element) = rivet_core::blocks::find_action_element(&blocks, block, action)
    {
        crate::ui::blocks::preview_control(app, message_id, block, action, element);
    }
    if let Some(home) = &mut app.home {
        home.link_previews.seed_ready(path, demo_card_image(DemoImage::CoastalChart));
        home.store.apply(EventSeq(1001), Event::MemberUpdated { member: build_bot() });
        let message =
            Message { id: message_id, seq: EventSeq(1002), author: build_bot_member_id(), blocks, ..message(99, LAUNCH, MAYA, 0, "") };
        home.store.apply(EventSeq(1002), Event::MessagePosted { message, mentions: Mentions::default(), nonce: None });
    }
    app.changed();
}

/// A workspace command with a short hint and a named app.
fn slash_draft(app: &mut App, input: &str) -> Place {
    let place = Place { channel: channel_id(LAUNCH), thread: None };
    if let Some(home) = &mut app.home {
        home.slash.available.push(rivet_core::commands::AvailableCommand {
            name: "build".into(),
            description: "Start a build for a branch".into(),
            usage_hint: "[branch]".into(),
            source: rivet_core::commands::CommandSource::App { app_id: BotAppId(id(7, 1)), app_name: "Build Bot".into() },
        });
        home.slash.available.sort_by(|a, b| a.name.cmp(&b.name));
        home.slash.loaded = true;
        home.drafts.insert(place, TextEdit::new(input));
        home.focus(place);
    }
    place
}

/// All commands, including a workspace app.
pub fn slash_menu_scene(app: &mut App) {
    slash_draft(app, "/");
}

/// A command menu narrowed to one app.
pub fn slash_filtered_scene(app: &mut App) {
    slash_draft(app, "/bu");
}

/// A command waiting for the app's answer.
pub fn slash_running_scene(app: &mut App) {
    let place = slash_draft(app, "/build main");
    if let Some(home) = &mut app.home {
        home.slash.running.insert(place);
    }
}

/// A reminder with an uncertain time.
pub fn slash_error_scene(app: &mut App) {
    let place = slash_draft(app, "/remind me to check the build later");
    app.send(place);
}

/// An action in the current channel.
pub fn slash_action_scene(app: &mut App) {
    if let Some(home) = &mut app.home {
        let mut action = message(92, LAUNCH, TOMAS, 1, "starts the final build :ship_it:");
        action.kind = MessageKind::Action;
        action.seq = EventSeq(1001);
        home.store.apply(action.seq, Event::MessagePosted { message: action, mentions: Mentions::default(), nonce: None });
    }
    app.changed();
}

/// Shows all block types in a live build card.
pub fn blocks_scene(app: &mut App) {
    build_card(app, None);
}
/// Shows the same card with a compact transcript for the smallest window.
pub fn blocks_small_scene(app: &mut App) {
    app.preferences.density = Density::Compact;
    build_card(app, None);
}
/// Shows a searchable list of environments.
pub fn blocks_select_scene(app: &mut App) {
    build_card(app, Some(("options", "target")));
}
/// Shows the searchable workspace directory.
pub fn blocks_members_scene(app: &mut App) {
    build_card(app, Some(("options", "reviewer")));
}
/// Shows the searchable list of available channels.
pub fn blocks_channels_scene(app: &mut App) {
    build_card(app, Some(("options", "channel")));
}
/// Shows a pending callback on the primary button.
pub fn blocks_busy_scene(app: &mut App) {
    build_card(app, Some(("build", "Deploy")));
}
/// Shows the question before stopping the build.
pub fn blocks_confirm_scene(app: &mut App) {
    build_card(app, Some(("build", "Stop build")));
}
/// Shows the overflow menu.
pub fn blocks_menu_scene(app: &mut App) {
    build_card(app, Some(("options", "more")));
}
/// Shows the calendar.
pub fn blocks_date_scene(app: &mut App) {
    build_card(app, Some(("options", "date")));
}
/// Shows the 24-hour time picker.
pub fn blocks_time_scene(app: &mut App) {
    build_card(app, Some(("options", "time")));
}
/// Shows an answer only the reader can see.
pub fn private_scene(app: &mut App) {
    let Some(home) = &mut app.home else { return };
    home.store.apply(EventSeq(1001), Event::MemberUpdated { member: build_bot() });
    home.store.add_ephemeral(rivet_core::commands::EphemeralMessage {
        id: rivet_core::EphemeralMessageId(id(32, 1)),
        channel: channel_id(LAUNCH),
        thread: None,
        author: build_bot_member_id(),
        recipient: home.store.me().id,
        text: String::new(),
        created_at: app.now,
        blocks: vec![rivet_core::blocks::Block::Header {
            block_id: None,
            text: rivet_core::blocks::TextObject::plain("Release checks complete"),
        }],
    });
    app.changed();
}
/// Shows a block that a newer server can send.
pub fn unknown_block_scene(app: &mut App) {
    let Some(home) = &mut app.home else { return };
    home.store.apply(EventSeq(1001), Event::MemberUpdated { member: build_bot() });
    let message = Message {
        seq: EventSeq(1002),
        author: build_bot_member_id(),
        blocks: vec![rivet_core::blocks::Block::Unknown],
        ..message(99, LAUNCH, MAYA, 0, "")
    };
    home.store.apply(EventSeq(1002), Event::MessagePosted { message, mentions: Mentions::default(), nonce: None });
    app.changed();
}
/// Shows the release form with the app name in the dialog header.
pub fn app_dialog_scene(app: &mut App) {
    use rivet_core::blocks::{Block, InputElement, TextObject};
    if let Some(home) = &mut app.home {
        home.store.apply(EventSeq(1001), Event::MemberUpdated { member: build_bot() });
    }
    let view = rivet_core::commands::ModalView {
        id: rivet_core::ModalId(id(30, 1)),
        app: BotAppId(id(29, 1)),
        bot_member: build_bot_member_id(),
        callback_id: "release".into(),
        title: "Deploy firmware".into(),
        submit: Some("Deploy".into()),
        close: Some("Cancel".into()),
        revision: 1,
        expires_at: ago(-30),
        blocks: vec![
            release_field(),
            Block::Input {
                block_id: Some("environment".into()),
                element: InputElement::StaticSelect(environments()),
                label: TextObject::plain("Environment"),
                hint: None,
                optional: false,
                dispatch_action: true,
            },
        ],
    };
    crate::ui::blocks::open(app, view);
}
/// Shows the correction for one input from a submission response.
pub fn app_errors_scene(app: &mut App) {
    app_dialog_scene(app);
    if let Some(form) = app.home.as_mut().and_then(|h| h.blocks.dialog.as_mut()) {
        form.errors.insert("tag".into(), "Enter a tag that starts with v.".into());
    }
}

/// Loads the Build Bot's command settings for a snapshot.
fn command_settings(app: &mut App, empty: bool, edit: bool) {
    let mut apps = demo_apps();
    apps[0].scopes = vec![BotScope::Commands, BotScope::Interactions];
    let command = (!empty).then(|| rivet_core::commands::AppCommand {
        id: rivet_core::AppCommandId(id(17, 1)),
        app: apps[0].id,
        name: "build".into(),
        description: "Start a build for a branch".into(),
        usage_hint: "[branch]".into(),
        url: "https://build.example.com/commands".into(),
        created_by: member_id(MAYA),
        created_at: ago(15),
        updated_at: ago(10),
    });
    if let Some(home) = &mut app.home {
        home.apps.show_commands_demo(apps, command, edit);
    }
}

/// A registered command and an interaction URL.
pub fn apps_commands_scene(app: &mut App) {
    command_settings(app, false, false);
}

/// An existing command open for editing.
pub fn apps_command_form_scene(app: &mut App) {
    command_settings(app, false, true);
}

/// An app before it has registered any commands.
pub fn apps_commands_empty_scene(app: &mut App) {
    command_settings(app, true, false);
}
