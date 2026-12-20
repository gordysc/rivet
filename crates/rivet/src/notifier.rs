//! Platform bridge for desktop notifications, sound playback, app icon badges, and the system tray.
//!
//! All operating-system calls stay behind the [`Notifier`] trait so tests run deterministically
//! against [`FakeNotifier`] and headless snapshots stay completely silent via [`NullNotifier`].
//!
//! [`SystemNotifier`] uses Rune's own platform integrations:
//! - **Notifications:** `rune-notify` (`org.freedesktop.Notifications` and the XDG Notification
//!   portal over D-Bus on Linux, `UNUserNotificationCenter` on macOS, and Windows toast
//!   notifications under an `AppUserModelID` on Windows).
//! - **Tray:** `rune::Tray` (StatusNotifierItem and `com.canonical.dbusmenu` on Linux,
//!   `NSStatusBar` / `NSStatusItem` on macOS, and `Shell_NotifyIcon` on Windows).
//! - **Badge:** `rune::WindowHandle::set_taskbar` (`com.canonical.Unity.LauncherEntry` on Linux,
//!   Dock tile count on macOS, taskbar overlay icon on Windows) plus window title counts.
//! - **Sound:** [`crate::sound::SoundPlayer`] on a background Tokio blocking thread.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use rivet_core::{ChannelId, EventSeq, MessageId, WorkspaceId};
use rune::{Taskbar, Tray, TrayEvent, TrayIcon, TrayItem, TraySpec, WindowHandle};
use rune_notify::{Click, Identity, Notification, Permission};
use tokio::runtime::Handle;

use crate::backend::Window;
use crate::launch::APP_ID;
use crate::sound::SoundPlayer;

/// Action ID attached to inline-reply inputs on desktop notifications (macOS and Windows).
const ACTION_REPLY: &str = "reply";
/// Tray menu item ID for bringing the Rivet window forward.
const TRAY_OPEN: &str = "open";
/// Tray menu item ID for pausing or resuming notifications.
const TRAY_PAUSE: &str = "pause";
/// Tray menu item ID for quitting Rivet.
const TRAY_QUIT: &str = "quit";
/// Disabled informational tray menu item ID showing the unread mention count.
const TRAY_STATUS: &str = "status";

/// Info key encoding the target workspace UUID inside a system notification.
const INFO_WORKSPACE: &str = "w";
/// Info key encoding the target channel UUID inside a system notification.
const INFO_CHANNEL: &str = "c";
/// Info key encoding the optional target thread root message UUID inside a system notification.
const INFO_THREAD: &str = "t";
/// Info key encoding the target message UUID inside a system notification.
const INFO_MESSAGE: &str = "m";
/// Info key encoding the target message sequence number inside a system notification.
const INFO_SEQ: &str = "s";

/// Whether desktop notifications can be delivered on this computer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Availability {
    /// Still probing the operating system's notification service.
    #[default]
    Checking,
    /// Desktop notifications can be posted.
    Available,
    /// Desktop notifications are blocked or turned off in system settings.
    Denied,
    /// No notification service answered (or the app is running unbundled on macOS).
    Unavailable,
}

/// Conversation and message targeted by a desktop notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Target {
    /// Workspace that holds the message.
    pub workspace: WorkspaceId,
    /// Channel containing the message.
    pub channel: ChannelId,
    /// Thread root message ID when the notification is for a thread reply.
    pub thread: Option<MessageId>,
    /// The specific message that triggered the notification.
    pub message: MessageId,
    /// Event sequence number of `message`, used to load history around it on click.
    pub seq: EventSeq,
}

/// One desktop notification ready to hand to the operating system.
///
/// [`fmt::Debug`] redacts [`body`](Self::body) so message text never reaches logs.
#[derive(Clone, PartialEq, Eq)]
pub struct Notice {
    /// Stable identifier; posting again with the same ID replaces the previous banner in place.
    pub id: String,
    /// Conversation group key so marking a conversation read removes all its notifications.
    pub group: String,
    /// Short heading, such as the sender and channel name.
    pub title: String,
    /// Preview text or a generic summary when message previews are turned off.
    pub body: String,
    /// Destination opened on click or answered by an inline reply, if tied to a message.
    pub target: Option<Target>,
    /// Whether the system may show an inline reply field on platforms that support it.
    pub allow_reply: bool,
}

impl fmt::Debug for Notice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print `body` so message text cannot reach logs or crash dumps.
        f.debug_struct("Notice")
            .field("id", &self.id)
            .field("group", &self.group)
            .field("title", &self.title)
            .field("body_len", &self.body.len())
            .field("target", &self.target)
            .field("allow_reply", &self.allow_reply)
            .finish()
    }
}

/// Unread count and pause state mirrored into the app icon badge, window title, and system tray.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ShellState {
    /// Total unread mentions across unmuted channels (`0` clears badges).
    pub unread_mentions: u32,
    /// Whether notifications are currently paused (Do Not Disturb).
    pub paused: bool,
    /// Whether a workspace is open (enables pausing from the tray menu).
    pub signed_in: bool,
}

/// User actions arriving asynchronously from desktop notifications or the system tray.
///
/// [`fmt::Debug`] redacts [`Reply::text`](Self::Reply) so message text never reaches logs.
#[derive(Clone, PartialEq, Eq)]
pub enum SystemEvent {
    /// The user clicked a desktop notification to view its conversation.
    OpenNotice {
        /// Conversation and message to reveal.
        target: Target,
        /// Optional Wayland/X11 activation token from the notification server.
        activation_token: Option<String>,
    },
    /// The user submitted an inline reply from a desktop notification.
    Reply {
        /// Conversation the reply belongs to.
        target: Target,
        /// Text typed into the notification's reply field.
        text: String,
    },
    /// The user clicked the tray icon or chose "Open Rivet".
    OpenWindow {
        /// Optional Wayland/X11 activation token from the tray host.
        activation_token: Option<String>,
    },
    /// The user chose "Pause notifications" or "Resume notifications" from the tray menu.
    TogglePause,
    /// The user chose "Quit" from the tray menu.
    Quit,
    /// The operating system reported a new notification service availability state.
    AvailabilityChanged(Availability),
}

impl fmt::Debug for SystemEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OpenNotice { target, activation_token } => {
                f.debug_struct("OpenNotice").field("target", target).field("has_token", &activation_token.is_some()).finish()
            }
            Self::Reply { target, text } => {
                // Omit reply text so message bodies never enter logs.
                f.debug_struct("Reply").field("target", target).field("text_len", &text.len()).finish()
            }
            Self::OpenWindow { activation_token } => f.debug_struct("OpenWindow").field("has_token", &activation_token.is_some()).finish(),
            Self::TogglePause => f.write_str("TogglePause"),
            Self::Quit => f.write_str("Quit"),
            Self::AvailabilityChanged(status) => f.debug_tuple("AvailabilityChanged").field(status).finish(),
        }
    }
}

/// Platform interface for desktop notifications, chime sound, badges, and the system tray.
///
/// Implementations must never block the UI thread; slow or IPC calls belong on a worker thread.
pub trait Notifier: Send {
    /// Current availability of desktop notifications on this computer.
    fn availability(&self) -> Availability;
    /// Shows `notice`, replacing any existing notification with the same [`Notice::id`].
    fn show(&mut self, notice: Notice);
    /// Removes all delivered notifications belonging to `group`.
    fn dismiss_group(&mut self, group: &str);
    /// Removes a single delivered notification with `id`.
    fn dismiss(&mut self, id: &str);
    /// Plays Rivet's short notification sound off the UI thread.
    fn play_sound(&mut self);
    /// Mirrors unread count and pause status into the taskbar/Dock badge and system tray.
    fn sync_shell(&mut self, state: ShellState);
    /// Brings Rivet's main window forward, using `activation_token` on Wayland/X11 when supplied.
    fn bring_to_front(&mut self, activation_token: Option<&str>);
    /// Opens the operating system's notification settings page, when supported.
    ///
    /// # Errors
    ///
    /// Returns a human-readable sentence when the platform has no shared settings page or opening
    /// it failed.
    fn open_system_settings(&mut self) -> Result<(), String>;
    /// Whether [`Self::open_system_settings`] is available on this platform.
    fn supports_system_settings(&self) -> bool {
        false
    }
    /// Quits the application (invoked when the user picks "Quit" in the tray menu).
    fn quit(&mut self) {}
}

/// Formats the main window title with the unread mention count when non-zero.
#[must_use]
pub fn window_title(unread_mentions: u32) -> String {
    if unread_mentions == 0 {
        "Rivet".to_owned()
    } else if unread_mentions > 99 {
        "(99+) Rivet".to_owned()
    } else {
        format!("({unread_mentions}) Rivet")
    }
}

/// Formats a concise count string for the tray title, or empty when there are no unread mentions.
#[must_use]
pub fn tray_title(state: ShellState) -> String {
    if state.unread_mentions == 0 {
        String::new()
    } else if state.unread_mentions > 99 {
        "99+".to_owned()
    } else {
        state.unread_mentions.to_string()
    }
}

/// Formats the tray icon tooltip describing unread mentions and Do Not Disturb status.
#[must_use]
pub fn tray_tooltip(state: ShellState) -> String {
    let mentions = match state.unread_mentions {
        0 => None,
        1 => Some("1 unread mention".to_owned()),
        n if n > 99 => Some("99+ unread mentions".to_owned()),
        n => Some(format!("{n} unread mentions")),
    };
    match (mentions, state.paused) {
        (Some(count), true) => format!("Rivet — {count} (notifications paused)"),
        (Some(count), false) => format!("Rivet — {count}"),
        (None, true) => "Rivet — Notifications paused".to_owned(),
        (None, false) => "Rivet".to_owned(),
    }
}

/// Builds the tray context menu reflecting the unread mention count and pause state.
#[must_use]
pub fn tray_menu_items(state: ShellState) -> Vec<TrayItem> {
    let mut items = Vec::with_capacity(5);
    if state.unread_mentions > 0 {
        let label = match state.unread_mentions {
            1 => "1 unread mention".to_owned(),
            n if n > 99 => "99+ unread mentions".to_owned(),
            n => format!("{n} unread mentions"),
        };
        items.push(TrayItem::action(TRAY_STATUS, label).enabled(false));
        items.push(TrayItem::Separator);
    }
    items.push(TrayItem::action(TRAY_OPEN, "Open Rivet"));
    let pause_label = if state.paused { "Resume notifications" } else { "Pause notifications" };
    items.push(TrayItem::action(TRAY_PAUSE, pause_label).enabled(state.signed_in));
    items.push(TrayItem::Separator);
    items.push(TrayItem::action(TRAY_QUIT, "Quit"));
    items
}

/// Formats the screen-reader description attached to a taskbar or Dock count badge.
#[must_use]
fn badge_description(count: u32) -> String {
    match count {
        0 => String::new(),
        1 => "1 unread mention".to_owned(),
        n => format!("{n} unread mentions"),
    }
}

/// Maps `rune_notify::Permission` to Rivet's [`Availability`].
#[must_use]
pub fn availability_from_permission(permission: Permission) -> Availability {
    match permission {
        Permission::Allowed | Permission::Provisional => Availability::Available,
        Permission::Denied => Availability::Denied,
        // macOS reports `NotDetermined` before the first notification prompts the user; treat
        // that as ready to post so the first notification can ask cleanly.
        Permission::NotDetermined => {
            if cfg!(target_os = "macos") {
                Availability::Available
            } else {
                Availability::Checking
            }
        }
        _ => Availability::Unavailable,
    }
}

/// Encodes `notice` into a `rune_notify::Notification` with target routing metadata.
#[must_use]
fn to_rune_notification(notice: &Notice) -> Notification {
    // Always keep OS default sound off because Rivet plays its own synthesized chime.
    let mut built = Notification::new(&notice.id, &notice.title).body(&notice.body).group(&notice.group).sound(false);
    if let Some(target) = notice.target {
        built = built
            .info(INFO_WORKSPACE, target.workspace.to_string())
            .info(INFO_CHANNEL, target.channel.to_string())
            .info(INFO_MESSAGE, target.message.to_string())
            .info(INFO_SEQ, target.seq.0.to_string());
        if let Some(thread) = target.thread {
            built = built.info(INFO_THREAD, thread.to_string());
        }
    }
    if notice.allow_reply {
        // Shown on macOS and Windows; `rune-notify` omits inline text inputs on Linux.
        built = built.reply(ACTION_REPLY, "Reply…", "Send");
    }
    built
}

/// Parses a `rune_notify::Click` back into a [`SystemEvent`], returning `None` for malformed data.
///
/// A notification that isn't about a message, such as a due reminder, only opens the window.
#[must_use]
pub fn parse_click_event(click: &Click) -> Option<SystemEvent> {
    let Some(workspace) = click.get(INFO_WORKSPACE) else {
        return Some(SystemEvent::OpenWindow { activation_token: click.activation_token().map(str::to_owned) });
    };
    let workspace = workspace.parse::<WorkspaceId>().ok()?;
    let channel = click.get(INFO_CHANNEL)?.parse::<ChannelId>().ok()?;
    let message = click.get(INFO_MESSAGE)?.parse::<MessageId>().ok()?;
    let seq = click.get(INFO_SEQ)?.parse::<i64>().ok().map(EventSeq)?;
    let thread = match click.get(INFO_THREAD) {
        Some(raw) => Some(raw.parse::<MessageId>().ok()?),
        None => None,
    };
    let target = Target { workspace, channel, thread, message, seq };
    if click.action() == Some(ACTION_REPLY) {
        let text = click.input(ACTION_REPLY)?.to_owned();
        return Some(SystemEvent::Reply { target, text });
    }
    Some(SystemEvent::OpenNotice { target, activation_token: click.activation_token().map(str::to_owned) })
}

/// Converts a [`TrayEvent`] into a [`SystemEvent`] for [`crate::app::App`], if actionable.
#[must_use]
pub fn parse_tray_event(event: &TrayEvent) -> Option<SystemEvent> {
    match event {
        TrayEvent::Activate { token } => Some(SystemEvent::OpenWindow { activation_token: token.clone() }),
        TrayEvent::Menu(id) => match id.as_str() {
            TRAY_OPEN => Some(SystemEvent::OpenWindow { activation_token: None }),
            TRAY_PAUSE => Some(SystemEvent::TogglePause),
            TRAY_QUIT => Some(SystemEvent::Quit),
            _ => None,
        },
        _ => None,
    }
}

/// Silent no-op [`Notifier`] used by headless snapshots and demos so no desktop OS API is touched.
#[derive(Debug)]
pub struct NullNotifier {
    /// Availability reported to Preferences (defaults to [`Availability::Available`]).
    availability: Availability,
}

impl Default for NullNotifier {
    fn default() -> Self {
        Self { availability: Availability::Available }
    }
}

impl NullNotifier {
    /// Creates a silent no-op notifier reporting `availability`.
    #[must_use]
    pub const fn with_availability(availability: Availability) -> Self {
        Self { availability }
    }
}

impl Notifier for NullNotifier {
    fn availability(&self) -> Availability {
        self.availability
    }

    fn show(&mut self, _notice: Notice) {}

    fn dismiss_group(&mut self, _group: &str) {}

    fn dismiss(&mut self, _id: &str) {}

    fn play_sound(&mut self) {}

    fn sync_shell(&mut self, _state: ShellState) {}

    fn bring_to_front(&mut self, _activation_token: Option<&str>) {}

    fn open_system_settings(&mut self) -> Result<(), String> {
        Err("System notification settings aren't available in headless mode.".to_owned())
    }
}

/// Recorded calls inspected by unit and integration tests using [`FakeNotifier`].
#[derive(Debug, Default)]
pub struct FakeLog {
    /// Availability reported by [`FakeNotifier`].
    pub availability: Availability,
    /// Whether [`FakeNotifier::supports_system_settings`] returns `true`.
    pub supports_system_settings: bool,
    /// Every notification ever posted, in call order.
    pub posted: Vec<Notice>,
    /// Currently active notifications keyed by [`Notice::id`].
    pub active: HashMap<String, Notice>,
    /// Every group passed to [`Notifier::dismiss_group`], in call order.
    pub dismissed_groups: Vec<String>,
    /// Every ID passed to [`Notifier::dismiss`], in call order.
    pub dismissed_ids: Vec<String>,
    /// Total number of chimes triggered via [`Notifier::play_sound`].
    pub sounds_played: usize,
    /// Latest [`ShellState`] sent to [`Notifier::sync_shell`].
    pub shell: ShellState,
    /// Every [`Notifier::bring_to_front`] call with its optional activation token.
    pub brought_to_front: Vec<Option<String>>,
    /// Number of times [`Notifier::open_system_settings`] was called.
    pub settings_opened: usize,
    /// Whether [`Notifier::quit`] was called.
    pub quit_requested: bool,
}

/// Shared handle to a [`FakeNotifier`]'s recorded log so tests can inspect calls after passing
/// ownership of the notifier to [`crate::app::App`].
#[derive(Clone, Debug)]
pub struct FakeHandle {
    /// Interior-mutable call log shared between the test and [`FakeNotifier`].
    log: Arc<Mutex<FakeLog>>,
}

impl FakeHandle {
    /// Runs `f` with a read-only lock on the recorded [`FakeLog`].
    pub fn inspect<R>(&self, f: impl FnOnce(&FakeLog) -> R) -> R {
        let guard = self.log.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&guard)
    }

    /// Runs `f` with a mutable lock on the recorded [`FakeLog`].
    pub fn mutate<R>(&self, f: impl FnOnce(&mut FakeLog) -> R) -> R {
        let mut guard = self.log.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut guard)
    }
}

/// Deterministic in-memory [`Notifier`] for tests.
#[derive(Debug)]
pub struct FakeNotifier {
    /// Shared log mutated on every trait call.
    log: Arc<Mutex<FakeLog>>,
}

impl FakeNotifier {
    /// Creates a new fake notifier reporting [`Availability::Available`] and returns it paired
    /// with its inspection [`FakeHandle`].
    #[must_use]
    pub fn new() -> (Self, FakeHandle) {
        let log = Arc::new(Mutex::new(FakeLog { availability: Availability::Available, ..FakeLog::default() }));
        (Self { log: Arc::clone(&log) }, FakeHandle { log })
    }
}

impl Notifier for FakeNotifier {
    fn availability(&self) -> Availability {
        self.log.lock().unwrap_or_else(std::sync::PoisonError::into_inner).availability
    }

    fn show(&mut self, notice: Notice) {
        let mut log = self.log.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        log.active.insert(notice.id.clone(), notice.clone());
        log.posted.push(notice);
    }

    fn dismiss_group(&mut self, group: &str) {
        let mut log = self.log.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        log.dismissed_groups.push(group.to_owned());
        log.active.retain(|_, notice| notice.group != group);
    }

    fn dismiss(&mut self, id: &str) {
        let mut log = self.log.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        log.dismissed_ids.push(id.to_owned());
        log.active.remove(id);
    }

    fn play_sound(&mut self) {
        self.log.lock().unwrap_or_else(std::sync::PoisonError::into_inner).sounds_played += 1;
    }

    fn sync_shell(&mut self, state: ShellState) {
        self.log.lock().unwrap_or_else(std::sync::PoisonError::into_inner).shell = state;
    }

    fn bring_to_front(&mut self, activation_token: Option<&str>) {
        self.log.lock().unwrap_or_else(std::sync::PoisonError::into_inner).brought_to_front.push(activation_token.map(str::to_owned));
    }

    fn open_system_settings(&mut self) -> Result<(), String> {
        let mut log = self.log.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        log.settings_opened += 1;
        if log.supports_system_settings { Ok(()) } else { Err("System notification settings aren't supported here.".to_owned()) }
    }

    fn supports_system_settings(&self) -> bool {
        self.log.lock().unwrap_or_else(std::sync::PoisonError::into_inner).supports_system_settings
    }

    fn quit(&mut self) {
        self.log.lock().unwrap_or_else(std::sync::PoisonError::into_inner).quit_requested = true;
    }
}

/// Live OS-backed [`Notifier`] for desktop runs (Linux, macOS, and Windows).
pub struct SystemNotifier {
    /// Background Tokio runtime for blocking Windows WinRT toast calls off the UI thread.
    #[cfg(target_os = "windows")]
    runtime: Handle,
    /// Shared handle back to the live Rune window for raising, activating, and quitting.
    app_handle: Window,
    /// Live native window handle populated by `App::on_window` for taskbar/Dock badges.
    window_handle: Arc<Mutex<Option<WindowHandle>>>,
    /// Synthesized chime player running on the background runtime.
    sound: SoundPlayer,
    /// Latest known notification service availability, updated asynchronously from the OS.
    availability: Arc<Mutex<Availability>>,
    /// Live system tray handle, or `None` when the platform has no tray host or creation failed.
    tray: Option<Tray>,
    /// Last [`ShellState`] pushed to the tray and taskbar so unchanged updates skip IPC.
    last_shell: Option<ShellState>,
}

impl SystemNotifier {
    /// Initializes desktop notifications, registers click/permission listeners, and creates the
    /// system tray icon.
    ///
    /// Never blocks the calling thread on D-Bus or IPC. On macOS, call this on the main thread
    /// before `rune::App::run` so both `UNUserNotificationCenter` and `NSStatusBar` attach cleanly.
    #[must_use]
    pub fn start(runtime: Handle, app_handle: Window, window_handle: Arc<Mutex<Option<WindowHandle>>>) -> Self {
        let identity = Identity::new(APP_ID, "Rivet").icon_name(APP_ID);
        if let Err(error) = rune_notify::register(&identity) {
            tracing::warn!(%error, "couldn't register desktop notification identity");
        }

        let availability = Arc::new(Mutex::new(Availability::Checking));

        // Route notification clicks and inline replies back onto the Rune UI thread.
        let click_window = Arc::clone(&app_handle);
        rune_notify::on_click(move |click| {
            let Some(event) = parse_click_event(&click) else { return };
            deliver_system_event(&click_window, event);
        });

        // Observe live permission / daemon readiness changes (such as a Linux notification daemon
        // starting or restarting after launch).
        let perm_slot = Arc::clone(&availability);
        let perm_window = Arc::clone(&app_handle);
        rune_notify::on_permission_change(move |perm| {
            let next = availability_from_permission(perm);
            *perm_slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = next;
            deliver_system_event(&perm_window, SystemEvent::AvailabilityChanged(next));
        });

        // Start Linux's background D-Bus probe immediately without blocking startup.
        rune_notify::prepare();

        // Query initial permission asynchronously so Preferences displays the real status.
        let init_slot = Arc::clone(&availability);
        let init_window = Arc::clone(&app_handle);
        rune_notify::permission(move |perm| {
            let next = availability_from_permission(perm);
            *init_slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = next;
            deliver_system_event(&init_window, SystemEvent::AvailabilityChanged(next));
        });

        let tray = create_tray(&app_handle);
        let sound = SoundPlayer::new(runtime.clone());

        Self {
            #[cfg(target_os = "windows")]
            runtime,
            app_handle,
            window_handle,
            sound,
            availability,
            tray,
            last_shell: None,
        }
    }

    /// Whether a system tray icon was successfully created for this session.
    #[must_use]
    pub const fn has_tray(&self) -> bool {
        self.tray.is_some()
    }
}

/// Dispatches a [`SystemEvent`] onto the Rune UI thread once the window handle is bound.
fn deliver_system_event(window: &Window, event: SystemEvent) {
    if let Some(handle) = window.get() {
        handle.update(move |app, tx| {
            app.handle_system_event(event, tx);
        });
    }
}

/// Builds the platform system tray icon with Rivet's bundled logo and initial menu.
fn create_tray(app_handle: &Window) -> Option<Tray> {
    let logo = include_bytes!("../../../packaging/icons/256.png").as_slice();
    let icon = match TrayIcon::from_png_resized(logo, 32) {
        Ok(icon) => icon,
        Err(error) => {
            tracing::warn!(%error, "couldn't decode tray icon");
            return None;
        }
    };
    let initial = ShellState::default();
    let spec = TraySpec::new(APP_ID, "Rivet", icon).icon_name(APP_ID).tooltip(tray_tooltip(initial)).menu(tray_menu_items(initial));
    let window = Arc::clone(app_handle);
    match Tray::new(spec, move |event| {
        if let Some(system_event) = parse_tray_event(&event) {
            deliver_system_event(&window, system_event);
        }
    }) {
        Ok(tray) => Some(tray),
        Err(error) => {
            tracing::debug!(%error, "system tray unavailable");
            None
        }
    }
}

impl Notifier for SystemNotifier {
    fn availability(&self) -> Availability {
        *self.availability.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn show(&mut self, notice: Notice) {
        let built = to_rune_notification(&notice);
        // On Windows, toast COM/WinRT calls can briefly block; offload them to the blocking pool.
        // On Linux, `rune_notify::post` already enqueues onto its own D-Bus thread without
        // blocking; on macOS it schedules async `UNUserNotificationCenter` delivery directly.
        #[cfg(target_os = "windows")]
        {
            self.runtime.spawn_blocking(move || {
                let _ = rune_notify::post(&built);
            });
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = rune_notify::post(&built);
        }
    }

    fn dismiss_group(&mut self, group: &str) {
        let group = group.to_owned();
        #[cfg(target_os = "windows")]
        {
            self.runtime.spawn_blocking(move || {
                rune_notify::remove_group(&group);
            });
        }
        #[cfg(not(target_os = "windows"))]
        {
            rune_notify::remove_group(&group);
        }
    }

    fn dismiss(&mut self, id: &str) {
        let id = id.to_owned();
        #[cfg(target_os = "windows")]
        {
            self.runtime.spawn_blocking(move || {
                rune_notify::remove(&[id.as_str()]);
            });
        }
        #[cfg(not(target_os = "windows"))]
        {
            rune_notify::remove(&[id.as_str()]);
        }
    }

    fn play_sound(&mut self) {
        self.sound.play();
    }

    fn sync_shell(&mut self, state: ShellState) {
        if self.last_shell == Some(state) {
            return;
        }
        self.last_shell = Some(state);

        // Update taskbar / Dock / Unity LauncherEntry badge.
        let taskbar = if state.unread_mentions > 0 {
            Taskbar::new().badge(state.unread_mentions, badge_description(state.unread_mentions))
        } else {
            Taskbar::new()
        };
        if let Some(win) = self.window_handle.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
            win.set_taskbar(taskbar);
        }
        #[cfg(target_os = "macos")]
        {
            let _ = rune::taskbar::set_app_badge((state.unread_mentions > 0).then_some(state.unread_mentions));
        }

        // Update system tray menu, title, and tooltip.
        if let Some(tray) = &self.tray {
            tray.set_title(tray_title(state));
            tray.set_tooltip(tray_tooltip(state));
            tray.set_menu(tray_menu_items(state));
        }
    }

    fn bring_to_front(&mut self, activation_token: Option<&str>) {
        if let Some(handle) = self.app_handle.get() {
            match activation_token.filter(|token| !token.is_empty()) {
                Some(token) => handle.activate(token),
                None => handle.open(),
            }
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        rune_notify::bring_to_front();
    }

    fn open_system_settings(&mut self) -> Result<(), String> {
        if !rune_notify::open_settings_supported() {
            return Err("Open your desktop's notification settings to allow Rivet.".to_owned());
        }
        #[cfg(target_os = "windows")]
        {
            self.runtime.spawn_blocking(|| {
                let _ = rune_notify::open_settings();
            });
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        {
            rune_notify::open_settings().map_err(|error| format!("Couldn't open system notification settings: {error}"))
        }
    }

    fn supports_system_settings(&self) -> bool {
        rune_notify::open_settings_supported()
    }

    fn quit(&mut self) {
        if let Some(handle) = self.app_handle.get() {
            handle.quit();
        }
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for notification redaction, click/tray event parsing, and shell labels.

    use super::*;

    /// Checks that `Debug` output on `Notice` and `SystemEvent::Reply` never exposes message text.
    #[test]
    fn debug_formatting_never_leaks_message_text() {
        let secret = "super-secret-launch-code-42";
        let notice = Notice {
            id: "n1".into(),
            group: "g1".into(),
            title: "Tomas in #firmware".into(),
            body: secret.into(),
            target: None,
            allow_reply: true,
        };
        let rendered = format!("{notice:?}");
        assert!(!rendered.contains(secret));

        let reply = SystemEvent::Reply {
            target: Target {
                workspace: WorkspaceId::new(),
                channel: ChannelId::new(),
                thread: None,
                message: MessageId::new(),
                seq: EventSeq(7),
            },
            text: secret.into(),
        };
        let rendered_reply = format!("{reply:?}");
        assert!(!rendered_reply.contains(secret));
    }

    /// Checks window title, tray title, tooltip, and menu labels across counts and pause states.
    #[test]
    fn shell_labels_and_tray_menu_reflect_unread_and_pause_state() {
        assert_eq!(window_title(0), "Rivet");
        assert_eq!(window_title(3), "(3) Rivet");
        assert_eq!(window_title(120), "(99+) Rivet");

        let idle = ShellState { unread_mentions: 0, paused: false, signed_in: true };
        assert_eq!(tray_title(idle), "");
        assert_eq!(tray_tooltip(idle), "Rivet");
        let items = tray_menu_items(idle);
        assert_eq!(items.len(), 4);

        let busy = ShellState { unread_mentions: 4, paused: true, signed_in: true };
        assert_eq!(tray_title(busy), "4");
        assert_eq!(tray_tooltip(busy), "Rivet — 4 unread mentions (notifications paused)");
        let items = tray_menu_items(busy);
        assert_eq!(items.len(), 6);
        assert!(matches!(&items[0], TrayItem::Action { label, enabled: false, .. } if label == "4 unread mentions"));
        assert!(matches!(&items[3], TrayItem::Action { label, enabled: true, .. } if label == "Resume notifications"));
    }
}
