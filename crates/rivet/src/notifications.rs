//! Desktop notification rules, catch-up summaries, Do Not Disturb helpers, and optimistic settings.
//!
//! Keeps notification state, system event routing, and server mutations separate from [`crate::app`]
//! so shared files stay small. Every decision delegates to
//! [`rivet_client::Store::should_notify`] without duplicating notification rules.

use std::collections::{HashMap, HashSet};

use jiff::civil::Time;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use rivet_client::store::{Applied, MemberPatch, NotifyCheck, PendingId};
use rivet_core::channel::{ChannelEntry, ChannelKind};
use rivet_core::event::{Event, Mentions};
use rivet_core::member::{DndSchedule, Member, SetDnd, Update, UpdateProfile, Weekday};
use rivet_core::message::{Message, Post};
use rivet_core::notify::{self, ChannelLevel, Decision, Level, NotifyReason, Set, SetChannel, Viewing};
use rivet_core::{ChannelId, EventSeq, MessageId, WorkspaceId};
use rune::{El, TextEdit, TextStyle, Tx, icon, row, text};
use rune_kit::{Kit, MenuEntry, MenuItem};
use uuid::Uuid;

use crate::app::{App, Connection, Home};
use crate::icons;
use crate::later::DueToastTarget;
use crate::link::MessageLink;
use crate::notifier::{Availability, Notice, Notifier, NullNotifier, ShellState, SystemEvent, Target, window_title};
use crate::pages::{profile, transcript};
use crate::preferences::Section;
use crate::theme;
use crate::ui::time;

/// How long a [`NotifyCheck::WaitForThread`] check waits for a matching `Event::ThreadUpdated`
/// before treating the reply as silent.
const WAIT_THREAD_TIMEOUT: SignedDuration = SignedDuration::from_secs(2);

/// Maximum character length of a message preview shown inside a desktop notification body.
const MAX_PREVIEW_CHARS: usize = 200;

/// Default local start time when enabling a daily Do Not Disturb schedule for the first time.
const DEFAULT_SCHEDULE_START: Time = jiff::civil::time(22, 0, 0, 0);
/// Default local end time when enabling a daily Do Not Disturb schedule for the first time.
const DEFAULT_SCHEDULE_END: Time = jiff::civil::time(8, 0, 0, 0);

/// Every weekday in Monday-to-Sunday display order.
pub const ALL_WEEKDAYS: [Weekday; 7] = [Weekday::Mon, Weekday::Tue, Weekday::Wed, Weekday::Thu, Weekday::Fri, Weekday::Sat, Weekday::Sun];

/// Identifies one conversation that can hold an active desktop notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct NoticeKey {
    /// Workspace containing the conversation.
    workspace: WorkspaceId,
    /// Channel containing the conversation.
    channel: ChannelId,
    /// Thread root message ID, or `None` for the channel's main timeline.
    thread: Option<MessageId>,
}

/// A thread reply waiting briefly for [`Event::ThreadUpdated`] to settle whether the member
/// follows its thread.
#[derive(Clone)]
struct WaitingThreadCheck {
    /// Thread root message ID whose `ThreadUpdated` event settles this check.
    thread: MessageId,
    /// The newly posted reply message.
    message: Message,
    /// Resolved mentions from the original `MessagePosted` event.
    mentions: Mentions,
    /// App clock time when the reply arrived, used to expire stale waits in [`App::tick`].
    received_at: Timestamp,
    /// Whether this reply arrived while the gateway was catching up after a reconnect.
    during_catch_up: bool,
}

/// One notification candidate collected while the gateway catches up after a reconnect.
#[derive(Clone)]
struct CatchUpEntry {
    /// The message that qualified for a notification, with any later edit.
    message: Message,
    /// Who the message mentions, kept so the decision can be made again once catch-up ends.
    mentions: Mentions,
}

/// Notification delivery state, catch-up buffering, and Preferences > Notifications form fields.
pub struct NotificationsState {
    /// Platform bridge (silent [`NullNotifier`] in headless/demo, fake in tests, real OS live).
    notifier: Box<dyn Notifier>,
    /// Latest known OS notification service availability.
    pub availability: Availability,
    /// Highest message sequence currently shown as a desktop notification per conversation.
    active: HashMap<NoticeKey, EventSeq>,
    /// Thread replies waiting for a follow-state `Event::ThreadUpdated`.
    waiting_threads: Vec<WaitingThreadCheck>,
    /// Qualifying messages buffered during gateway reconnect catch-up to avoid notification floods.
    catch_up: Vec<CatchUpEntry>,
    /// Notification target waiting for a cross-workspace switch (`open_workspace`) to finish.
    pending_open: Option<Target>,
    /// Last window title pushed through `Tx::set_title`, to avoid redundant title updates.
    last_title: String,
    /// Text input for adding a new keyword in Preferences > Notifications.
    pub keyword_input: TextEdit,
    /// Inline validation error for the keyword input.
    pub keyword_error: Option<String>,
    /// Whether the inline custom Do Not Disturb pause form is expanded.
    pub custom_pause_open: bool,
    /// Text input for a custom pause duration or clock time (such as `2h` or `17:30`).
    pub custom_pause_input: TextEdit,
    /// Inline validation error for the custom pause input.
    pub custom_pause_error: Option<String>,
    /// Editable daily schedule start time (`HH:MM`).
    pub schedule_start: TextEdit,
    /// Editable daily schedule end time (`HH:MM`).
    pub schedule_end: TextEdit,
    /// Selected weekdays for the daily schedule editor.
    pub schedule_days: Vec<Weekday>,
    /// Inline validation error for the daily schedule editor.
    pub schedule_error: Option<String>,
    /// Snapshot key telling when the schedule editor matches the open workspace's saved schedule.
    schedule_synced: Option<(WorkspaceId, Option<DndSchedule>)>,
}

impl Default for NotificationsState {
    fn default() -> Self {
        let notifier = Box::new(NullNotifier::default());
        let availability = notifier.availability();
        Self {
            notifier,
            availability,
            active: HashMap::new(),
            waiting_threads: Vec::new(),
            catch_up: Vec::new(),
            pending_open: None,
            last_title: window_title(0),
            keyword_input: TextEdit::default(),
            keyword_error: None,
            custom_pause_open: false,
            custom_pause_input: TextEdit::default(),
            custom_pause_error: None,
            schedule_start: TextEdit::new("22:00"),
            schedule_end: TextEdit::new("08:00"),
            schedule_days: ALL_WEEKDAYS.to_vec(),
            schedule_error: None,
            schedule_synced: None,
        }
    }
}

impl NotificationsState {
    /// Whether the platform notifier supports opening a native notification settings page.
    #[must_use]
    pub fn supports_system_settings(&self) -> bool {
        self.notifier.supports_system_settings()
    }

    /// Brings the main Rivet window forward using an optional desktop activation token.
    pub(crate) fn bring_to_front(&mut self, activation_token: Option<&str>) {
        self.notifier.bring_to_front(activation_token);
    }

    /// Requests the live app runtime to quit cleanly.
    pub(crate) fn quit(&mut self) {
        self.notifier.quit();
    }

    /// Replaces the platform notifier and refreshes cached [`Self::availability`].
    pub fn set_notifier(&mut self, notifier: Box<dyn Notifier>) {
        self.availability = notifier.availability();
        self.notifier = notifier;
    }

    /// Syncs the schedule text inputs and weekday chips from `me.dnd_schedule` whenever the open
    /// workspace or its stored schedule changes.
    pub fn sync_schedule_editor(&mut self, workspace: WorkspaceId, schedule: Option<&DndSchedule>) {
        let key = (workspace, schedule.cloned());
        if self.schedule_synced.as_ref() == Some(&key) {
            return;
        }
        self.schedule_synced = Some(key);
        self.schedule_error = None;
        if let Some(sched) = schedule {
            self.schedule_start = TextEdit::new(format_24h_time(sched.start));
            self.schedule_end = TextEdit::new(format_24h_time(sched.end));
            self.schedule_days = sched.days.clone();
        } else {
            self.schedule_start = TextEdit::new("22:00");
            self.schedule_end = TextEdit::new("08:00");
            self.schedule_days = ALL_WEEKDAYS.to_vec();
        }
    }
}

/// Stable group and notification identifier for one conversation so later messages in the same
/// conversation replace earlier banners and marking it read clears them together.
#[must_use]
pub fn conversation_group(workspace: WorkspaceId, channel: ChannelId, thread: Option<MessageId>) -> String {
    match thread {
        Some(root) => format!("rivet:{workspace}:{channel}:{root}"),
        None => format!("rivet:{workspace}:{channel}"),
    }
}

/// Short 3-letter label for a [`Weekday`] toggle button.
#[must_use]
pub const fn weekday_short(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "Mon",
        Weekday::Tue => "Tue",
        Weekday::Wed => "Wed",
        Weekday::Thu => "Thu",
        Weekday::Fri => "Fri",
        Weekday::Sat => "Sat",
        Weekday::Sun => "Sun",
    }
}

/// Full spoken name of a [`Weekday`], for accessibility labels.
#[must_use]
pub const fn weekday_full(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "Monday",
        Weekday::Tue => "Tuesday",
        Weekday::Wed => "Wednesday",
        Weekday::Thu => "Thursday",
        Weekday::Fri => "Friday",
        Weekday::Sat => "Saturday",
        Weekday::Sun => "Sunday",
    }
}

/// Formats `time` as 24-hour `HH:MM` for the schedule editor fields.
#[must_use]
pub fn format_24h_time(time: Time) -> String {
    format!("{:02}:{:02}", time.hour(), time.minute())
}

/// Parses a local clock time written as 24-hour (`22:00`, `8:30`) or 12-hour (`10:00 PM`, `8 AM`).
///
/// # Errors
///
/// Returns a short user-facing sentence when `raw` is not a valid local time.
pub fn parse_local_time(raw: &str) -> Result<Time, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter a time, such as 22:00 or 10:00 PM.");
    }
    let upper = trimmed.to_ascii_uppercase();
    let (body, meridiem) = if let Some(rest) = upper.strip_suffix("AM") {
        (rest.trim(), Some(false))
    } else if let Some(rest) = upper.strip_suffix("PM") {
        (rest.trim(), Some(true))
    } else {
        (upper.as_str(), None)
    };

    let (hour_str, min_str) = match body.split_once(':') {
        Some((h, m)) => (h.trim(), m.trim()),
        None if meridiem.is_some() => (body, "0"),
        None => return Err("Enter a time as HH:MM, such as 22:00."),
    };
    let raw_hour: i8 = hour_str.parse().map_err(|_| "Enter a valid hour and minute.")?;
    let minute: i8 = min_str.parse().map_err(|_| "Enter a valid hour and minute.")?;
    if !(0..=59).contains(&minute) {
        return Err("Minutes must be between 00 and 59.");
    }
    let hour = match meridiem {
        Some(is_pm) => {
            if !(1..=12).contains(&raw_hour) {
                return Err("Use an hour between 1 and 12 with AM or PM.");
            }
            match (raw_hour, is_pm) {
                (12, false) => 0,
                (12, true) => 12,
                (h, false) => h,
                (h, true) => h + 12,
            }
        }
        None => {
            if !(0..=23).contains(&raw_hour) {
                return Err("Hours must be between 0 and 23.");
            }
            raw_hour
        }
    };
    Time::new(hour, minute, 0, 0).map_err(|_| "Enter a valid local time.")
}

/// Parses a custom Do Not Disturb input as either a duration (`45m`, `2h`, `1h 30m`, `1d`) or a
/// local clock time (`17:30`, `5:30 PM`, rolling to tomorrow when earlier than `now`).
///
/// # Errors
///
/// Returns a short user-facing sentence when the input cannot be parsed or is not in the future.
pub fn parse_custom_pause(raw: &str, now: Timestamp, zone: &TimeZone) -> Result<Timestamp, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter a duration like 2h or a time like 17:30.");
    }
    if let Some(duration) = parse_duration_tokens(trimmed) {
        if duration.as_secs() <= 0 {
            return Err("Choose a duration longer than zero.");
        }
        // Cap ad-hoc pauses at 30 days to guard against accidental overflow typos.
        if duration.as_secs() > 30 * 24 * 3600 {
            return Err("Custom pauses can be up to 30 days.");
        }
        return now.checked_add(duration).map_err(|_| "Choose a shorter pause duration.");
    }
    let clock = parse_local_time(trimmed)?;
    let today = zone.to_datetime(now).date();
    let candidate =
        zone.to_ambiguous_timestamp(today.to_datetime(clock)).compatible().map_err(|_| "That time isn't valid in your time zone.")?;
    if candidate > now {
        return Ok(candidate);
    }
    let tomorrow = today.tomorrow().map_err(|_| "Choose a time in the future.")?;
    zone.to_ambiguous_timestamp(tomorrow.to_datetime(clock)).compatible().map_err(|_| "That time isn't valid in your time zone.")
}

/// Parses whitespace-separated duration tokens such as `"30m"`, `"2h"`, `"1h 30m"`, or `"2d"`.
fn parse_duration_tokens(raw: &str) -> Option<SignedDuration> {
    let mut total_secs: i64 = 0;
    let mut any = false;
    for token in raw.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        let (num_str, mult) = if let Some(n) = lower.strip_suffix('d') {
            (n, 86_400_i64)
        } else if let Some(n) = lower.strip_suffix("hr").or_else(|| lower.strip_suffix('h')) {
            (n, 3_600_i64)
        } else {
            let n = lower.strip_suffix("min").or_else(|| lower.strip_suffix('m'))?;
            (n, 60_i64)
        };
        let value: i64 = num_str.parse().ok()?;
        if value <= 0 {
            return None;
        }
        total_secs = total_secs.checked_add(value.checked_mul(mult)?)?;
        any = true;
    }
    any.then(|| SignedDuration::from_secs(total_secs))
}

/// Human-readable description of why `member`'s notifications are paused at `now`, or `None` when
/// notifications are active.
#[must_use]
pub fn pause_summary(member: &Member, now: Timestamp, zone: &TimeZone) -> Option<String> {
    member.is_paused(now).then(|| profile::paused_summary(member, now, zone))
}

/// Compact sidebar banner text when `member`'s notifications are paused at `now`.
#[must_use]
pub fn sidebar_pause_label(member: &Member, now: Timestamp, zone: &TimeZone) -> Option<String> {
    if let Some(until) = member.paused_until.filter(|&until| now < until) {
        return Some(format!("Paused {}", time::until(until, now, zone)));
    }
    if let Some(status) = member.active_status(now).filter(|status| status.pause_notifications) {
        return Some(status.until.map_or_else(|| "Paused by your status".into(), |end| format!("Paused {}", time::until(end, now, zone))));
    }
    if member.is_paused(now)
        && let Some(schedule) = &member.dnd_schedule
    {
        return Some(format!("Paused until {}", schedule.end.strftime("%-I:%M %p")));
    }
    None
}

/// Builds the title and body of a desktop notification for `message`, respecting `show_preview`.
#[must_use]
pub fn format_notice(home: &Home, message: &Message, reason: NotifyReason, show_preview: bool) -> (String, String) {
    let author = home.member_name(message.author);
    let channel_entry = home.store.channel(message.channel);
    let title = match channel_entry {
        Some(entry) if entry.channel.kind == ChannelKind::Dm => {
            if message.thread.is_some() {
                format!("{author} (thread)")
            } else {
                author.to_owned()
            }
        }
        Some(entry) if entry.channel.kind == ChannelKind::Group => {
            let group_title = home.channel_title(&entry.channel);
            if message.thread.is_some() { format!("{author} in {group_title} (thread)") } else { format!("{author} in {group_title}") }
        }
        Some(entry) => {
            let name = &entry.channel.name;
            if message.thread.is_some() { format!("{author} in #{name} (thread)") } else { format!("{author} in #{name}") }
        }
        None => author.to_owned(),
    };

    let body = if show_preview {
        let plain = home.plain(&message.text);
        let compact: String = plain.split_whitespace().collect::<Vec<_>>().join(" ");
        if compact.is_empty() {
            match message.files.len() {
                0 => "Sent a message".to_owned(),
                1 => "Sent an attachment".to_owned(),
                n => format!("Sent {n} attachments"),
            }
        } else {
            truncate_chars(&compact, MAX_PREVIEW_CHARS)
        }
    } else {
        match reason {
            NotifyReason::Mention => "Mentioned you".to_owned(),
            NotifyReason::DirectMessage => "Sent you a direct message".to_owned(),
            NotifyReason::ThreadReply => "Replied in a thread".to_owned(),
            NotifyReason::Keyword | NotifyReason::AllMessages => "New message".to_owned(),
        }
    };
    (title, body)
}

/// Truncates `text` to at most `max_chars` Unicode scalar values, appending `"…"` when shortened.
#[must_use]
fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() { format!("{prefix}…") } else { prefix }
}

/// Builds the title and body for a single summary notification after reconnecting with multiple
/// missed messages.
#[must_use]
fn format_catch_up_summary(home: &Home, messages: &[Message]) -> (String, String) {
    let workspace_name = home.store.workspace().name.clone();
    let channels: HashSet<ChannelId> = messages.iter().map(|message| message.channel).collect();
    let count = messages.len();
    let body = if channels.len() == 1
        && let Some(&channel_id) = channels.iter().next()
        && let Some(entry) = home.store.channel(channel_id)
    {
        if entry.channel.kind.is_direct() {
            format!("{count} new messages from {}", home.channel_title(&entry.channel))
        } else {
            format!("{count} new messages in #{}", entry.channel.name)
        }
    } else {
        format!("{count} new messages across {} conversations", channels.len())
    };
    (workspace_name, body)
}

/// Builds the Channel menu > Notifications submenu items for `entry`.
#[must_use]
pub fn channel_menu_entries(entry: &ChannelEntry) -> Vec<MenuEntry> {
    let id = entry.channel.id;
    let current = entry.membership.notifications;
    let levels = [
        (ChannelLevel::Default, "Use my default", "notify-level-default"),
        (ChannelLevel::All, "Everything", "notify-level-all"),
        (ChannelLevel::Mentions, "Mentions only", "notify-level-mentions"),
        (ChannelLevel::Nothing, "Nothing", "notify-level-nothing"),
    ];
    let mut items: Vec<MenuEntry> = levels
        .into_iter()
        .map(|(level, label, key)| {
            MenuEntry::item(MenuItem::new(label).key(key).radio(current.level == level).on_select(move |s: &mut App| {
                s.close_sidebar_menu();
                s.set_channel_notification_level(id, level);
            }))
        })
        .collect();
    items.push(MenuEntry::Separator);
    let next_everyone = !current.mention_everyone;
    items.push(MenuEntry::item(
        MenuItem::new("Notify for @channel and @here").key("notify-mention-everyone").checked(current.mention_everyone).on_select(
            move |s: &mut App| {
                s.close_sidebar_menu();
                s.set_channel_mention_everyone(id, next_everyone);
            },
        ),
    ));
    items
}

/// Compact clickable sidebar banner shown while the signed-in member's notifications are paused.
///
/// Clicking opens Preferences > Notifications so the person can inspect or resume notifications.
#[must_use]
pub fn sidebar_paused_banner(app: &App, home: &Home, k: &Kit) -> Option<El> {
    let label = sidebar_pause_label(home.store.me(), app.now, &app.zone)?;
    let full = pause_summary(home.store.me(), app.now, &app.zone).unwrap_or_else(|| label.clone());
    Some(
        row()
            .key("sidebar-paused")
            .w_full()
            .min_h(k.text_size(28.0))
            .px(8.0)
            .py(4.0)
            .gap(6.0)
            .center_y()
            .radius(k.radius.md)
            .fill(theme::tokens(k).mention)
            .hover_fill(k.c.hover)
            .focusable(true)
            .press_on_return()
            .role("button")
            .label(format!("{full}. Open notification settings."))
            .help("Notification settings")
            .on_press(|s: &mut App| s.open_preferences(Section::Notifications))
            .child(icon(&icons::BELL_OFF, k.text_size(13.0).min(18.0)).color(k.c.text_accent).a11y_hidden())
            .child(text(label).font(k.text(TextStyle::new(12.5, 550.0))).color(k.c.text_accent).truncate().grow(1.0).min_w(0.0)),
    )
}

impl App {
    /// Replaces the platform [`Notifier`] implementation (for live startup or tests).
    pub fn set_notifier(&mut self, notifier: Box<dyn Notifier>) {
        self.notifications.set_notifier(notifier);
        self.sync_notifications_shell();
    }

    /// Returns what conversation the reader is actively looking at right now, for
    /// [`Store::should_notify`](rivet_client::Store::should_notify).
    ///
    /// Returns [`Viewing::none`] whenever the window is unfocused or signed out.
    #[must_use]
    pub fn viewing(&self) -> Viewing {
        if !self.focused {
            return Viewing::none();
        }
        let Some(home) = &self.home else {
            return Viewing::none();
        };
        let channel = if self.channel_visible() { home.transcript.place().map(|place| place.channel) } else { None };
        let thread = if self.inspector_visible() {
            home.thread.as_ref().and_then(transcript::Transcript::place).and_then(|place| place.thread)
        } else {
            None
        };
        Viewing { channel, thread }
    }

    /// Current unread mention count across all unmuted channels in the open workspace.
    #[must_use]
    pub fn unread_mentions_count(&self) -> u32 {
        let count = self.home.as_ref().map_or(0, |home| home.store.total_mentions().max(0));
        u32::try_from(count).unwrap_or(u32::MAX)
    }

    /// Computes the current [`ShellState`] mirrored to the app icon badge and system tray.
    #[must_use]
    pub fn shell_state(&self) -> ShellState {
        match &self.home {
            Some(home) => {
                ShellState { unread_mentions: self.unread_mentions_count(), paused: home.store.me().is_paused(self.now), signed_in: true }
            }
            None => ShellState::default(),
        }
    }

    /// Updates the native window title whenever the unread mention count changes.
    pub fn sync_title(&mut self, tx: &mut Tx) {
        let desired = window_title(self.unread_mentions_count());
        if self.notifications.last_title != desired {
            self.notifications.last_title = desired.clone();
            tx.set_title(desired);
        }
    }

    /// Mirrors unread counts and pause status to the notifier, and clears any active desktop
    /// notification for the conversation the reader is currently focused on.
    pub(crate) fn sync_notifications_shell(&mut self) {
        let viewing = self.viewing();
        let active_target = self.home.as_ref().map(|home| {
            (home.store.workspace().id, home.thread.as_ref().and_then(transcript::Transcript::place).map(|place| place.channel))
        });
        if let Some((workspace, thread_channel)) = active_target {
            if let Some(channel) = viewing.channel {
                self.dismiss_conversation_notice(NoticeKey { workspace, channel, thread: None });
            }
            if let (Some(thread), Some(channel)) = (viewing.thread, thread_channel) {
                self.dismiss_conversation_notice(NoticeKey { workspace, channel, thread: Some(thread) });
            }
        }
        let state = self.shell_state();
        self.notifications.notifier.sync_shell(state);
    }

    /// Evaluates one applied gateway event for desktop notifications, thread-follow waits, and
    /// cross-device read dismissals.
    pub(crate) fn on_gateway_event_notify(&mut self, event: &Event, applied: &Applied, during_catch_up: bool) {
        let Some(workspace) = self.home.as_ref().map(|home| home.store.workspace().id) else { return };

        match event {
            Event::MessagePosted { message, mentions, .. } => {
                // Any earlier unrelated waiting checks never received a paired `ThreadUpdated`.
                self.notifications.waiting_threads.retain(|wait| message.thread == Some(wait.thread));
                self.evaluate_message_notification(message, mentions, during_catch_up);
            }
            Event::ThreadUpdated { channel, thread, state, .. } => {
                // Settle waiting thread checks whose follow state just arrived.
                let mut remaining = Vec::with_capacity(self.notifications.waiting_threads.len());
                let mut settled = Vec::new();
                for wait in self.notifications.waiting_threads.drain(..) {
                    if wait.thread == *thread {
                        settled.push(wait);
                    } else {
                        remaining.push(wait);
                    }
                }
                self.notifications.waiting_threads = remaining;
                for wait in settled {
                    self.evaluate_message_notification(&wait.message, &wait.mentions, wait.during_catch_up);
                }

                // Dismiss active notifications for this thread if read on any device.
                let key = NoticeKey { workspace, channel: *channel, thread: Some(*thread) };
                if self.notifications.active.get(&key).is_some_and(|&posted_seq| state.last_read >= posted_seq) {
                    self.dismiss_conversation_notice(key);
                }
            }
            Event::MembershipUpdated { channel, membership } => {
                self.notifications.waiting_threads.clear();
                let key = NoticeKey { workspace, channel: *channel, thread: None };
                if self.notifications.active.get(&key).is_some_and(|&posted_seq| membership.last_read >= posted_seq) {
                    self.dismiss_conversation_notice(key);
                }
            }
            Event::MessageUpdated { message } => {
                // A reply also updates its root's reply count, and the server sends that before
                // `ThreadUpdated`. So only an update of another message ends the wait.
                self.notifications.waiting_threads.retain(|wait| wait.thread == message.id && !message.deleted);
                // The store forgets a deleted message, so the queue has to drop it or keep its edit.
                if message.deleted {
                    self.notifications.catch_up.retain(|entry| entry.message.id != message.id);
                } else if let Some(entry) = self.notifications.catch_up.iter_mut().find(|entry| entry.message.id == message.id) {
                    entry.message = message.clone();
                }
                if message.deleted {
                    let key = NoticeKey { workspace, channel: message.channel, thread: message.thread };
                    if self.notifications.active.get(&key) == Some(&message.seq) {
                        self.dismiss_conversation_notice(key);
                    }
                }
            }
            Event::ChannelLeft { channel } | Event::ChannelDeleted { channel } => {
                self.notifications.waiting_threads.clear();
                self.dismiss_channel_notices(workspace, *channel);
            }
            _ => {
                // An unrelated event following a `MessagePosted` proves no `ThreadUpdated` was
                // logged in that transaction, so waiting checks resolve to silence.
                self.notifications.waiting_threads.clear();
                if applied.member.is_some()
                    && let Some(home) = &self.home
                {
                    self.notifications.sync_schedule_editor(workspace, home.store.me().dnd_schedule.as_ref());
                }
            }
        }
    }

    /// Flushes catch-up notifications collected during reconnect once [`Update::Online`](rivet_client::gateway::Update::Online)
    /// arrives, showing at most one normal notice or one summary notice instead of a flood.
    pub(crate) fn on_gateway_online(&mut self) {
        self.notifications.waiting_threads.retain(|wait| !wait.during_catch_up);
        let queued = std::mem::take(&mut self.notifications.catch_up);
        if queued.is_empty() {
            return;
        }
        let viewing = self.viewing();
        let now = self.now;
        let Some(home) = &self.home else { return };
        if home.store.me().is_paused(now) {
            return;
        }

        // Later events can have read a message, opened its conversation, left its channel or turned
        // its notifications off, so decide again with the state that catch-up ended in.
        let still_relevant: Vec<(Message, NotifyReason)> = queued
            .into_iter()
            .filter_map(|CatchUpEntry { message, mentions }| {
                let last_read = match message.thread {
                    Some(root) => home.store.thread_state(root).map(|state| state.last_read),
                    None => home.store.channel(message.channel).map(|entry| entry.membership.last_read),
                };
                if last_read.is_some_and(|last_read| last_read >= message.seq) {
                    return None;
                }
                match home.store.should_notify(&message, &mentions, now, viewing) {
                    NotifyCheck::Decided(Decision::Notify(reason)) => Some((message, reason)),
                    NotifyCheck::Decided(Decision::Silent(_)) | NotifyCheck::WaitForThread { .. } => None,
                }
            })
            .collect();

        if let [(message, reason)] = still_relevant.as_slice() {
            self.deliver_single_notice(message, *reason);
            return;
        }
        let messages: Vec<Message> = still_relevant.into_iter().map(|(message, _)| message).collect();
        let Some(newest) = messages.last() else { return };

        // Multiple missed messages: show one calm summary notification pointing to the newest one.
        let workspace = home.store.workspace().id;
        let play_sound = home.store.notifications().sound && !home.store.me().is_paused(now);
        let (title, body) = format_catch_up_summary(home, &messages);
        let group = conversation_group(workspace, newest.channel, newest.thread);
        let target = Target { workspace, channel: newest.channel, thread: newest.thread, message: newest.id, seq: newest.seq };
        let key = NoticeKey { workspace, channel: newest.channel, thread: newest.thread };
        let entry_seq = self.notifications.active.entry(key).or_insert(newest.seq);
        if newest.seq > *entry_seq {
            *entry_seq = newest.seq;
        }
        self.notifications.notifier.show(Notice {
            id: format!("rivet:{workspace}:summary"),
            group,
            title,
            body,
            target: Some(target),
            allow_reply: false,
        });
        if play_sound {
            self.notifications.notifier.play_sound();
        }
    }

    /// Runs periodic notification housekeeping from [`App::tick`]: expires unanswered thread waits
    /// and updates shell/tray pause state when a pause timer or schedule boundary passes.
    pub(crate) fn tick_notifications(&mut self, now: Timestamp) {
        self.notifications.waiting_threads.retain(|wait| now.duration_since(wait.received_at) < WAIT_THREAD_TIMEOUT);
        let state = self.shell_state();
        self.notifications.notifier.sync_shell(state);
    }

    /// Syncs schedule form fields and completes any cross-workspace notification click after
    /// [`App::show`] opens a workspace.
    pub(crate) fn on_workspace_shown_notifications(&mut self) {
        self.notifications.waiting_threads.clear();
        self.notifications.catch_up.clear();
        if let Some(home) = &self.home {
            let workspace = home.store.workspace().id;
            self.notifications.sync_schedule_editor(workspace, home.store.me().dnd_schedule.as_ref());
            if self.notifications.pending_open.is_some_and(|target| target.workspace == workspace)
                && let Some(target) = self.notifications.pending_open.take()
            {
                self.open_notification_target(target, None);
            }
        }
    }

    /// Clears workspace-scoped notification queues and resets the shell badge/tray when leaving a
    /// workspace for the workspace picker.
    pub(crate) fn on_workspace_left_notifications(&mut self) {
        self.notifications.waiting_threads.clear();
        self.notifications.catch_up.clear();
        self.notifications.pending_open = None;
        self.notifications.schedule_synced = None;
        self.notifications.custom_pause_open = false;
        self.notifications.custom_pause_error = None;
        self.sync_notifications_shell();
    }

    /// Clears all delivered notifications and pending notification state on sign-out.
    pub(crate) fn on_signed_out_notifications(&mut self) {
        let keys: Vec<NoticeKey> = self.notifications.active.drain().map(|(key, _)| key).collect();
        for key in keys {
            self.notifications.notifier.dismiss_group(&conversation_group(key.workspace, key.channel, key.thread));
        }
        self.on_workspace_left_notifications();
    }

    /// Handles a notification click, inline reply, tray action, or OS availability update.
    pub fn handle_system_event(&mut self, event: SystemEvent, tx: &mut Tx) {
        match event {
            SystemEvent::OpenNotice { target, activation_token } => {
                self.notifications.notifier.bring_to_front(activation_token.as_deref());
                self.dismiss_conversation_notice(NoticeKey { workspace: target.workspace, channel: target.channel, thread: target.thread });
                let same_workspace = self.home.as_ref().is_some_and(|home| home.store.workspace().id == target.workspace);
                if same_workspace {
                    self.open_notification_target(target, Some(tx));
                } else if self.workspaces.iter().any(|entry| entry.workspace.id == target.workspace) {
                    self.notifications.pending_open = Some(target);
                    self.open_workspace(target.workspace);
                }
            }
            SystemEvent::Reply { target, text } => {
                self.send_notification_reply(target, text);
            }
            SystemEvent::OpenWindow { activation_token } => {
                self.notifications.notifier.bring_to_front(activation_token.as_deref());
            }
            SystemEvent::TogglePause => {
                let now = self.now;
                let pause_state = self.home.as_ref().map(|home| {
                    let me = home.store.me();
                    (me.paused_until.is_some_and(|until| now < until), me.is_paused(now))
                });
                match pause_state {
                    Some((true, _)) => self.resume_notifications(),
                    Some((false, true)) => {
                        // Paused by the daily schedule or by a status: open Preferences, which
                        // says why, instead of silently erasing either one.
                        self.notifications.notifier.bring_to_front(None);
                        self.open_preferences(Section::Notifications);
                    }
                    Some((false, false)) => self.pause_notifications_for(SignedDuration::from_hours(1)),
                    None => {}
                }
            }
            SystemEvent::Quit => {
                self.flush_save();
                self.notifications.notifier.quit();
            }
            SystemEvent::AvailabilityChanged(status) => {
                self.notifications.availability = status;
            }
        }
        self.sync_title(tx);
    }

    /// Sends a reply typed directly into a desktop notification's inline reply field.
    fn send_notification_reply(&mut self, target: Target, raw_text: String) {
        let text = raw_text.trim().to_owned();
        if text.is_empty() {
            return;
        }
        let nonce = Uuid::new_v4();
        let post = Post { channel: target.channel, text, thread: target.thread, broadcast: false, nonce, files: Vec::new() };
        self.dismiss_conversation_notice(NoticeKey { workspace: target.workspace, channel: target.channel, thread: target.thread });

        let same_workspace = self.home.as_ref().is_some_and(|home| home.store.workspace().id == target.workspace);
        if same_workspace {
            let now = self.now;
            if let Some(home) = &mut self.home
                && home.store.channel(target.channel).is_some()
            {
                home.store.post_started(&post, now);
            }
            self.backend.call(post, move |app, answer| {
                let Some(home) = &mut app.home else { return };
                match answer {
                    Ok(message) => home.store.post_finished(nonce, message),
                    Err(error) => {
                        home.store.post_failed(nonce, error.clone());
                        app.toast_error(error.message);
                    }
                }
            });
            self.changed();
        } else if self.account.is_some() {
            self.backend.call_in(target.workspace, post, |app, answer| app.report(answer));
        }
    }

    /// Opens the channel, optional thread, and specific message targeted by a clicked notification
    /// through [`App::open_message_link_opt`], so an open search page, channel browser, or people
    /// directory closes as it does elsewhere.
    fn open_notification_target(&mut self, target: Target, tx: Option<&mut Tx>) {
        self.open_message_link_opt(
            MessageLink {
                workspace: target.workspace,
                channel: target.channel,
                message: target.message,
                thread: target.thread,
                seq: Some(target.seq),
            },
            tx,
        );
    }

    /// Runs [`Store::should_notify`](rivet_client::Store::should_notify) for `message` and either
    /// notifies immediately, queues for catch-up summary, or defers until `ThreadUpdated`.
    fn evaluate_message_notification(&mut self, message: &Message, mentions: &Mentions, during_catch_up: bool) {
        let now = self.now;
        let viewing = self.viewing();
        let check = {
            let Some(home) = &self.home else { return };
            home.store.should_notify(message, mentions, now, viewing)
        };
        match check {
            NotifyCheck::Decided(Decision::Notify(reason)) => {
                if during_catch_up {
                    self.notifications.catch_up.push(CatchUpEntry { message: message.clone(), mentions: mentions.clone() });
                } else {
                    self.deliver_single_notice(message, reason);
                }
            }
            NotifyCheck::Decided(Decision::Silent(_)) => {}
            NotifyCheck::WaitForThread { thread } => {
                self.notifications.waiting_threads.push(WaitingThreadCheck {
                    thread,
                    message: message.clone(),
                    mentions: mentions.clone(),
                    received_at: now,
                    during_catch_up,
                });
            }
        }
    }

    /// Posts a single desktop notification for `message` and plays Rivet's chime when enabled.
    fn deliver_single_notice(&mut self, message: &Message, reason: NotifyReason) {
        let now = self.now;
        let (workspace, title, body, play_sound) = {
            let Some(home) = &self.home else { return };
            let prefs = home.store.notifications();
            let (title, body) = format_notice(home, message, reason, prefs.show_preview);
            let play_sound = prefs.sound && !home.store.me().is_paused(now);
            (home.store.workspace().id, title, body, play_sound)
        };
        let group = conversation_group(workspace, message.channel, message.thread);
        let key = NoticeKey { workspace, channel: message.channel, thread: message.thread };
        let entry_seq = self.notifications.active.entry(key).or_insert(message.seq);
        if message.seq > *entry_seq {
            *entry_seq = message.seq;
        }
        let target = Target { workspace, channel: message.channel, thread: message.thread, message: message.id, seq: message.seq };
        self.notifications.notifier.show(Notice {
            // Reusing `group` as the ID replaces earlier banners in the same conversation cleanly.
            id: group.clone(),
            group,
            title,
            body,
            target: Some(target),
            allow_reply: true,
        });
        if play_sound {
            self.notifications.notifier.play_sound();
        }
    }

    /// Posts a desktop notification for a reminder or saved message that came due, with `summary`
    /// as its text.
    ///
    /// It stays silent while the window has focus, because the toast is enough, and while
    /// notifications are paused. Reminders missed while offline share one notification, so that a
    /// reconnect can't post many: the newest replaces the others, and Later lists them all.
    pub(crate) fn notify_due(&mut self, due: &DueToastTarget, summary: &str) {
        if self.focused {
            return;
        }
        let Some(home) = &self.home else { return };
        if home.store.me().is_paused(self.now) {
            return;
        }
        let preferences = home.store.notifications();
        let (title, hidden) = match due {
            DueToastTarget::Reminder { .. } => ("Reminder", "A reminder is due"),
            DueToastTarget::SavedItem { .. } => ("Saved message", "A saved message is due"),
        };
        let body = if preferences.show_preview { truncate_chars(summary, MAX_PREVIEW_CHARS) } else { hidden.to_owned() };
        let item = match due {
            _ if home.connection != Connection::Online => "missed".to_owned(),
            DueToastTarget::Reminder { id, .. } => id.to_string(),
            DueToastTarget::SavedItem { message, .. } => message.to_string(),
        };
        let id = format!("rivet:{}:due:{item}", home.store.workspace().id);
        let sound = preferences.sound;
        self.notifications.notifier.show(Notice { group: id.clone(), id, title: title.to_owned(), body, target: None, allow_reply: false });
        if sound {
            self.notifications.notifier.play_sound();
        }
    }

    /// Dismisses active desktop notifications for `key` if one is currently shown.
    fn dismiss_conversation_notice(&mut self, key: NoticeKey) {
        if self.notifications.active.remove(&key).is_some() {
            self.notifications.notifier.dismiss_group(&conversation_group(key.workspace, key.channel, key.thread));
        }
    }

    /// Dismisses active desktop notifications for `channel` and any threads inside it.
    fn dismiss_channel_notices(&mut self, workspace: WorkspaceId, channel: ChannelId) {
        let matching: Vec<NoticeKey> =
            self.notifications.active.keys().copied().filter(|key| key.workspace == workspace && key.channel == channel).collect();
        for key in matching {
            self.dismiss_conversation_notice(key);
        }
    }

    /// Dismisses active desktop notifications for `channel`'s main timeline when the reader manually
    /// marks `channel` read.
    pub(crate) fn on_channel_marked_read(&mut self, channel: ChannelId) {
        if let Some(workspace) = self.home.as_ref().map(|home| home.store.workspace().id) {
            self.dismiss_conversation_notice(NoticeKey { workspace, channel, thread: None });
        }
    }

    // Optimistic notification settings

    /// Changes the workspace-wide default notification [`Level`] optimistically and syncs it via
    /// `notifications.set`, rolling back on server refusal.
    pub fn set_notification_level(&mut self, level: Level) {
        let Some(home) = &mut self.home else { return };
        if home.store.notifications().level == level {
            return;
        }
        let workspace = home.store.workspace().id;
        let pending_id = home.store.begin_notifications_level(level);
        self.backend.call(Set { level: Some(level), ..Set::default() }, move |app, answer| {
            apply_notifications_answer(app, workspace, pending_id, answer);
        });
    }

    /// Toggles followed-thread reply notifications optimistically and syncs via `notifications.set`.
    pub fn set_notification_thread_replies(&mut self, enabled: bool) {
        let Some(home) = &mut self.home else { return };
        if home.store.notifications().thread_replies == enabled {
            return;
        }
        let workspace = home.store.workspace().id;
        let pending_id = home.store.begin_notifications_thread_replies(enabled);
        self.backend.call(Set { thread_replies: Some(enabled), ..Set::default() }, move |app, answer| {
            apply_notifications_answer(app, workspace, pending_id, answer);
        });
    }

    /// Toggles message previews in desktop notifications optimistically and syncs via `notifications.set`.
    pub fn set_notification_show_preview(&mut self, enabled: bool) {
        let Some(home) = &mut self.home else { return };
        if home.store.notifications().show_preview == enabled {
            return;
        }
        let workspace = home.store.workspace().id;
        let pending_id = home.store.begin_notifications_show_preview(enabled);
        self.backend.call(Set { show_preview: Some(enabled), ..Set::default() }, move |app, answer| {
            apply_notifications_answer(app, workspace, pending_id, answer);
        });
    }

    /// Toggles the notification chime optimistically and syncs via `notifications.set`.
    pub fn set_notification_sound(&mut self, enabled: bool) {
        let Some(home) = &mut self.home else { return };
        if home.store.notifications().sound == enabled {
            return;
        }
        let workspace = home.store.workspace().id;
        let pending_id = home.store.begin_notifications_sound(enabled);
        self.backend.call(Set { sound: Some(enabled), ..Set::default() }, move |app, answer| {
            apply_notifications_answer(app, workspace, pending_id, answer);
        });
    }

    /// Plays the notification chime once when the person tests it in Preferences.
    pub fn test_notification_sound(&mut self) {
        self.notifications.notifier.play_sound();
    }

    /// Validates and adds the typed keyword to the workspace's keyword list optimistically.
    pub fn add_notification_keyword(&mut self) {
        let raw = self.notifications.keyword_input.text.clone();
        let current = match &self.home {
            Some(home) => home.store.notifications().keywords.clone(),
            None => return,
        };
        let mut candidate = current.clone();
        candidate.push(raw);
        let normalized = match notify::normalize_keywords(&candidate) {
            Ok(list) => list,
            Err(error) => {
                self.notifications.keyword_error = Some(error.message);
                return;
            }
        };
        if normalized.len() == current.len() {
            self.notifications.keyword_error = Some("That keyword is already in your list.".to_owned());
            return;
        }
        self.notifications.keyword_input = TextEdit::default();
        self.notifications.keyword_error = None;
        self.save_notification_keywords(normalized);
    }

    /// Removes the keyword at `index` from the workspace's keyword list optimistically.
    pub fn remove_notification_keyword(&mut self, index: usize) {
        let mut next = match &self.home {
            Some(home) => home.store.notifications().keywords.clone(),
            None => return,
        };
        if index >= next.len() {
            return;
        }
        next.remove(index);
        self.notifications.keyword_error = None;
        self.save_notification_keywords(next);
    }

    /// Commits a replacement keyword list optimistically via `notifications.set`.
    fn save_notification_keywords(&mut self, keywords: Vec<String>) {
        let Some(home) = &mut self.home else { return };
        let workspace = home.store.workspace().id;
        let pending_id = home.store.begin_notifications_keywords(keywords.clone());
        self.backend.call(Set { keywords: Some(keywords), ..Set::default() }, move |app, answer| {
            apply_notifications_answer(app, workspace, pending_id, answer);
        });
    }

    /// Changes `channel`'s per-channel notification [`ChannelLevel`] optimistically via
    /// `channels.setNotifications`, rolling back on server refusal.
    pub fn set_channel_notification_level(&mut self, channel: ChannelId, level: ChannelLevel) {
        let Some(home) = &mut self.home else { return };
        if home.store.channel(channel).is_none_or(|e| e.membership.notifications.level == level) {
            return;
        }
        let workspace = home.store.workspace().id;
        let Some(pending_id) = home.store.begin_channel_notification_level(channel, level) else { return };
        self.backend.call(SetChannel { channel, level: Some(level), mention_everyone: None }, move |app, answer| {
            if app.home.as_ref().is_none_or(|home| home.store.workspace().id != workspace) {
                return;
            }
            match answer {
                Ok(_) => {
                    if let Some(home) = &mut app.home {
                        home.store.finish_channel_notification_level(pending_id);
                    }
                }
                Err(error) => {
                    if let Some(home) = &mut app.home {
                        home.store.fail_pending(pending_id);
                    }
                    app.toast_error(error.message);
                }
            }
        });
    }

    /// Changes whether `@channel` and `@here` notify in `channel` optimistically via
    /// `channels.setNotifications`, rolling back on server refusal.
    pub fn set_channel_mention_everyone(&mut self, channel: ChannelId, mention_everyone: bool) {
        let Some(home) = &mut self.home else { return };
        if home.store.channel(channel).is_none_or(|e| e.membership.notifications.mention_everyone == mention_everyone) {
            return;
        }
        let workspace = home.store.workspace().id;
        let Some(pending_id) = home.store.begin_channel_mention_everyone(channel, mention_everyone) else { return };
        self.backend.call(SetChannel { channel, level: None, mention_everyone: Some(mention_everyone) }, move |app, answer| {
            if app.home.as_ref().is_none_or(|home| home.store.workspace().id != workspace) {
                return;
            }
            match answer {
                Ok(_) => {
                    if let Some(home) = &mut app.home {
                        home.store.finish_channel_mention_everyone(pending_id);
                    }
                }
                Err(error) => {
                    if let Some(home) = &mut app.home {
                        home.store.fail_pending(pending_id);
                    }
                    app.toast_error(error.message);
                }
            }
        });
    }

    // Do Not Disturb (pause and daily schedule)

    /// Pauses notifications for `duration` from [`App::now`], delegating to [`App::set_dnd_pause`].
    pub fn pause_notifications_for(&mut self, duration: SignedDuration) {
        if let Ok(until) = self.now.checked_add(duration) {
            self.set_dnd_pause(Update::Set(until));
        }
    }

    /// Pauses notifications until 9:00 AM tomorrow in [`App::zone`], delegating to
    /// [`App::set_dnd_pause`].
    pub fn pause_notifications_until_tomorrow(&mut self) {
        let until = profile::tomorrow_morning(self.now, &self.zone);
        self.set_dnd_pause(Update::Set(until));
    }

    /// Pauses notifications until `until` via [`App::set_dnd_pause`].
    pub fn pause_notifications_until(&mut self, until: Timestamp) {
        self.set_dnd_pause(Update::Set(until));
    }

    /// Opens or closes the inline custom pause editor inside Preferences > Notifications.
    pub fn toggle_custom_pause(&mut self, tx: &mut Tx) {
        self.notifications.custom_pause_open = !self.notifications.custom_pause_open;
        self.notifications.custom_pause_error = None;
        if self.notifications.custom_pause_open {
            self.notifications.custom_pause_input = TextEdit::default();
            tx.focus_when_shown("dnd-custom-input", false);
        }
    }

    /// Parses [`NotificationsState::custom_pause_input`] and applies a custom pause.
    pub fn submit_custom_pause(&mut self) {
        let raw = self.notifications.custom_pause_input.text.clone();
        match parse_custom_pause(&raw, self.now, &self.zone) {
            Ok(until) => {
                self.notifications.custom_pause_input = TextEdit::default();
                self.set_dnd_pause(Update::Set(until));
            }
            Err(message) => {
                self.notifications.custom_pause_error = Some(message.to_owned());
            }
        }
    }

    /// Ends an active ad-hoc pause immediately via [`App::set_dnd_pause`].
    pub fn resume_notifications(&mut self) {
        if self.home.as_ref().is_none_or(|home| home.store.me().paused_until.is_none()) {
            return;
        }
        self.set_dnd_pause(Update::Clear);
    }

    /// Enables or disables the daily Do Not Disturb schedule optimistically via `members.setDnd`.
    pub fn toggle_dnd_schedule(&mut self, enabled: bool) {
        self.notifications.schedule_error = None;
        if enabled {
            let start = parse_local_time(&self.notifications.schedule_start.text).unwrap_or(DEFAULT_SCHEDULE_START);
            let end = parse_local_time(&self.notifications.schedule_end.text).unwrap_or(DEFAULT_SCHEDULE_END);
            let days =
                if self.notifications.schedule_days.is_empty() { ALL_WEEKDAYS.to_vec() } else { self.notifications.schedule_days.clone() };
            let schedule = DndSchedule { start, end, days };
            self.apply_dnd_schedule(Some(schedule));
        } else {
            self.apply_dnd_schedule(None);
        }
    }

    /// Toggles `day` in the daily schedule weekday list and saves immediately when the schedule is
    /// active and at least one day remains selected.
    pub fn toggle_dnd_schedule_day(&mut self, day: Weekday) {
        if let Some(pos) = self.notifications.schedule_days.iter().position(|&d| d == day) {
            if self.notifications.schedule_days.len() == 1 {
                self.notifications.schedule_error = Some("Pick at least one day for the schedule.".to_owned());
                return;
            }
            self.notifications.schedule_days.remove(pos);
        } else {
            self.notifications.schedule_days.push(day);
            self.notifications.schedule_days.sort_unstable();
        }
        self.notifications.schedule_error = None;
        if self.home.as_ref().is_some_and(|home| home.store.me().dnd_schedule.is_some()) {
            self.save_dnd_schedule();
        }
    }

    /// Validates the schedule time fields and weekday list, then saves via `members.setDnd`.
    pub fn save_dnd_schedule(&mut self) {
        let start = match parse_local_time(&self.notifications.schedule_start.text) {
            Ok(t) => t,
            Err(msg) => {
                self.notifications.schedule_error = Some(msg.to_owned());
                return;
            }
        };
        let end = match parse_local_time(&self.notifications.schedule_end.text) {
            Ok(t) => t,
            Err(msg) => {
                self.notifications.schedule_error = Some(msg.to_owned());
                return;
            }
        };
        if start == end {
            self.notifications.schedule_error = Some("Start and end times must be different.".to_owned());
            return;
        }
        if self.notifications.schedule_days.is_empty() {
            self.notifications.schedule_error = Some("Pick at least one day for the schedule.".to_owned());
            return;
        }
        let mut days = self.notifications.schedule_days.clone();
        days.sort_unstable();
        days.dedup();
        self.notifications.schedule_days = days.clone();
        self.notifications.schedule_start = TextEdit::new(format_24h_time(start));
        self.notifications.schedule_end = TextEdit::new(format_24h_time(end));
        self.notifications.schedule_error = None;
        self.apply_dnd_schedule(Some(DndSchedule { start, end, days }));
    }

    /// Commits `schedule` optimistically via `members.setDnd` using [`MemberPatch`], and ensures
    /// the member's profile carries this device's IANA time zone when none is stored yet so the
    /// schedule takes effect.
    fn apply_dnd_schedule(&mut self, schedule: Option<DndSchedule>) {
        let iana = self.zone.iana_name().map(str::to_owned);
        let Some(home) = &mut self.home else { return };
        let workspace = home.store.workspace().id;
        let me = home.store.me().id;
        let need_tz = schedule.is_some() && home.store.me().time_zone.is_none();
        let tz_pending = if need_tz && let Some(tz_name) = iana {
            home.store
                .begin_member_update(me, MemberPatch { time_zone: Some(Some(tz_name.clone())), ..MemberPatch::default() })
                .map(|id| (id, tz_name))
        } else {
            None
        };

        let Some(pending_id) =
            home.store.begin_member_update(me, MemberPatch { dnd_schedule: Some(schedule.clone()), ..MemberPatch::default() })
        else {
            if let Some((tz_id, _)) = tz_pending {
                home.store.fail_pending(tz_id);
            }
            return;
        };
        self.notifications.schedule_synced = Some((workspace, schedule.clone()));

        if let Some((tz_id, tz_name)) = tz_pending {
            self.backend.call(UpdateProfile { time_zone: Some(tz_name), ..UpdateProfile::default() }, move |app, answer| {
                if app.home.as_ref().is_none_or(|home| home.store.workspace().id != workspace) {
                    return;
                }
                match answer {
                    Ok(member) => {
                        if let Some(home) = &mut app.home {
                            home.store.finish_member_update(tz_id, member);
                        }
                    }
                    Err(_) => {
                        if let Some(home) = &mut app.home {
                            home.store.fail_pending(tz_id);
                        }
                    }
                }
            });
        }

        let update = match schedule {
            Some(s) => Update::Set(s),
            None => Update::Clear,
        };
        self.backend.call(SetDnd { pause_until: Update::Keep, schedule: update }, move |app, answer| {
            let failed = answer.is_err();
            profile::apply_member_answer(app, workspace, pending_id, answer);
            if failed
                && let Some(home) = &app.home
                && home.store.workspace().id == workspace
            {
                let confirmed = home.store.me().dnd_schedule.clone();
                app.notifications.sync_schedule_editor(workspace, confirmed.as_ref());
            }
        });
        self.changed();
    }

    /// Opens the operating system's notification settings page when supported, or shows a notice.
    pub fn open_system_notification_settings(&mut self) {
        if let Err(message) = self.notifications.notifier.open_system_settings() {
            self.toast_error(message);
        }
    }

    /// Mutable access to the keyword text input in Preferences > Notifications.
    pub fn notification_keyword_input(&mut self) -> &mut TextEdit {
        &mut self.notifications.keyword_input
    }

    /// Mutable access to the custom pause text input in Preferences > Notifications.
    pub fn dnd_custom_input(&mut self) -> &mut TextEdit {
        &mut self.notifications.custom_pause_input
    }

    /// Mutable access to the daily schedule start-time input in Preferences > Notifications.
    pub fn dnd_schedule_start(&mut self) -> &mut TextEdit {
        &mut self.notifications.schedule_start
    }

    /// Mutable access to the daily schedule end-time input in Preferences > Notifications.
    pub fn dnd_schedule_end(&mut self) -> &mut TextEdit {
        &mut self.notifications.schedule_end
    }
}

/// Settles an optimistic `notifications.set` mutation on `workspace`, rolling back with a toast
/// when the server refuses.
fn apply_notifications_answer(
    app: &mut App,
    workspace: WorkspaceId,
    pending_id: PendingId,
    answer: Result<notify::Preferences, rivet_core::ApiError>,
) {
    if app.home.as_ref().is_none_or(|home| home.store.workspace().id != workspace) {
        return;
    }
    match answer {
        Ok(_) => {
            if let Some(home) = &mut app.home {
                home.store.finish_notifications(pending_id);
            }
        }
        Err(error) => {
            if let Some(home) = &mut app.home {
                home.store.fail_pending(pending_id);
            }
            app.toast_error(error.message);
        }
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for Do Not Disturb time parsing, tomorrow calculation, and pause summaries.

    use rivet_core::member::Status;
    use rivet_core::samples;

    use super::*;

    /// A status that pauses notifications is named as the reason, with its own end and never with
    /// the end of a schedule that isn't active.
    #[test]
    fn pause_from_a_status_is_named_with_its_own_end() {
        let utc = TimeZone::UTC;
        let now: Timestamp = "2026-06-15T14:00:00Z".parse().unwrap();
        let status = Status { emoji: "palm_tree".into(), text: "Holiday".into(), until: None, pause_notifications: true };
        let night =
            DndSchedule { start: Time::new(22, 0, 0, 0).unwrap(), end: Time::new(8, 0, 0, 0).unwrap(), days: ALL_WEEKDAYS.to_vec() };
        let mut member = Member { status: Some(status.clone()), dnd_schedule: Some(night), ..samples::member() };
        assert_eq!(pause_summary(&member, now, &utc).as_deref(), Some("Notifications paused by status"));
        assert_eq!(sidebar_pause_label(&member, now, &utc).as_deref(), Some("Paused by your status"));

        member.status = Some(Status { until: Some("2026-06-15T17:00:00Z".parse().unwrap()), ..status.clone() });
        assert_eq!(pause_summary(&member, now, &utc).as_deref(), Some("Notifications paused by status until 5:00 PM"));
        assert_eq!(sidebar_pause_label(&member, now, &utc).as_deref(), Some("Paused until 5:00 PM"));

        member.status = Some(Status { pause_notifications: false, ..status });
        assert_eq!(sidebar_pause_label(&member, now, &utc), None);
    }

    /// Checks parsing of 24-hour and 12-hour local clock strings.
    #[test]
    fn parse_local_time_accepts_24h_and_12h_formats() {
        assert_eq!(parse_local_time("22:00").unwrap(), Time::new(22, 0, 0, 0).unwrap());
        assert_eq!(parse_local_time("8:05").unwrap(), Time::new(8, 5, 0, 0).unwrap());
        assert_eq!(parse_local_time("9:30 AM").unwrap(), Time::new(9, 30, 0, 0).unwrap());
        assert_eq!(parse_local_time("12:00 am").unwrap(), Time::new(0, 0, 0, 0).unwrap());
        assert_eq!(parse_local_time("12:00 pm").unwrap(), Time::new(12, 0, 0, 0).unwrap());
        assert_eq!(parse_local_time("5 pm").unwrap(), Time::new(17, 0, 0, 0).unwrap());
        assert!(parse_local_time("25:00").is_err());
        assert!(parse_local_time("10:70").is_err());
        assert!(parse_local_time("").is_err());
    }

    /// Checks parsing custom durations and local clock times (rolling earlier times to tomorrow).
    #[test]
    fn parse_custom_pause_handles_durations_and_clock_times() {
        let utc = TimeZone::UTC;
        let now: Timestamp = "2026-06-15T14:00:00Z".parse().unwrap();

        assert_eq!(parse_custom_pause("30m", now, &utc).unwrap(), "2026-06-15T14:30:00Z".parse::<Timestamp>().unwrap());
        assert_eq!(parse_custom_pause("2h 15m", now, &utc).unwrap(), "2026-06-15T16:15:00Z".parse::<Timestamp>().unwrap());
        assert_eq!(parse_custom_pause("17:30", now, &utc).unwrap(), "2026-06-15T17:30:00Z".parse::<Timestamp>().unwrap());
        // Earlier than 14:00 today -> rolls forward to 09:00 tomorrow.
        assert_eq!(parse_custom_pause("09:00", now, &utc).unwrap(), "2026-06-16T09:00:00Z".parse::<Timestamp>().unwrap());
        assert_eq!(profile::tomorrow_morning(now, &utc), "2026-06-16T09:00:00Z".parse::<Timestamp>().unwrap());
        assert!(parse_custom_pause("0m", now, &utc).is_err());
        assert!(parse_custom_pause("90d", now, &utc).is_err());
    }
}
