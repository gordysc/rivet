//! Desktop notification, Do Not Disturb, channel override, click/reply, catch-up summary, and
//! tray/badge tests using [`FakeNotifier`] and [`rivet_core::samples`].

use jiff::civil::Time;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use rivet::app::{App, Connection};
use rivet::backend::Backend;
use rivet::notifier::{Availability, FakeHandle, FakeNotifier, SystemEvent, Target};
use rivet_client::gateway::Update;
use rivet_client::session::SavedState;
use rivet_client::store::Store;
use rivet_core::channel::{Channel, ChannelKind, Membership};
use rivet_core::event::{Event, Mentions};
use rivet_core::member::{DndSchedule, Member, SetDnd, Weekday};
use rivet_core::message::{Message, Post};
use rivet_core::notify::{ChannelLevel, ChannelOverride, Level, Preferences as NotifyPreferences, Set, SetChannel};
use rivet_core::reminders::Reminder;
use rivet_core::thread::ThreadState;
use rivet_core::workspace::{Boot, BootOutput, Role, Workspace, WorkspaceEntry};
use rivet_core::{ApiError, ChannelId, ErrorCode, EventSeq, MemberId, MessageId, Method, ReminderId, WorkspaceId, samples};
use rune::Tx;
use uuid::Uuid;

/// Deterministic workspace clock used across notification tests (`2026-06-15T14:00:00Z`, Monday).
fn now() -> Timestamp {
    "2026-06-15T14:00:00Z".parse().expect("valid fixed timestamp")
}

/// Fixture holding a booted [`App`], its [`FakeHandle`], and commonly used IDs.
struct Fixture {
    /// Application under test with a [`Backend::Null`] and [`FakeNotifier`].
    app: App,
    /// Shared inspection handle into the [`FakeNotifier`].
    fake: FakeHandle,
    /// Open workspace ID.
    workspace: WorkspaceId,
    /// Signed-in member (`me`).
    me: MemberId,
    /// Another human teammate.
    bob: MemberId,
    /// A workspace bot member.
    bot: MemberId,
    /// Currently open public channel (`#general`).
    general: ChannelId,
    /// Second public channel (`#alerts`), not open initially.
    alerts: ChannelId,
    /// Direct message channel with `bob`.
    dm: ChannelId,
    /// Muted public channel (`#noisy`).
    muted: ChannelId,
}

/// Builds a workspace fixture connected online with four channels and a fake notifier.
fn fixture() -> Fixture {
    let me_member = Member { time_zone: Some("UTC".into()), ..samples::member() };
    let me = me_member.id;
    let bob = MemberId(Uuid::from_u128(101));
    let bot = MemberId(Uuid::from_u128(102));

    let bob_member = Member { id: bob, display_name: "Bob".into(), full_name: "Bob Teammate".into(), ..samples::member() };
    let bot_member = Member { id: bot, display_name: "DeployBot".into(), full_name: "Deploy Bot".into(), bot: true, ..samples::member() };

    let general_ch = Channel { name: "general".into(), last_seq: EventSeq(5), ..samples::channel() };
    let alerts_ch = Channel { id: ChannelId(Uuid::from_u128(201)), name: "alerts".into(), last_seq: EventSeq(5), ..samples::channel() };
    let dm_ch = Channel {
        id: ChannelId(Uuid::from_u128(202)),
        kind: ChannelKind::Dm,
        name: String::new(),
        dm_members: vec![me, bob],
        last_seq: EventSeq(5),
        ..samples::channel()
    };
    let muted_ch = Channel { id: ChannelId(Uuid::from_u128(203)), name: "noisy".into(), last_seq: EventSeq(5), ..samples::channel() };

    let mut muted_entry = samples::channel_entry(muted_ch.clone());
    muted_entry.membership.muted = true;

    let workspace = samples::workspace();
    let ws_id = workspace.id;
    let boot = BootOutput {
        workspace: workspace.clone(),
        me,
        members: vec![me_member, bob_member, bot_member],
        channels: vec![
            samples::channel_entry(general_ch.clone()),
            samples::channel_entry(alerts_ch.clone()),
            samples::channel_entry(dm_ch.clone()),
            muted_entry,
        ],
        seq: EventSeq(5),
        ..samples::boot()
    };

    let (notifier, fake) = FakeNotifier::new();
    let mut app = App::new(Backend::null(), SavedState::new(), now(), TimeZone::UTC);
    app.set_notifier(Box::new(notifier));
    app.workspaces = vec![WorkspaceEntry { workspace, role: Role::Member, member_id: me, org_name: "Acme Org".into() }];
    app.show(Store::new(boot).expect("valid boot"));
    app.open_channel(general_ch.id);
    app.apply(Update::Online { active: vec![me, bob] });
    app.backend.clear_pending();

    Fixture { app, fake, workspace: ws_id, me, bob, bot, general: general_ch.id, alerts: alerts_ch.id, dm: dm_ch.id, muted: muted_ch.id }
}

/// Builds a posted message event from `author` in `channel` at `seq`.
fn posted_event(id_num: u128, channel: ChannelId, author: MemberId, seq: i64, text: &str, mentions: Mentions) -> Update {
    let msg = Message { id: MessageId(Uuid::from_u128(id_num)), channel, seq: EventSeq(seq), author, ..samples::message(text) };
    Update::Event { seq: EventSeq(seq), event: Event::MessagePosted { message: msg, mentions, nonce: None } }
}

/// Checks which messages trigger notifications and sounds and which stay silent: open channel,
/// unfocused window, own messages, muted channels, paused Do Not Disturb, bots, and previews.
#[test]
fn notifies_only_when_rules_and_focus_call_for_it() {
    let mut f = fixture();
    let mention_me = Mentions { members: vec![f.me], groups: Vec::new(), everyone: false };

    // 1. Focused on `#general` -> direct mention in `#general` stays silent.
    f.app.focused = true;
    f.app.apply(posted_event(10, f.general, f.bob, 10, "Hey @Ada look here", mention_me.clone()));
    f.fake.inspect(|log| {
        assert!(log.posted.is_empty(), "open focused channel must not notify");
        assert_eq!(log.sounds_played, 0);
    });

    // 2. Own message in another channel -> stays silent.
    f.app.apply(posted_event(11, f.alerts, f.me, 11, "My own update", mention_me.clone()));
    f.fake.inspect(|log| assert!(log.posted.is_empty(), "own message must not notify"));

    // 3. Muted channel without direct `@me` -> stays silent; direct `@me` -> notifies.
    let everyone = Mentions { members: Vec::new(), groups: Vec::new(), everyone: true };
    f.app.apply(posted_event(12, f.muted, f.bob, 12, "<!channel> loud announcement", everyone));
    f.fake.inspect(|log| assert!(log.posted.is_empty(), "muted channel ignores @channel"));

    f.app.apply(posted_event(13, f.muted, f.bob, 13, &format!("<@{}> urgent ping", f.me), mention_me.clone()));
    f.fake.inspect(|log| {
        assert_eq!(log.posted.len(), 1, "direct @me in muted channel notifies");
        assert_eq!(log.sounds_played, 1);
        assert!(log.posted[0].body.contains("urgent ping"));
    });

    // 4. Bot messages follow the exact same rules: non-mention stays silent, mention notifies.
    f.app.apply(posted_event(14, f.alerts, f.bot, 14, "Build 42 succeeded", Mentions::default()));
    f.fake.inspect(|log| assert_eq!(log.posted.len(), 1, "non-mention bot message stays silent at Mentions level"));

    f.app.apply(posted_event(15, f.alerts, f.bot, 15, &format!("<@{}> deploy failed", f.me), mention_me.clone()));
    f.fake.inspect(|log| {
        assert_eq!(log.posted.len(), 2, "bot mention notifies");
        assert_eq!(log.posted[1].title, "DeployBot in #alerts");
        assert_eq!(log.sounds_played, 2);
    });

    // 5. Unfocused window notifies even for the open channel, and hides text when preview is off.
    f.app.set_notification_show_preview(false);
    f.app.set_notification_sound(false);
    f.app.focused = false;
    f.app.apply(posted_event(16, f.general, f.bob, 16, "Secret launch code 999", mention_me.clone()));
    f.fake.inspect(|log| {
        assert_eq!(log.posted.len(), 3);
        assert!(!log.posted[2].body.contains("Secret"), "message text must be hidden when show_preview is off");
        assert_eq!(log.posted[2].body, "Mentioned you");
        assert_eq!(log.sounds_played, 2, "sound must stay off when preferences.sound is false");
    });

    // 6. Paused (Do Not Disturb) silences both notifications and sound.
    f.app.set_notification_sound(true);
    f.app.pause_notifications_for(SignedDuration::from_mins(30));
    f.app.apply(posted_event(17, f.dm, f.bob, 17, "Are you around?", Mentions::default()));
    f.fake.inspect(|log| {
        assert_eq!(log.posted.len(), 3, "paused DND must silence DMs");
        assert_eq!(log.sounds_played, 2, "paused DND must silence sound");
        assert!(log.shell.paused);
    });
}

/// Checks `NotifyCheck::WaitForThread`: waits for `Event::ThreadUpdated` to settle follow state,
/// notifies when followed, and drops silently when an unrelated event or timeout passes.
#[test]
fn thread_reply_waits_for_thread_updated_then_notifies_or_silences() {
    let mut f = fixture();
    let root_followed = MessageId(Uuid::from_u128(301));
    let root_unfollowed = MessageId(Uuid::from_u128(302));

    // Reply in unknown thread waits until `ThreadUpdated` arrives with `following: true`.
    let reply1 = Message {
        id: MessageId(Uuid::from_u128(311)),
        channel: f.alerts,
        seq: EventSeq(20),
        author: f.bob,
        thread: Some(root_followed),
        ..samples::message("First reply in followed thread")
    };
    f.app.apply(Update::Event {
        seq: EventSeq(20),
        event: Event::MessagePosted { message: reply1, mentions: Mentions::default(), nonce: None },
    });
    f.fake.inspect(|log| assert!(log.posted.is_empty(), "must wait for ThreadUpdated"));

    // The server updates the root's reply count before it sends the follow state.
    let root = Message { id: root_followed, channel: f.alerts, seq: EventSeq(4), author: f.me, ..samples::message("Root") };
    f.app.apply(Update::Event { seq: EventSeq(21), event: Event::MessageUpdated { message: root } });
    f.fake.inspect(|log| assert!(log.posted.is_empty(), "must still wait after the root's update"));

    f.app.apply(Update::Event {
        seq: EventSeq(22),
        event: Event::ThreadUpdated {
            channel: f.alerts,
            thread: root_followed,
            state: ThreadState { following: true, last_read: EventSeq(0), unread: 1, has_mention: false },
            unread_threads: 1,
        },
    });
    f.fake.inspect(|log| {
        assert_eq!(log.posted.len(), 1, "notifies once ThreadUpdated confirms following");
        assert!(log.posted[0].title.contains("(thread)"));
    });

    // Reply in a thread that never gets a `ThreadUpdated` is dropped silently on the next event.
    let reply2 = Message {
        id: MessageId(Uuid::from_u128(312)),
        channel: f.alerts,
        seq: EventSeq(23),
        author: f.bob,
        thread: Some(root_unfollowed),
        ..samples::message("Reply in unfollowed thread")
    };
    f.app.apply(Update::Event {
        seq: EventSeq(23),
        event: Event::MessagePosted { message: reply2, mentions: Mentions::default(), nonce: None },
    });
    f.app.tick(now().saturating_add(SignedDuration::from_secs(3)).expect("valid time"));
    f.fake.inspect(|log| assert_eq!(log.posted.len(), 1, "timed-out thread wait stays silent"));
}

/// Checks notification grouping/replacement, click navigation (same and other workspace), inline
/// reply, and automatic removal when read on another device or locally.
#[test]
fn click_reply_grouping_and_removal_on_read() {
    let mut f = fixture();
    let mention_me = Mentions { members: vec![f.me], groups: Vec::new(), everyone: false };

    // Two notifications in `#alerts` share the same conversation ID so the second replaces the first.
    f.app.apply(posted_event(40, f.alerts, f.bob, 40, "First ping", mention_me.clone()));
    f.app.apply(posted_event(41, f.alerts, f.bob, 41, "Second ping", mention_me));
    let target = f.fake.inspect(|log| {
        assert_eq!(log.posted.len(), 2);
        assert_eq!(log.active.len(), 1, "second notice replaces first in same conversation");
        assert_eq!(log.posted[0].id, log.posted[1].id);
        log.posted[1].target.expect("target attached")
    });

    // Clicking opens `#alerts`, raises the window with activation token, and dismisses the group.
    assert_eq!(target.workspace, f.workspace);
    let mut tx = Tx::default();
    f.app.handle_system_event(SystemEvent::OpenNotice { target, activation_token: Some("xdg-tok-1".into()) }, &mut tx);
    assert_eq!(f.app.home.as_ref().and_then(|h| h.channel()).map(|c| c.id), Some(f.alerts));
    f.fake.inspect(|log| {
        assert_eq!(log.brought_to_front, vec![Some("xdg-tok-1".to_owned())]);
        assert!(log.active.is_empty(), "clicked notification is dismissed");
    });

    // Inline reply posts directly to the DM channel and dismisses its notification.
    f.app.apply(posted_event(42, f.dm, f.bob, 42, "Can you review PR 12?", Mentions::default()));
    let dm_target = f.fake.inspect(|log| log.posted.last().and_then(|n| n.target).expect("dm target"));
    f.app.handle_system_event(SystemEvent::Reply { target: dm_target, text: "On it now!".into() }, &mut tx);
    let post_call = f.app.backend.take_call(Post::NAME).expect("inline reply sends messages.post");
    assert_eq!(post_call.request["channel"], serde_json::json!(f.dm));
    assert_eq!(post_call.request["text"], serde_json::json!("On it now!"));
    f.fake.inspect(|log| assert!(log.active.is_empty(), "replying dismisses the notification"));

    // Reading on another device (`MembershipUpdated`) removes active notifications automatically.
    f.app.apply(posted_event(43, f.dm, f.bob, 43, "Thanks!", Mentions::default()));
    f.fake.inspect(|log| assert_eq!(log.active.len(), 1));
    f.app.apply(Update::Event {
        seq: EventSeq(44),
        event: Event::MembershipUpdated {
            channel: f.dm,
            membership: Membership {
                last_read: EventSeq(43),
                mentions: 0,
                muted: false,
                starred: false,
                notifications: ChannelOverride::default(),
            },
        },
    });
    f.fake.inspect(|log| assert!(log.active.is_empty(), "remote device read removes notification"));

    // Clicking a notification from a different workspace switches workspaces and opens the target.
    let other_ws = Workspace { id: WorkspaceId(Uuid::from_u128(900)), name: "Other Co".into(), ..samples::workspace() };
    let other_ch = Channel { id: ChannelId(Uuid::from_u128(901)), name: "ops".into(), last_seq: EventSeq(12), ..samples::channel() };
    let other_msg = MessageId(Uuid::from_u128(902));
    f.app.workspaces.push(WorkspaceEntry {
        workspace: other_ws.clone(),
        role: Role::Member,
        member_id: f.me,
        org_name: "Other Org".into(),
    });
    let cross_target = Target { workspace: other_ws.id, channel: other_ch.id, thread: None, message: other_msg, seq: EventSeq(12) };
    f.app.handle_system_event(SystemEvent::OpenNotice { target: cross_target, activation_token: None }, &mut tx);
    let boot_call = f.app.backend.take_call(Boot::NAME).expect("cross-workspace click boots target workspace");
    assert_eq!(boot_call.workspace, Some(other_ws.id));
    let other_boot = BootOutput {
        workspace: other_ws.clone(),
        channels: vec![samples::channel_entry(other_ch.clone())],
        seq: EventSeq(12),
        ..samples::boot()
    };
    boot_call.deliver(&mut f.app, Ok(other_boot));
    assert_eq!(f.app.home.as_ref().map(|h| h.store.workspace().id), Some(other_ws.id));
    assert_eq!(f.app.home.as_ref().and_then(|h| h.channel()).map(|c| c.id), Some(other_ch.id));
}

/// Checks that history arriving during gateway reconnect produces one summary notification instead
/// of a flood, and skips messages already read by the time catch-up completes.
#[test]
fn reconnect_catch_up_shows_one_summary_instead_of_a_flood() {
    let mut f = fixture();
    let mention_me = Mentions { members: vec![f.me], groups: Vec::new(), everyone: false };

    f.app.apply(Update::Connecting);
    assert_eq!(f.app.home.as_ref().map(|h| h.connection), Some(Connection::Connecting));

    f.app.apply(posted_event(50, f.alerts, f.bob, 50, "First missed alert", mention_me.clone()));
    f.app.apply(posted_event(51, f.alerts, f.bob, 51, "Second missed alert", mention_me));
    f.app.apply(posted_event(52, f.dm, f.bob, 52, "Missed DM", Mentions::default()));

    // Nothing posted yet while catching up.
    f.fake.inspect(|log| {
        assert!(log.posted.is_empty(), "must not flood during reconnect catch-up");
        assert_eq!(log.sounds_played, 0);
    });

    f.app.apply(Update::Online { active: vec![f.me, f.bob] });
    f.fake.inspect(|log| {
        assert_eq!(log.posted.len(), 1, "many missed messages collapse into one summary");
        assert_eq!(log.sounds_played, 1, "summary plays at most one chime");
        assert!(!log.posted[0].allow_reply);
        assert!(log.posted[0].body.contains("3 new messages"));
    });
}

/// Checks that a message missed while offline stays silent when it was deleted, or when its
/// notifications were turned off on another device, before catch-up ended. An edit shows the new text.
#[test]
fn reconnect_catch_up_decides_again_with_the_final_state() {
    let mut f = fixture();
    let mention_me = Mentions { members: vec![f.me], groups: Vec::new(), everyone: false };
    let alert = |id_num: u128, seq: i64, text: &str, deleted: bool| Message {
        id: MessageId(Uuid::from_u128(id_num)),
        channel: f.alerts,
        seq: EventSeq(seq),
        author: f.bob,
        deleted,
        ..samples::message(text)
    };
    let (edited, deleted) = (alert(52, 52, "Corrected alert", false), alert(50, 50, "", true));
    let online = || Update::Online { active: Vec::new() };

    // Deleted before catch-up ended.
    f.app.apply(Update::Connecting);
    f.app.apply(posted_event(50, f.alerts, f.bob, 50, "Missed alert", mention_me.clone()));
    f.app.apply(Update::Event { seq: EventSeq(51), event: Event::MessageUpdated { message: deleted } });
    f.app.apply(online());
    f.fake.inspect(|log| assert!(log.posted.is_empty(), "a deleted message must not notify"));

    // Edited before catch-up ended.
    f.app.apply(Update::Connecting);
    f.app.apply(posted_event(52, f.alerts, f.bob, 52, "Missed alert", mention_me.clone()));
    f.app.apply(Update::Event { seq: EventSeq(53), event: Event::MessageUpdated { message: edited } });
    f.app.apply(online());
    f.fake.inspect(|log| {
        assert_eq!(log.posted.len(), 1);
        assert_eq!(log.posted[0].body, "Corrected alert");
    });

    // Notifications turned off on another device before catch-up ended.
    f.app.apply(Update::Connecting);
    f.app.apply(posted_event(54, f.alerts, f.bob, 54, "Second alert", mention_me));
    let preferences = NotifyPreferences { level: Level::Nothing, ..NotifyPreferences::default() };
    f.app.apply(Update::Event { seq: EventSeq(55), event: Event::NotificationsUpdated { preferences } });
    f.app.apply(online());
    f.fake.inspect(|log| assert_eq!(log.posted.len(), 1, "turned-off notifications must stay silent"));
}

/// Checks that a due reminder posts a desktop notification only to a person who is in another app,
/// follows pause and preview settings, and that reminders missed while offline share one.
#[test]
fn due_reminder_notifies_a_person_who_is_in_another_app() {
    let mut f = fixture();
    let due = |id_num: u128, seq: i64, text: &str| Update::Event {
        seq: EventSeq(seq),
        event: Event::ReminderDue {
            reminder: Reminder {
                id: ReminderId(Uuid::from_u128(id_num)),
                text: text.into(),
                channel: None,
                message: None,
                due_at: now(),
                fired_at: Some(now()),
                completed_at: None,
                created_at: now(),
                updated_at: now(),
            },
        },
    };

    f.app.focused = true;
    f.app.apply(due(400, 10, "Water the plants"));
    f.fake.inspect(|log| assert!(log.posted.is_empty(), "the toast is enough while the window has focus"));

    f.app.focused = false;
    f.app.apply(due(401, 11, "Call the supplier"));
    f.fake.inspect(|log| {
        assert_eq!(log.posted.len(), 1);
        assert_eq!((log.posted[0].title.as_str(), log.posted[0].body.as_str()), ("Reminder", "Call the supplier"));
        assert_eq!(log.sounds_played, 1);
    });

    f.app.set_notification_show_preview(false);
    f.app.apply(due(402, 12, "Book the venue"));
    f.fake.inspect(|log| {
        assert_eq!(log.posted.len(), 2);
        assert_eq!(log.posted[1].body, "A reminder is due", "the text must be hidden when previews are off");
    });

    f.app.apply(Update::Connecting);
    f.app.apply(due(403, 13, "First missed"));
    f.app.apply(due(404, 14, "Second missed"));
    f.fake.inspect(|log| assert_eq!(log.posted[2].id, log.posted[3].id, "missed reminders replace each other"));
    f.app.apply(Update::Online { active: Vec::new() });

    f.app.pause_notifications_for(SignedDuration::from_mins(30));
    f.app.apply(due(405, 15, "Stretch"));
    f.fake.inspect(|log| assert_eq!(log.posted.len(), 4, "paused notifications must stay silent"));
}

/// Checks optimistic updates and rollback on refusal for workspace preferences, keywords, channel
/// overrides, Do Not Disturb pauses/schedules, plus tray pause and quit actions.
#[test]
fn settings_roll_back_on_refusal_and_preserve_interleaved_live_events() {
    let mut f = fixture();

    // 1. Workspace level rolls back on refusal.
    f.app.set_notification_level(Level::All);
    assert_eq!(f.app.home.as_ref().unwrap().store.notifications().level, Level::All);
    let call = f.app.backend.take_call(Set::NAME).expect("notifications.set sent");
    call.deliver_err(&mut f.app, ApiError::new(ErrorCode::Unreachable, "Server unavailable."));
    assert_eq!(f.app.home.as_ref().unwrap().store.notifications().level, Level::Mentions);
    assert!(f.app.toasts.iter().any(|t| t.error));

    // 2. Keywords add/remove work optimistically and roll back on refusal; live event is preserved.
    f.app.notifications.keyword_input = rune::TextEdit::new("deploy");
    f.app.add_notification_keyword();
    assert_eq!(f.app.home.as_ref().unwrap().store.notifications().keywords, vec!["deploy"]);
    let kw_call = f.app.backend.take_call(Set::NAME).expect("keyword notifications.set sent");
    // A live event from another device turns sound off before our HTTP answer returns.
    f.app.apply(Update::Event {
        seq: EventSeq(60),
        event: Event::NotificationsUpdated { preferences: NotifyPreferences { sound: false, ..NotifyPreferences::default() } },
    });
    kw_call.deliver_err(&mut f.app, ApiError::new(ErrorCode::Invalid, "Refused."));
    let prefs = f.app.home.as_ref().unwrap().store.notifications();
    assert!(prefs.keywords.is_empty(), "failed keyword add rolls back");
    assert!(!prefs.sound, "interleaved live event is preserved after rollback");

    // 3. Per-channel notifications override rolls back on refusal.
    f.app.set_channel_notification_level(f.alerts, ChannelLevel::Nothing);
    assert_eq!(f.app.home.as_ref().unwrap().store.channel_notifications(f.alerts).unwrap().level, ChannelLevel::Nothing);
    let ch_call = f.app.backend.take_call(SetChannel::NAME).expect("channels.setNotifications sent");
    ch_call.deliver_err(&mut f.app, ApiError::new(ErrorCode::Unreachable, "Couldn't save channel notifications."));
    assert_eq!(f.app.home.as_ref().unwrap().store.channel_notifications(f.alerts).unwrap().level, ChannelLevel::Default);

    // 4. DND schedule rolls back on refusal.
    f.app.notifications.schedule_start = rune::TextEdit::new("22:00");
    f.app.notifications.schedule_end = rune::TextEdit::new("08:00");
    f.app.notifications.schedule_days = vec![Weekday::Mon, Weekday::Tue];
    f.app.toggle_dnd_schedule(true);
    assert_eq!(
        f.app.home.as_ref().unwrap().store.me().dnd_schedule,
        Some(DndSchedule {
            start: Time::new(22, 0, 0, 0).expect("valid time"),
            end: Time::new(8, 0, 0, 0).expect("valid time"),
            days: vec![Weekday::Mon, Weekday::Tue],
        })
    );
    let dnd_call = f.app.backend.take_call(SetDnd::NAME).expect("members.setDnd sent");
    dnd_call.deliver_err(&mut f.app, ApiError::new(ErrorCode::Unreachable, "Couldn't save schedule."));
    assert_eq!(f.app.home.as_ref().unwrap().store.me().dnd_schedule, None);

    // 5. Tray TogglePause, AvailabilityChanged, and Quit route cleanly.
    let mut tx = Tx::default();
    f.app.handle_system_event(SystemEvent::TogglePause, &mut tx);
    assert!(f.app.home.as_ref().unwrap().store.me().is_paused(now()));
    f.app.handle_system_event(SystemEvent::TogglePause, &mut tx);
    assert!(!f.app.home.as_ref().unwrap().store.me().is_paused(now()));

    f.app.handle_system_event(SystemEvent::AvailabilityChanged(Availability::Unavailable), &mut tx);
    assert_eq!(f.app.notifications.availability, Availability::Unavailable);

    f.app.handle_system_event(SystemEvent::Quit, &mut tx);
    f.fake.inspect(|log| assert!(log.quit_requested));
}

/// Checks daily DND schedule enforcement, channel `@channel` suppression, keyword matching,
/// unread mention badge counts in `ShellState`, and `App::has_blocking_dialog`.
#[test]
fn schedule_channel_overrides_keywords_badge_and_blocking_dialog() {
    let mut f = fixture();
    let everyone = Mentions { members: Vec::new(), groups: Vec::new(), everyone: true };

    // Turning off `@channel`/`@here` on `#alerts` silences channel-wide mentions there.
    f.app.set_channel_mention_everyone(f.alerts, false);
    f.app.apply(posted_event(70, f.alerts, f.bob, 70, "<!channel> heads up", everyone));
    f.fake.inspect(|log| assert!(log.posted.is_empty(), "@channel is silenced when mention_everyone is false"));

    // Adding a keyword triggers a notification when a message contains that word.
    f.app.notifications.keyword_input = rune::TextEdit::new("incident");
    f.app.add_notification_keyword();
    f.app.apply(posted_event(71, f.alerts, f.bob, 71, "New incident opened in EU-west", Mentions::default()));
    f.fake.inspect(|log| {
        assert_eq!(log.posted.len(), 1, "matching keyword triggers notification");
        assert!(log.posted[0].body.contains("incident"));
    });

    // Daily schedule covering `now()` (Monday 14:00 UTC) silences notifications and marks shell paused.
    f.app.notifications.schedule_start = rune::TextEdit::new("13:00");
    f.app.notifications.schedule_end = rune::TextEdit::new("15:00");
    f.app.notifications.schedule_days = vec![Weekday::Mon];
    f.app.toggle_dnd_schedule(true);
    f.app.apply(posted_event(72, f.dm, f.bob, 72, "Ping during scheduled DND", Mentions::default()));
    f.fake.inspect(|log| {
        assert_eq!(log.posted.len(), 1, "active daily schedule silences DMs");
        assert!(log.shell.paused, "tray/shell reflects scheduled pause");
    });

    // An unread direct message counts towards the badge, even when a pause kept it quiet.
    f.fake.inspect(|log| assert_eq!(log.shell.unread_mentions, 1));
    f.app.mark_channel_read_now(f.dm);

    // Unread mentions appear in `ShellState` and clear when the channel is marked read.
    f.app.apply(Update::Event {
        seq: EventSeq(73),
        event: Event::MembershipUpdated {
            channel: f.alerts,
            membership: Membership {
                last_read: EventSeq(60),
                mentions: 3,
                muted: false,
                starred: false,
                notifications: ChannelOverride { level: ChannelLevel::Default, mention_everyone: false },
            },
        },
    });
    f.app.changed();
    f.fake.inspect(|log| assert_eq!(log.shell.unread_mentions, 3));
    f.app.mark_channel_read_now(f.alerts);
    f.fake.inspect(|log| assert_eq!(log.shell.unread_mentions, 0));

    // `App::has_blocking_dialog` tracks Preferences; `close_top` closes custom pause first, then Preferences.
    assert!(!f.app.has_blocking_dialog());
    f.app.open_preferences(rivet::preferences::Section::Notifications);
    assert!(f.app.has_blocking_dialog());
    let mut tx = Tx::default();
    f.app.toggle_custom_pause(&mut tx);
    assert!(f.app.notifications.custom_pause_open);
    assert!(f.app.close_top(&mut tx));
    assert!(!f.app.notifications.custom_pause_open, "first Escape closes custom pause form");
    assert!(f.app.has_blocking_dialog(), "Preferences stays open after closing custom pause");
    assert!(f.app.close_top(&mut tx));
    assert!(!f.app.has_blocking_dialog(), "second Escape closes Preferences");
}

/// Checks that clicking a notification closes open utility pages (search, channel browser, people
/// directory), that hidden channels still notify while a utility page is open, that profile menu
/// and Preferences share one DND state, and that channel notification overrides survive pending
/// star, mute, and channel metadata updates.
#[test]
fn notification_click_closes_utility_pages_and_overrides_survive_pending_edits() {
    let mut f = fixture();
    let mention_me = Mentions { members: vec![f.me], groups: Vec::new(), everyone: false };
    let mut tx = Tx::default();

    // 1. With the people directory covering `#general`, a mention in `#general` still notifies and
    // clicking it closes the directory via the shared jump path.
    f.app.focused = true;
    f.app.open_directory(&mut tx);
    assert!(f.app.showing_utility_page());
    f.app.apply(posted_event(80, f.general, f.bob, 80, "Ping while directory is open", mention_me.clone()));
    let target = f.fake.inspect(|log| {
        assert_eq!(log.posted.len(), 1, "covered channel must notify while utility page is shown");
        log.posted[0].target.expect("target")
    });
    f.app.handle_system_event(SystemEvent::OpenNotice { target, activation_token: None }, &mut tx);
    assert!(!f.app.directory.open, "notification click closes people directory");
    assert!(!f.app.showing_utility_page());

    // Opening the channel browser or full search page also closes on notification click.
    f.app.open_channel_browser(&mut tx);
    assert!(f.app.browser.is_page());
    f.app.handle_system_event(SystemEvent::OpenNotice { target, activation_token: None }, &mut tx);
    assert!(!f.app.browser.is_page(), "notification click closes channel browser");

    f.app.open_search_with_query("ping".into(), &mut tx);
    assert!(f.app.search.is_page());
    f.app.handle_system_event(SystemEvent::OpenNotice { target, activation_token: None }, &mut tx);
    assert!(!f.app.search.is_page(), "notification click closes full search page");

    // 2. Profile menu (`set_dnd_pause`) and Preferences (`pause_notifications_for` / `resume_notifications`)
    // share one optimistic MemberPatch state and rollback path.
    let until = now().saturating_add(SignedDuration::from_hours(1)).expect("valid time");
    f.app.set_dnd_pause(rivet_core::member::Update::Set(until));
    assert_eq!(f.app.home.as_ref().unwrap().store.me().paused_until, Some(until));
    assert!(f.fake.inspect(|log| log.shell.paused));
    let pause_call = f.app.backend.take_call(SetDnd::NAME).expect("profile set_dnd_pause sends members.setDnd");
    let mut confirmed_me = f.app.home.as_ref().unwrap().store.me().clone();
    confirmed_me.paused_until = Some(until);
    pause_call.deliver(&mut f.app, Ok(confirmed_me));

    f.app.resume_notifications();
    assert_eq!(f.app.home.as_ref().unwrap().store.me().paused_until, None);
    let resume_call = f.app.backend.take_call(SetDnd::NAME).expect("resume_notifications sends members.setDnd");
    resume_call.deliver_err(&mut f.app, ApiError::new(ErrorCode::Unreachable, "Offline."));
    assert_eq!(f.app.home.as_ref().unwrap().store.me().paused_until, Some(until), "refused resume rolls back");

    // 3. `Membership::notifications` survives pending star, mute, and `ChannelPatch` updates, and vice versa.
    let store = &mut f.app.home.as_mut().unwrap().store;
    let level_id = store.begin_channel_notification_level(f.alerts, ChannelLevel::All).expect("alerts exists");
    let star_id = store.begin_channel_starred(f.alerts, true).expect("alerts exists");
    let mute_id = store.begin_channel_muted(f.alerts, true).expect("alerts exists");
    let patch_id = store
        .begin_channel_update(
            f.alerts,
            rivet_client::store::ChannelPatch { topic: Some("Incident triage".into()), ..rivet_client::store::ChannelPatch::default() },
        )
        .expect("alerts exists");

    assert_eq!(store.channel_notifications(f.alerts).unwrap().level, ChannelLevel::All);
    assert!(store.channel(f.alerts).unwrap().membership.starred);
    assert!(store.channel(f.alerts).unwrap().membership.muted);
    assert_eq!(store.channel(f.alerts).unwrap().channel.topic, "Incident triage");

    store.fail_pending(mute_id);
    store.fail_pending(patch_id);
    store.finish_channel_starred(star_id);
    assert_eq!(store.channel_notifications(f.alerts).unwrap().level, ChannelLevel::All);
    assert!(store.channel(f.alerts).unwrap().membership.starred);
    assert!(!store.channel(f.alerts).unwrap().membership.muted);
    assert_eq!(store.channel(f.alerts).unwrap().channel.topic, "");

    store.finish_channel_notification_level(level_id);
    assert_eq!(store.channel_notifications(f.alerts).unwrap().level, ChannelLevel::All);
    assert!(store.channel(f.alerts).unwrap().membership.starred);
}
