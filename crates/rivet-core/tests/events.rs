//! The gateway replays stored events verbatim, so today's client must still understand them.

use std::collections::BTreeSet;
use std::fs;

use jiff::Timestamp;
use rivet_core::Event;
use rivet_core::compliance::RetentionPolicy;
use rivet_core::notify::ChannelOverride;
use serde_json::{Value, json};

/// Keep the required samples and the exhaustive match in step as variants are added.
macro_rules! stored_events {
    ($($variant:ident),+ $(,)?) => {
        /// Every variant that needs a sample in tests/events.
        const REQUIRED: &[&str] = &[$(stringify!($variant)),+];

        /// The variant the client decoded, or none for an unrecognized tag.
        fn variant(event: &Event) -> Option<&'static str> {
            match event {
                $(Event::$variant { .. } => Some(stringify!($variant)),)+
                Event::Unknown => None,
            }
        }
    };
}

// Add each new variant here and save its JSON in tests/events.
stored_events!(
    WorkspaceUpdated,
    MemberUpdated,
    MemberRemoved,
    ChannelUpdated,
    ChannelJoined,
    ChannelLeft,
    ChannelDeleted,
    MembershipUpdated,
    MessagePosted,
    MessageUpdated,
    LinkPreviewsUpdated,
    ReactionUpdated,
    AwayUpdated,
    NotificationsUpdated,
    PinAdded,
    PinRemoved,
    BookmarkAdded,
    BookmarkUpdated,
    BookmarkRemoved,
    BookmarksReordered,
    SavedItemUpdated,
    SavedItemRemoved,
    ThreadUpdated,
    SectionUpdated,
    SectionDeleted,
    SectionsReordered,
    SectionChannelMoved,
    BuiltInSectionUpdated,
    GroupUpdated,
    SavedItemDue,
    ReminderUpdated,
    ReminderDue,
    ReminderRemoved,
    ScheduledMessageUpdated,
    ScheduledMessageRemoved,
    ScheduledStatusUpdated,
    ScheduledStatusRemoved,
    DraftUpdated,
    DraftCleared,
    EmojiAdded,
    EmojiUpdated,
    EmojiRemoved,
    CanvasUpdated,
    CanvasAccessChanged,
    CanvasDeleted,
    ListUpdated,
    ListRemoved,
    ListFieldsUpdated,
    ListViewsUpdated,
    ListItemUpdated,
    ListPositionsUpdated,
    ListItemDeleted,
    ListCommentAdded,
    ListCommentUpdated,
    ListCommentDeleted,
    ActivityUpdated,
    MessagesPurged,
    WorkspaceImported,
    Redacted,
);

/// Each stored event still decodes and keeps every value the server wrote.
#[test]
fn stored_events_survive_replay() {
    let mut missing = BTreeSet::from_iter(REQUIRED.iter().copied());
    let mut files = fs::read_dir("tests/events")
        .expect("Cannot read tests/events.")
        .map(|file| file.expect("Cannot list a sample in tests/events.").path())
        .collect::<Vec<_>>();
    files.sort();

    for path in files {
        let file = path.display();
        let json = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{file}: {e}"));
        let event: Event = serde_json::from_str(&json).unwrap_or_else(|e| panic!("{file}: cannot decode Event: {e}"));
        let stored: Value = serde_json::from_str(&json).unwrap_or_else(|e| panic!("{file}: {e}"));
        let name = variant(&event).unwrap_or_else(|| panic!("{file}: {} decoded as Event::Unknown", stored["type"]));
        missing.remove(name);

        match &event {
            Event::ChannelUpdated { channel } => {
                if stored["channel"].get("is_default").is_none() {
                    assert!(!channel.is_default, "{file}: missing is_default must mean false");
                }
                if stored["channel"].get("retention").is_none() {
                    assert_eq!(channel.retention, None, "{file}: missing retention must mean None");
                }
            }
            Event::ChannelJoined { entry } => {
                if stored["entry"]["channel"].get("is_default").is_none() {
                    assert!(!entry.channel.is_default, "{file}: missing is_default must mean false");
                }
                if stored["entry"]["channel"].get("retention").is_none() {
                    assert_eq!(entry.channel.retention, None, "{file}: missing retention must mean None");
                }
                if stored["entry"]["membership"].get("notifications").is_none() {
                    assert_eq!(
                        entry.membership.notifications,
                        ChannelOverride::default(),
                        "{file}: missing notifications must use defaults"
                    );
                }
            }
            Event::MembershipUpdated { membership, .. } if stored["membership"].get("notifications").is_none() => {
                assert_eq!(membership.notifications, ChannelOverride::default(), "{file}: missing notifications must use defaults");
            }
            Event::MemberUpdated { member } if stored["member"].get("bot").is_none() => {
                assert!(!member.bot, "{file}: missing bot must mean false");
            }
            Event::WorkspaceUpdated { workspace } => {
                let settings = stored["workspace"].get("settings");
                if settings.and_then(|s| s.get("link_previews")).is_none() {
                    assert!(workspace.settings.link_previews, "{file}: missing link_previews must mean true");
                }
                if settings.and_then(|s| s.get("local_agents")).is_none() {
                    assert!(workspace.settings.local_agents, "{file}: missing local_agents must mean true");
                }
                if settings.and_then(|s| s.get("manage_apps")).is_none() {
                    assert_eq!(
                        workspace.settings.manage_apps,
                        rivet_core::workspace::WhoCan::Admins,
                        "{file}: missing manage_apps must default to admins"
                    );
                }
                if settings.and_then(|s| s.get("message_retention")).is_none() {
                    assert_eq!(
                        workspace.settings.message_retention,
                        RetentionPolicy::Forever,
                        "{file}: missing message_retention must mean Forever"
                    );
                }
            }
            _ => {}
        }

        let written = serde_json::to_value(&event).unwrap_or_else(|e| panic!("{file}: cannot encode Event: {e}"));
        assert_preserved(&file.to_string(), &stored, &written);
    }
    assert!(missing.is_empty(), "Add a JSON sample in tests/events for each missing Event variant: {missing:?}");
}

/// Objects may gain fields, but even an explicit null must survive. Arrays keep their order and length.
/// Strings may differ only if both parse as timestamps for the same instant.
fn assert_preserved(path: &str, stored: &Value, written: &Value) {
    match (stored, written) {
        (Value::Object(before), Value::Object(after)) => {
            for (key, value) in before {
                let field = format!("{path}.{key}");
                let current = after.get(key).unwrap_or_else(|| panic!("{field} disappeared"));
                assert_preserved(&field, value, current);
            }
        }
        (Value::Array(before), Value::Array(after)) => {
            assert_eq!(before.len(), after.len(), "{path} changed length");
            for (index, (old, new)) in before.iter().zip(after).enumerate() {
                assert_preserved(&format!("{path}[{index}]"), old, new);
            }
        }
        (Value::String(before), Value::String(after)) if before != after => {
            let same_instant = matches!(
                (before.parse::<Timestamp>(), after.parse::<Timestamp>()),
                (Ok(old), Ok(new)) if old == new
            );
            assert!(same_instant, "{path} changed value");
        }
        _ => assert!(stored == written, "{path} changed value"),
    }
}

/// Writing a timestamp can drop trailing zeros from the fraction.
#[test]
fn replay_accepts_the_same_instant_written_two_ways() {
    assert_preserved("created_at", &json!("2026-12-19T09:30:00.250Z"), &json!("2026-12-19T09:30:00.25Z"));
}

/// Even a one-millisecond change must fail.
#[test]
#[should_panic(expected = "created_at changed value")]
fn replay_rejects_a_different_instant() {
    assert_preserved("created_at", &json!("2026-12-19T09:30:00.250Z"), &json!("2026-12-19T09:30:00.251Z"));
}

/// Strings that both fail to parse as timestamps still have to match.
#[test]
#[should_panic(expected = "kind changed value")]
fn replay_rejects_a_changed_string() {
    assert_preserved("kind", &json!("text"), &json!("notice"));
}
