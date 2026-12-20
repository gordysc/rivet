//! Everything the window shows, and how it changes.
//!
//! One rule keeps this simple: after anything changes, [`App::changed`] runs. It brings what each
//! page derives from the workspace up to date. Handlers that change something call it last; answers
//! and updates from the server do so in [`crate::backend`].

pub(crate) mod bookmarks;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use rivet_cache::CacheWriter;
use rivet_client::gateway::Update;
use rivet_client::session::{SavedAccount, SavedDraft, SavedState};
use rivet_client::store::{Applied, Item, PendingId, ReminderNotice, Store};
use rivet_core::account::{Account, SignOut};
use rivet_core::channel::{Channel, ChannelKind, MarkRead};
use rivet_core::event::ClientFrame;
use rivet_core::member::Member;
use rivet_core::message::{Anchor, History, HistoryOutput, MAX_PAGE, Message, MessageKind, Post};
use rivet_core::saved as core_saved;
use rivet_core::workspace::{Boot, CreateInvite, Role, WorkspaceEntry};
use rivet_core::{ApiError, ChannelId, ErrorCode, EventSeq, MemberId, MessageId, WorkspaceId};
use rune::{TextEdit, Tx};
use rune_kit::shell::PaneState;
use rune_kit::{ImageZoom, SortableState};
use uuid::Uuid;

use crate::actions::{ActionError, ActionTracker, ReadTarget};
use crate::activity::ActivityPageState;
use crate::attach::{AttachState, UploadState};
use crate::autostart::AutostartState;
use crate::backend::Backend;
use crate::cache::CacheStore;
use crate::compose::{self, ComposerLayouts, ComposerState, Editing, Resizing};
use crate::emoji_images::EmojiImages;
use crate::emoji_manager::EmojiManager;
use crate::emoji_picker::EmojiPicker;
use crate::files::{FileBrowserState, FilesState, message_file_ids};
use crate::find::{DirectoryState, QuickSwitcherState, SearchState, record_recent_search, remove_recent_search};
use crate::later::{DueToastTarget, LaterState, LaterTab};
use crate::link_previews::PreviewImageCache;
use crate::notifications::NotificationsState;
use crate::pages::apps::AppsState;
use crate::pages::browse::Browser;
use crate::pages::details::DetailsUi;
use crate::pages::groups::GroupsState;
use crate::pages::message_actions::{JumpTarget, MessageMenu};
use crate::pages::profile::ProfileUi;
use crate::pages::sidebar;
use crate::pages::sign_in::SignIn;
use crate::pages::transcript::Transcript;
use crate::pages::writing_help::WritingHelp;
use crate::preferences::{Appearance, Density, Preferences, Section, ThemeId};
use crate::saved;
use crate::sidebar::SidebarOrg;
use crate::threads_page::ThreadsPageState;
use crate::ui::dialogs::{Confirm, InviteCode, IssuedInvite};
use crate::ui::emoji;
use crate::ui::markup::{MarkupEmoji, Names};
use crate::updater::UpdateState;

/// Messages asked for at a time: about three screens.
const PAGE: u16 = 60;
// Unnamed `const _` runs this assertion at compile time without defining a named constant.
const _: () = assert!(PAGE <= MAX_PAGE, "the server refuses larger pages");
/// How often to say that someone is still writing, in seconds. It lasts a little longer than this.
const TYPING_EVERY: i64 = 4;
/// How long an invite made from the menu lasts.
const INVITE_DAYS: u16 = 14;
/// Shortest wait before retrying a failed background call, in seconds.
const RETRY_BASE_SECS: i64 = 2;
/// Longest wait before retrying a failed background call, in seconds.
const RETRY_MAX_SECS: i64 = 60;

/// Exponential backoff state for retrying a failed background call from [`App::tick`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Retry {
    /// Consecutive failures recorded so far.
    failures: u32,
    /// Earliest time the next attempt may start, or `None` while one is currently in flight.
    next_at: Option<Timestamp>,
}

impl Retry {
    /// Starts an in-flight retry tracker with zero failures so far.
    fn in_flight() -> Self {
        Self { failures: 0, next_at: None }
    }

    /// Records a failure at `now` and schedules the next try after a doubled delay, capped at
    /// [`RETRY_MAX_SECS`].
    fn failed(&mut self, now: Timestamp) {
        let shift = self.failures.min(5);
        let secs = (RETRY_BASE_SECS << shift).min(RETRY_MAX_SECS);
        self.failures = self.failures.saturating_add(1);
        self.next_at = Some(now.saturating_add(jiff::SignedDuration::from_secs(secs)).unwrap_or(Timestamp::MAX));
    }

    /// Returns `true` when the scheduled backoff wait has elapsed at `now`.
    fn ready(self, now: Timestamp) -> bool {
        self.next_at.is_some_and(|at| now >= at)
    }
}

/// Where messages are written and shown: a channel, or a thread in one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Place {
    /// The channel.
    pub channel: ChannelId,
    /// The message that began the thread.
    pub thread: Option<MessageId>,
}

/// Whether the server is reachable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Connection {
    /// Connecting for the first time, or again.
    #[default]
    Connecting,
    /// Live.
    Online,
    /// Waiting to try again.
    Offline,
}

/// A small notice at the window's corner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toast {
    /// Tells it from others.
    pub id: u64,
    /// What it says.
    pub text: String,
    /// Whether something went wrong.
    pub error: bool,
    /// When it goes away.
    pub until: Timestamp,
    /// Optional reminder or saved-item target offering Open / Complete / Remind me later actions.
    pub due: Option<DueToastTarget>,
}

/// Tracks manual "Mark unread" state for one channel so older failed or superseded requests never
/// clear a newer request's `New` divider or auto-read suppression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ManualUnread {
    /// Transcript `(unread_after, manual_unread)` before any manual-unread requests ran.
    baseline: (Option<EventSeq>, bool),
    /// Latest confirmed manual-unread `(id, target_last_read)` committed to [`Store`].
    confirmed: Option<(PendingId, EventSeq)>,
    /// In-flight `channels.markUnread` calls in creation order.
    pending: Vec<(PendingId, EventSeq)>,
}

impl ManualUnread {
    /// Returns the `last_read` target currently shown by the transcript divider, if any.
    fn effective(&self) -> Option<EventSeq> {
        let confirmed_id = self.confirmed.map(|(id, _)| id);
        if let Some((_, seq)) = self.pending.iter().rev().find(|&&(id, _)| confirmed_id.is_none_or(|cid| id > cid)) {
            return Some(*seq);
        }
        self.confirmed.map(|(_, seq)| seq)
    }
}

/// A workspace being shown.
pub struct Home {
    /// Bookmark controls and requests for the current channel.
    pub(crate) bookmarks: bookmarks::Bookmarks,
    /// Dropping the workspace ends all live subscriptions.
    pub(crate) news: crate::actions::news::News,
    /// App controls and the current form live only in this workspace session.
    pub(crate) blocks: crate::ui::blocks::State,
    /// What the server has told us.
    pub store: Store,
    /// Whether what's shown is live.
    pub connection: Connection,
    /// A local ZIP transfer can continue while the reader changes settings sections.
    pub(crate) archive: Option<crate::actions::data::Transfer>,
    /// `true` while showing a workspace loaded from disk before the gateway catches up.
    pub showing_cached: bool,
    /// When the server last confirmed what's on screen, shown in the calm offline notice.
    pub synced_at: Option<Timestamp>,
    /// Background SQLite cache writer for this workspace, or `None` when caching is disabled.
    pub(crate) cache: Option<CacheWriter>,
    /// Client nonce of the single `messages.post` call currently in flight for ordered delivery.
    pub(crate) outbox_in_flight: Option<Uuid>,
    /// The conversation in the main panel.
    pub transcript: Transcript,
    /// The thread open beside it.
    pub thread: Option<Transcript>,
    /// What's been written and not sent, in each place.
    pub drafts: HashMap<Place, TextEdit>,
    /// Per-place suggestion popup and inline link form state.
    pub composers: HashMap<Place, ComposerState>,
    /// Available commands and pending requests belong to this workspace.
    pub(crate) slash: crate::slash::Commands,
    /// Staged composer file attachments, drop-hover state, and pending-send files.
    pub attach: AttachState,
    /// Bounded workspace file preview caches, active downloads, origin index, and file viewer.
    pub files: FilesState,
    /// Bounded cache of decoded link-preview images and preview-card focus state.
    pub link_previews: PreviewImageCache,
    /// Whether the composer formatting toolbar is shown.
    pub toolbar_visible: bool,
    /// Whether any draft changed since the last save to disk.
    pub(crate) drafts_dirty: bool,
    /// The message being edited in place, if any.
    pub editing: Option<Editing>,
    /// Sidebar organisation state: custom section dialogs, context menus, drag state, and filters.
    pub sidebar: SidebarOrg,
    /// Open context menu on a message, if any.
    pub message_menu: Option<MessageMenu>,
    /// Open unified emoji picker popover (for reactions or the composer), if any.
    pub emoji_picker: Option<EmojiPicker>,
    /// Decoded custom workspace emoji picture cache and background fetch queue.
    pub emoji_images: EmojiImages,
    /// Open custom emoji management dialog state.
    pub emoji_manager: EmojiManager,
    /// Open group card and user groups management dialog state.
    pub groups: GroupsState,
    /// Workspace apps, bot tokens, and incoming webhooks management dialog state.
    pub apps: AppsState,
    /// Thread composers currently checked for "Also send to #channel".
    pub broadcast_places: HashSet<Place>,
    /// Exponential backoff per channel for initial `pins.list` fetches (in-flight or retrying).
    pins_retry: HashMap<ChannelId, Retry>,
    /// Whether the workspace's initial `saved.list` pagination completed cleanly.
    pub(crate) saved_loaded: bool,
    /// Exponential backoff for initial `saved.list` fetches (in-flight or retrying).
    saved_retry: Option<Retry>,
    /// Channels explicitly marked unread by the reader, suppressing automatic `channels.markRead`
    /// until they leave the channel or send a message.
    pub(crate) manual_unread: HashMap<ChannelId, ManualUnread>,
    /// Pending jump from a `rivet://` link waiting for `messages.history` to load around the message.
    pub(crate) pending_jump: Option<JumpTarget>,
    /// When the server was last told that the reader is writing, and where.
    pub(crate) typing_told: Option<(Place, Timestamp)>,
    /// Reads sent and not yet confirmed, so that each is sent once.
    pub(crate) read_told: HashMap<ChannelId, EventSeq>,
    /// Exponential backoff per channel after failed `channels.markRead` calls.
    read_retry: HashMap<ChannelId, Retry>,
    /// Exponential backoff for retrying `workspaces.boot` after [`Update::Reload`] fails.
    reload: Option<Retry>,
    /// A channel just joined or made, to open as soon as the event that adds it arrives.
    heading_to: Option<ChannelId>,
    /// Recently visited channels in this session, newest first, for the quick switcher.
    pub recent_channels: Vec<ChannelId>,
    /// An unjoined public channel being previewed read-only before joining, if any.
    pub previewing: Option<Channel>,
    /// Last joined channel open before entering preview mode, so exiting preview returns cleanly.
    pub(crate) before_preview: Option<ChannelId>,
    /// Forwarding, reminders, scheduled messages, Later page, and cross-device draft sync state.
    pub later: LaterState,
    /// Personal Activity feed page state.
    pub activity: ActivityPageState,
    /// Followed Threads page state.
    pub threads_page: ThreadsPageState,
}

impl Home {
    /// Shows `channel`, or the first one by name when the reader isn't in it any more.
    pub(crate) fn new(store: Store, channel: Option<ChannelId>) -> Self {
        let first = || store.channels().min_by_key(|entry| (entry.channel.kind != ChannelKind::Public, entry.channel.name.as_str()));
        let channel = channel.and_then(|id| store.channel(id)).or_else(first).map(|entry| (entry.channel.id, entry.membership.last_read));
        let recent_channels = channel.map(|(id, _)| vec![id]).unwrap_or_default();
        Self {
            store,
            bookmarks: bookmarks::Bookmarks::default(),
            news: Default::default(),
            connection: Connection::Connecting,
            archive: None,
            showing_cached: false,
            synced_at: None,
            cache: None,
            outbox_in_flight: None,
            transcript: channel
                .map_or_else(Transcript::nowhere, |(channel, read)| Transcript::new(Place { channel, thread: None }, Some(read))),
            thread: None,
            drafts: HashMap::new(),
            composers: HashMap::new(),
            slash: Default::default(),
            attach: AttachState::default(),
            files: FilesState::new(),
            link_previews: PreviewImageCache::new(),
            toolbar_visible: true,
            drafts_dirty: false,
            editing: None,
            sidebar: SidebarOrg::default(),
            message_menu: None,
            emoji_picker: None,
            emoji_images: EmojiImages::new(),
            blocks: Default::default(),
            emoji_manager: EmojiManager::default(),
            groups: GroupsState::default(),
            apps: AppsState::default(),
            broadcast_places: HashSet::new(),
            pins_retry: HashMap::new(),
            saved_loaded: false,
            saved_retry: None,
            manual_unread: HashMap::new(),
            pending_jump: None,
            typing_told: None,
            read_told: HashMap::new(),
            read_retry: HashMap::new(),
            reload: None,
            heading_to: None,
            recent_channels,
            previewing: None,
            before_preview: None,
            later: LaterState::default(),
            activity: ActivityPageState::default(),
            threads_page: ThreadsPageState::default(),
        }
    }

    /// The channel in the main panel, including an unjoined public channel being previewed.
    /// `None` when the reader is in none.
    #[must_use]
    pub fn channel(&self) -> Option<&Channel> {
        let id = self.transcript.place()?.channel;
        self.store.channel(id).map(|entry| &entry.channel).or_else(|| self.previewing.as_ref().filter(|channel| channel.id == id))
    }

    /// Whether the main panel is previewing an unjoined public channel.
    #[must_use]
    pub fn is_previewing(&self) -> bool {
        self.transcript.place().is_some_and(|place| {
            self.store.channel(place.channel).is_none() && self.previewing.as_ref().is_some_and(|ch| ch.id == place.channel)
        })
    }

    /// Records `channel` at the front of [`Self::recent_channels`], keeping up to 20 entries.
    pub fn record_recent(&mut self, channel: ChannelId) {
        self.recent_channels.retain(|id| *id != channel);
        self.recent_channels.insert(0, channel);
        self.recent_channels.truncate(20);
    }

    /// What to call a channel: its name, or the people in a direct message.
    #[must_use]
    pub fn channel_title(&self, channel: &Channel) -> String {
        if !channel.kind.is_direct() {
            return channel.name.clone();
        }
        let me = self.store.me().id;
        let others: Vec<&str> = channel.dm_members.iter().filter(|id| **id != me).map(|id| self.member_name(*id)).collect();
        if others.is_empty() { format!("{} (you)", self.store.me().display_name) } else { others.join(", ") }
    }

    /// The one other person in a direct message, or the reader in one with themselves. `None` for
    /// channels and groups.
    #[must_use]
    pub fn other_person(&self, channel: &Channel) -> Option<&Member> {
        if channel.kind != ChannelKind::Dm {
            return None;
        }
        let me = self.store.me();
        channel.dm_members.iter().find(|id| **id != me.id).map_or(Some(me), |id| self.store.member(*id))
    }

    /// A message's text without its formatting, with names for what it mentions.
    #[must_use]
    pub fn plain(&self, source: &str) -> String {
        let channel = |id| self.channel_name(id).unwrap_or_else(|| "private channel".to_owned());
        let group = |id| self.store.group(id).map_or_else(|| "group".to_owned(), |g| g.handle.clone());
        rivet_core::markup::plain(source, |id| self.member_name(id).to_owned(), channel, group)
    }

    /// Returns the display title of `id` if the current member belongs to that channel.
    fn channel_name(&self, id: ChannelId) -> Option<String> {
        self.store.channel(id).map(|entry| self.channel_title(&entry.channel))
    }

    /// What to call a member, even one who left view or this copy hasn't heard of.
    #[must_use]
    pub fn member_name(&self, id: MemberId) -> &str {
        self.store.member_name(id).unwrap_or("Someone")
    }

    /// What's been written in a place and not sent.
    pub fn draft(&mut self, place: Place) -> &mut TextEdit {
        self.drafts.entry(place).or_default()
    }

    /// Whether `channel` or any thread in it holds unsent local or synced draft text or staged files.
    #[must_use]
    pub fn has_draft(&self, channel: ChannelId) -> bool {
        self.drafts.iter().any(|(place, draft)| place.channel == channel && !draft.text.trim().is_empty())
            || self.attach.has_draft(channel)
            || self.store.drafts().iter().any(|draft| draft.channel == channel && !draft.text.trim().is_empty())
    }

    /// Whether `place` has text or staged files ready to send (or wait for uploads before sending).
    #[must_use]
    pub fn can_send(&self, place: Place) -> bool {
        self.drafts.get(&place).is_some_and(|edit| !edit.text.trim().is_empty()) || self.attach.has_files(place)
    }

    /// Puts the caret in a place's field.
    pub fn focus(&mut self, place: Place) {
        for draft in self.drafts.values_mut() {
            draft.focused = false;
        }
        self.draft(place).focused = true;
    }

    /// The conversation shown in a place, if one is.
    pub fn transcript_at(&mut self, place: Place) -> Option<&mut Transcript> {
        // Iterating a two-element array of `Option`s and calling `flatten` avoids allocating a `Vec`.
        [Some(&mut self.transcript), self.thread.as_mut()].into_iter().flatten().find(|t| t.place() == Some(place))
    }

    /// Immutable reference to the conversation shown in a place, if one is.
    #[must_use]
    pub fn transcript_ref_at(&self, place: Place) -> Option<&Transcript> {
        [Some(&self.transcript), self.thread.as_ref()].into_iter().flatten().find(|t| t.place() == Some(place))
    }

    /// Records a newly started `channels.markUnread` request for `channel` and updates the
    /// transcript's `New` divider immediately.
    pub(crate) fn begin_manual_unread(&mut self, channel: ChannelId, id: PendingId, target: EventSeq) {
        let baseline = self.transcript.place().filter(|p| p.channel == channel).map_or((None, false), |_| self.transcript.unread_marker());
        let state = self.manual_unread.entry(channel).or_insert_with(|| ManualUnread { baseline, confirmed: None, pending: Vec::new() });
        state.pending.push((id, target));
        self.apply_manual_unread(channel);
    }

    /// Settles a finished `channels.markUnread` call for `channel`.
    ///
    /// When `accepted` is `true`, commits `(id, target)` as the confirmed manual-unread position
    /// unless a newer request already confirmed.
    pub(crate) fn finish_manual_unread(&mut self, channel: ChannelId, id: PendingId, accepted: bool) {
        let Some(state) = self.manual_unread.get_mut(&channel) else { return };
        let Some(pos) = state.pending.iter().position(|&(pid, _)| pid == id) else { return };
        let (_, target) = state.pending.remove(pos);
        if accepted && state.confirmed.is_none_or(|(cid, _)| id > cid) {
            state.confirmed = Some((id, target));
        }
        self.apply_manual_unread(channel);
    }

    /// Removes only the failed `channels.markUnread` request `id` for `channel`, preserving any
    /// newer confirmed or pending manual-unread divider.
    pub(crate) fn fail_manual_unread(&mut self, channel: ChannelId, id: PendingId) {
        let Some(state) = self.manual_unread.get_mut(&channel) else { return };
        state.pending.retain(|&(pid, _)| pid != id);
        self.apply_manual_unread(channel);
    }

    /// Projects `manual_unread[channel]` onto `self.transcript` or removes it when empty.
    fn apply_manual_unread(&mut self, channel: ChannelId) {
        let effective = self.manual_unread.get(&channel).and_then(ManualUnread::effective);
        match effective {
            Some(target) => {
                if self.transcript.place().is_some_and(|p| p.channel == channel) {
                    self.transcript.set_manual_unread(target);
                }
            }
            None => {
                if let Some(removed) = self.manual_unread.remove(&channel)
                    && self.transcript.place().is_some_and(|p| p.channel == channel)
                {
                    self.transcript.restore_unread_marker(removed.baseline);
                }
            }
        }
    }
}

// Lets message markup resolve member and channel mentions against the open workspace's `Store`.
impl Names for Home {
    fn member(&self, id: MemberId) -> Option<String> {
        self.store.member_name(id).map(str::to_owned)
    }

    fn channel(&self, id: ChannelId) -> Option<String> {
        self.channel_name(id)
    }

    fn group(&self, id: rivet_core::GroupId) -> Option<String> {
        self.store.group(id).map(|g| g.handle.clone())
    }

    fn is_me(&self, id: MemberId) -> bool {
        self.store.me().id == id
    }

    fn custom_emoji(&self, name: &str, reduced_motion: bool) -> Option<MarkupEmoji> {
        match emoji::resolve(self, name, reduced_motion) {
            emoji::Resolved::Glyph(glyph) => Some(MarkupEmoji::Glyph(glyph)),
            emoji::Resolved::Image(pixels) => Some(MarkupEmoji::Image(pixels.clone())),
            emoji::Resolved::Fallback(_) => None,
        }
    }

    fn is_bot(&self, id: MemberId) -> bool {
        self.store.member(id).is_some_and(|m| m.bot)
    }
}

/// The whole app.
pub struct App {
    /// Canvas text and presence stay in memory for this workspace only.
    pub(crate) canvases: crate::canvases::Canvases,
    /// Workspace list navigation and drafts, separate from live server values.
    pub(crate) lists: crate::pages::lists::Lists,
    /// Where calls go.
    pub backend: Backend,
    /// What's kept between runs.
    pub saved: SavedState,
    /// Where it's kept. `None` keeps nothing, for snapshots and tests.
    pub saved_path: Option<PathBuf>,
    /// Encrypted per-workspace disk cache configuration. `None` keeps nothing on disk.
    pub(crate) cache_store: Option<CacheStore>,
    /// Background thread that writes `saved` in order off the UI thread.
    saver: Option<Arc<saved::Saver<SavedState>>>,
    /// `false` until startup finishes loading `saved_path` off the UI thread, preventing early saves
    /// from overwriting the file with empty state.
    pub(crate) saved_loaded: bool,
    /// The time, moved on every second so that "just now" stays true.
    pub now: Timestamp,
    /// Where the reader is, for showing times.
    pub zone: TimeZone,
    /// Whether the window has the keyboard. Nothing is read while it hasn't.
    pub focused: bool,
    /// Last laid-out window width in points, used to know when a thread hides the main channel.
    pub window_width: f32,
    /// Who's signed in.
    pub account: Option<Account>,
    /// The workspaces they're in.
    pub workspaces: Vec<WorkspaceEntry>,
    /// The one being shown. `None` shows [`Self::sign_in`].
    pub home: Option<Home>,
    /// Signing in, and choosing or making a workspace.
    pub sign_in: SignIn,
    /// Finding, joining and making channels.
    pub browser: Browser,
    /// Channel details dialog: about, members, pins, files, and settings.
    pub details: DetailsUi,
    /// Member profiles, hover cards, status editor, profile editor, and self menu.
    pub profile: ProfileUi,
    /// Quick switcher modal (`Ctrl+K` / `Cmd+K`).
    pub quick_switcher: QuickSwitcherState,
    /// Message, file, channel, and people search page and docked results pane.
    pub search: SearchState,
    /// People directory page (`Ctrl+Shift+E` / `Cmd+Shift+E`).
    pub directory: DirectoryState,
    /// Workspace file browser page (`Ctrl+Shift+F` / `Cmd+Shift+F`).
    pub file_browser: FileBrowserState,
    /// Administration forms and one-time credentials live only while this page is open.
    pub workspace_settings: Option<crate::workspace_settings::Settings>,
    /// `true` when the open thread or profile pane was opened on top of an active utility page
    /// (such as opening a colleague's profile from the People directory), so it stays above the
    /// utility page in narrow windows and closes first on Escape.
    pub(crate) inspector_over_utility: bool,
    /// The sidebar's width, and whether it's open.
    pub sidebar: PaneState,
    /// The same for the pane on the right.
    pub pane: PaneState,
    /// A question to answer before something that can't be undone.
    pub confirm: Option<Confirm>,
    /// Notices, oldest first.
    pub toasts: Vec<Toast>,
    /// An invite dialog, loading or showing a code to copy and send.
    pub invite: Option<InviteCode>,
    /// Monotonic counter identifying the newest workspace-invite request so stale codes never apply.
    invite_asked: u64,
    /// The menu under the workspace's name is open.
    pub workspace_menu: bool,
    /// Preferences kept on this computer across workspaces.
    pub preferences: Preferences,
    /// Local agent access. Demo and diagnostic windows never listen.
    pub(crate) mcp: Option<crate::mcp::Service>,
    /// Local decisions, activity and the pending question. These never enter an action output.
    pub(crate) agents: crate::mcp::Agents,
    /// Background thread that writes `preferences` in order off the UI thread.
    preferences_saver: Option<Arc<saved::Saver<Preferences>>>,
    /// The active Preferences section while the Preferences dialog is open.
    pub preferences_open: Option<Section>,
    /// How tall the parts of each composer on the page are, for the limits of their size.
    pub(crate) composer_layouts: ComposerLayouts,
    /// The drag that is resizing a composer, while the pointer is down.
    pub(crate) composer_resizing: Option<Resizing>,
    /// Setting up the providers that refine drafts.
    pub writing: WritingHelp,
    /// Desktop notifications, tray/badge bridge, and Preferences > Notifications state.
    pub notifications: NotificationsState,
    /// Native start-at-login state backed by a testable OS trait.
    pub autostart: AutostartState,
    /// Signed desktop updater state, schedule, and UI status.
    pub updates: UpdateState,
    /// Validated `rivet://` link waiting for startup, a workspace switch, or a message edit.
    pub(crate) pending_link: Option<rivet_core::links::RivetLink>,
    /// What a field edits when what it belonged to went away with its last key on the way.
    pub(crate) stray: TextEdit,
    /// Fallback sortable state if a sidebar drag handler ever fires after a workspace closes.
    pub(crate) stray_sort: SortableState,
    /// Fallback zoom state if a viewer pane callback ever fires right after the viewer closes.
    pub(crate) stray_zoom: ImageZoom,
    /// Monotonic counter assigning a unique ID to each [`Toast`].
    next_id: u64,
    /// Monotonic counter identifying the newest in-flight workspace switch.
    switch_id: u64,
    /// Active workspace-switch attempt ID while `open_workspace` is booting a target workspace.
    pub(crate) switching: Option<u64>,
    /// Pending [`crate::actions::workspaces::OpenWorkspace`] action ID for [`Self::switching`].
    switch_action: Option<u64>,
    /// Monotonic counter assigning a unique session ID to each inline message edit.
    next_edit_session: u64,
    /// Monotonic counter assigning a unique ID to each request to refine a draft.
    pub(crate) next_refine: u64,
    /// Monotonic counter assigning a unique ID to each opened emoji picker.
    next_emoji_picker: u64,
    /// Tracks in-flight action completions so workspace switches, sign-outs, and window close fail them cleanly.
    pub(crate) actions: ActionTracker,
}

impl App {
    /// An app showing the sign-in page.
    #[must_use]
    pub fn new(backend: Backend, saved: SavedState, now: Timestamp, zone: TimeZone) -> Self {
        Self {
            backend,
            saved,
            saved_path: None,
            cache_store: None,
            saver: None,
            saved_loaded: true,
            now,
            zone,
            focused: true,
            window_width: crate::launch::DEFAULT_SIZE.0,
            account: None,
            workspaces: Vec::new(),
            home: None,
            sign_in: SignIn::default(),
            browser: Browser::default(),
            details: DetailsUi::default(),
            profile: ProfileUi::default(),
            quick_switcher: QuickSwitcherState::default(),
            search: SearchState::default(),
            directory: DirectoryState::default(),
            file_browser: FileBrowserState::default(),
            workspace_settings: None,
            lists: Default::default(),
            inspector_over_utility: false,
            sidebar: PaneState::new(304.0).range(240.0, 420.0),
            pane: PaneState::new(400.0).range(320.0, 640.0),
            confirm: None,
            toasts: Vec::new(),
            invite: None,
            invite_asked: 0,
            workspace_menu: false,
            preferences: Preferences::default(),
            mcp: None,
            agents: Default::default(),
            preferences_saver: None,
            preferences_open: None,
            composer_layouts: ComposerLayouts::default(),
            composer_resizing: None,
            writing: WritingHelp::default(),
            notifications: NotificationsState::default(),
            autostart: AutostartState::default(),
            updates: UpdateState::default(),
            pending_link: None,
            stray: TextEdit::default(),
            canvases: Default::default(),
            stray_sort: SortableState::default(),
            stray_zoom: ImageZoom::new(),
            next_id: 0,
            switch_id: 0,
            switching: None,
            switch_action: None,
            next_edit_session: 0,
            next_refine: 0,
            next_emoji_picker: 0,
            actions: ActionTracker::default(),
        }
    }

    /// Allocates a fresh monotonic ID for an opened emoji picker popover.
    pub(crate) fn next_emoji_picker_id(&mut self) -> u64 {
        self.next_emoji_picker += 1;
        self.next_emoji_picker
    }

    /// Configures `path` for background loading and ordered background saving between runs.
    ///
    /// Does no file IO on the calling thread; [`Self::resume`] loads `path` in the background.
    pub fn configure_saved(&mut self, path: PathBuf) {
        self.saver = Some(Arc::new(saved::Saver::new(path.clone())));
        self.saved_path = Some(path);
        self.saved_loaded = false;
        self.sign_in.busy = true;
    }

    /// Configures `path` for ordered background saving of local preferences off the UI thread.
    ///
    /// Does no file IO on the calling thread.
    pub fn configure_preferences(&mut self, path: PathBuf) {
        self.preferences_saver = Some(Arc::new(saved::Saver::new(path)));
    }

    /// Whether the right-hand thread or profile pane is currently visible: either no utility page
    /// is open, or the pane was opened on top of the active utility page.
    #[must_use]
    pub fn inspector_visible(&self) -> bool {
        let has_pane = self.home.as_ref().is_some_and(|home| home.thread.is_some()) || self.profile.open.is_some();
        has_pane && (!self.showing_utility_page() || self.inspector_over_utility)
    }

    /// Whether an open right-hand pane (thread or profile) replaces the main view at `window_width`.
    #[must_use]
    pub fn thread_hides_channel(&self, window_width: f32) -> bool {
        self.inspector_visible() && window_width - self.sidebar.shown_width() - self.pane.width() < crate::ui::MIN_CONVERSATION
    }

    /// Whether a docked search pane fits beside the conversation at `window_width`.
    #[must_use]
    pub fn docked_search_fits_beside(&self, window_width: f32) -> bool {
        self.search.is_docked()
            && self.profile.open.is_none()
            && self.home.as_ref().is_some_and(|home| home.thread.is_none())
            && window_width - self.sidebar.shown_width() - self.pane.width() >= crate::ui::MIN_CONVERSATION
    }

    /// Whether the main panel is showing a full-page workspace view (search, channel browser,
    /// people directory, file browser, Activity, Threads, or Later) instead of a conversation.
    #[must_use]
    pub fn showing_utility_page(&self) -> bool {
        self.lists.open || self.other_utility_page()
    }

    /// Another destination takes the place of Lists.
    fn other_utility_page(&self) -> bool {
        self.canvas_full(self.window_width)
            || self.search.is_page()
            || self.browser.is_page()
            || self.directory.open
            || self.workspace_settings.is_some()
            || self.file_browser.open
            || self.home.as_ref().is_some_and(|home| home.later.open || home.activity.open || home.threads_page.open)
    }

    /// Whether the main conversation is currently visible on screen.
    #[must_use]
    pub fn channel_visible(&self) -> bool {
        self.home.is_some() && !self.showing_utility_page() && !self.thread_hides_channel(self.window_width)
    }

    /// Whether any blocking modal dialog currently owns keyboard focus.
    #[must_use]
    pub fn has_blocking_dialog(&self) -> bool {
        self.canvases.dialog.is_some()
            || self.confirm.is_some()
            || (self.account.is_some() && self.sign_in.invite.is_some())
            || self.lists.blocking()
            || self.settings_dialog_open()
            || self.invite.is_some()
            || self.preferences_open.is_some()
            || self.quick_switcher.open
            || self.browser.is_dialog_open()
            || self.details.is_open()
            || self.profile.has_dialog()
            || self.home.as_ref().is_some_and(|home| {
                home.bookmarks.form.is_some()
                    || home.blocks.blocking()
                    || home.sidebar.dialog.is_some()
                    || home.groups.manager.is_some()
                    || home.files.viewer.is_some()
                    || home.apps.is_open()
                    || home.emoji_manager.is_open()
                    || home.later.has_blocking_dialog()
            })
    }

    /// Records the laid-out window width in points and updates read state when visibility changes.
    ///
    /// Returns `true` when the width changed by more than half a point.
    pub fn set_window_width(&mut self, width: f32) -> bool {
        if (self.window_width - width).abs() <= 0.5 {
            return false;
        }
        self.window_width = width;
        self.changed();
        true
    }

    /// Brings what pages derive up to date, and marks what's been seen as read. Call it last in any
    /// handler that changed something; it's cheap when nothing did.
    pub fn changed(&mut self) {
        if self.lists.open && self.other_utility_page() {
            self.leave_lists();
        }
        if let Some(home) = &mut self.home
            && home.archive.as_ref().is_some_and(|t| t.role != home.store.me().role || !crate::workspace_settings::allowed(home, self.now))
        {
            home.archive = None;
        }
        let arrived = self.home.as_ref().and_then(|home| home.heading_to.filter(|id| home.store.channel(*id).is_some()));
        if let Some(channel) = arrived {
            // This calls `changed` again, once: opening a channel clears `heading_to`.
            return self.open_channel(channel);
        }
        // Clear preview metadata automatically once the reader joins that channel.
        if let Some(home) = &mut self.home
            && let Some(preview) = &home.previewing
            && home.store.channel(preview.id).is_some()
        {
            home.previewing = None;
            home.before_preview = None;
        }
        let zone = self.zone.clone();
        let channel_visible = self.channel_visible();
        if let Some(home) = &mut self.home {
            if self.focused && channel_visible {
                home.transcript.seen(&home.store);
            }
            for transcript in [Some(&mut home.transcript), home.thread.as_mut()].into_iter().flatten() {
                transcript.sync(&home.store, &zone);
            }
        }
        self.sync_bookmarks();
        self.load_if_empty();
        self.mark_read();
        self.request_preview_images();
        self.request_viewer_content();
        self.request_file_previews();
        self.sync_open_emoji_picker();
        self.pump_emoji_images();
        self.sync_notifications_shell();
    }

    /// Moves the clock on, expiring old notices and hover cards, and firing due backoff retries and search debounces.
    pub fn tick(&mut self, now: Timestamp) {
        self.now = now;
        self.poll_archives();
        crate::ui::blocks::expire(self);
        self.toasts.retain(|toast| toast.until > now);
        if let Some(home) = &mut self.home {
            home.transcript.clear_expired_highlight(now);
            if let Some(thread) = &mut home.thread {
                thread.clear_expired_highlight(now);
            }
        }
        self.profile.tick(now);
        if self.home.as_ref().is_some_and(|home| home.reload.is_some_and(|retry| retry.ready(now))) {
            self.reload_workspace();
        }
        let read_due = self.home.as_ref().is_some_and(|home| {
            home.transcript.place().is_some_and(|place| home.read_retry.get(&place.channel).is_some_and(|retry| retry.ready(now)))
        });
        if read_due {
            self.mark_read();
        }
        self.sync_bookmarks();
        let pins_due = self.home.as_ref().and_then(|home| {
            let channel = home.transcript.place()?.channel;
            (!home.store.pins_loaded(channel) && home.pins_retry.get(&channel).is_some_and(|retry| retry.ready(now))).then_some(channel)
        });
        if let Some(channel) = pins_due {
            self.load_pins(channel);
        }
        let saved_due = self.home.as_ref().is_some_and(|home| !home.saved_loaded && home.saved_retry.is_some_and(|retry| retry.ready(now)));
        if saved_due {
            self.load_saved(None);
        }
        self.flush_due_find_debounces(now);
        self.flush_due_file_browser_debounce(now);
        let reminders_due = self
            .home
            .as_ref()
            .and_then(|home| home.later.reminders_retry.filter(|retry| retry.ready(now)).map(|_| home.later.show_completed_reminders));
        if let Some(include_completed) = reminders_due {
            self.load_reminders(include_completed);
        }
        let scheduled_due = self
            .home
            .as_ref()
            .is_some_and(|home| !home.store.scheduled_loaded() && home.later.scheduled_retry.is_some_and(|r| r.ready(now)));
        if scheduled_due {
            self.load_scheduled();
        }
        let drafts_due =
            self.home.as_ref().is_some_and(|home| !home.store.drafts_loaded() && home.later.drafts_retry.is_some_and(|r| r.ready(now)));
        if drafts_due {
            self.load_drafts();
        }
        let saved_states_due: Vec<core_saved::SavedState> = self
            .home
            .as_ref()
            .map(|home| home.later.saved_state_retry.iter().filter(|(_, retry)| retry.ready(now)).map(|(&state, _)| state).collect())
            .unwrap_or_default();
        for state in saved_states_due {
            self.load_saved_state(state, None);
        }
        self.tick_draft_sync();
        if self.home.as_ref().is_some_and(|home| home.drafts_dirty) {
            self.save();
        }
        self.tick_notifications(now);
        self.tick_updates(now);
    }

    // The workspace

    /// Shows a workspace, drawing from the encrypted disk cache at once if available, or booting
    /// from the server without disrupting any open workspace until it succeeds.
    pub fn open_workspace(&mut self, id: WorkspaceId) {
        if !self.leave_canvas(move |s| s.open_workspace(id)) {
            return;
        }
        crate::actions::workspaces::dispatch_open(self, id, true, None, |_, _| {});
    }

    /// Reports whether a workspace switch is currently in flight.
    #[must_use]
    pub fn is_switching(&self) -> bool {
        self.switching.is_some()
    }

    /// Reports whether `attempt` is still the active workspace switch.
    #[must_use]
    pub(crate) fn is_active_switch(&self, attempt: u64) -> bool {
        self.switching == Some(attempt)
    }

    /// Starts a tracked workspace switch attempt, failing any superseded switch action, and
    /// returns its generation ID.
    pub(crate) fn begin_workspace_switch(&mut self, ui_feedback: bool, action_id: Option<u64>) -> u64 {
        if let Some(prev) = self.switch_action.take() {
            self.actions.fail_one(prev, ActionError::workspace_changed());
        }
        // A switch closes the settings page, which belongs to the workspace it leaves.
        self.workspace_settings = None;
        self.switch_id += 1;
        let attempt = self.switch_id;
        self.switching = Some(attempt);
        self.switch_action = action_id;
        if ui_feedback && self.home.is_none() {
            self.sign_in.busy = true;
            self.sign_in.error = None;
        }
        attempt
    }

    /// Completes `attempt` when it is still the active switch, returning `false` if superseded.
    pub(crate) fn finish_workspace_switch_attempt(&mut self, attempt: u64) -> bool {
        if self.switching != Some(attempt) {
            return false;
        }
        self.settle_switch();
        true
    }

    /// Ends the active switch because its workspace opens now. A queued link can then start another one.
    pub(crate) fn settle_switch(&mut self) {
        self.switching = None;
        self.switch_action = None;
        self.sign_in.busy = false;
    }

    /// Gives up the active switch and fails the action that asked for it. Returns whether one was active.
    ///
    /// Late answers do nothing, because their callbacks check the attempt number first.
    pub(crate) fn cancel_switch(&mut self) -> bool {
        let active = self.switching.take().is_some();
        if let Some(action) = self.switch_action.take() {
            self.actions.fail_one(action, ActionError::workspace_changed());
        }
        active
    }

    /// Ends actions that cannot receive replies once the backend changes its workspace.
    pub(crate) fn set_workspace(&mut self, workspace: Option<WorkspaceId>) {
        self.actions.fail_previous_session(self.switch_action);
        self.backend.set_workspace(workspace);
    }

    /// Activates a freshly booted `store` for workspace `id`, closing previous workspace pages,
    /// attaching the encrypted disk cache, and connecting the gateway.
    pub(crate) fn activate_booted_workspace(&mut self, id: WorkspaceId, store: Store) {
        self.flush_all_drafts();
        self.set_workspace(Some(id));
        self.settle_switch();
        if let Some(account) = self.saved_account_mut() {
            account.last_workspace = Some(id);
        }
        self.save();
        self.close_workspace_pages();
        let seq = store.seq();
        self.show(store);
        self.attach_workspace_cache(id);
        self.backend.follow(seq);
    }

    /// Reloads the open workspace after [`Update::Reload`], retrying with backoff on failure.
    fn reload_workspace(&mut self) {
        let Some(home) = &mut self.home else { return };
        if home.reload.is_some_and(|retry| retry.next_at.is_none()) {
            return;
        }
        let retry = home.reload.get_or_insert_with(Retry::in_flight);
        retry.next_at = None;
        home.connection = Connection::Connecting;
        home.reset_bookmarks();
        self.backend.call(Boot {}, |app, answer| match answer.and_then(Store::new) {
            Ok(store) => {
                let seq = store.seq();
                app.show(store);
                app.backend.follow(seq);
            }
            Err(error) => {
                let now = app.now;
                let first_failure = if let Some(home) = &mut app.home {
                    home.connection = Connection::Offline;
                    let retry = home.reload.get_or_insert_with(Retry::in_flight);
                    retry.failed(now);
                    retry.failures == 1
                } else {
                    false
                };
                if first_failure {
                    app.toast_error(error.message);
                }
            }
        });
    }

    /// Loads the open workspace once after joining a channel offline, without replacing retry state.
    fn refresh_workspace(&mut self) {
        self.backend.call(Boot {}, |app, answer| match answer.and_then(Store::new) {
            Ok(store) => {
                let seq = store.seq();
                app.show(store);
                app.backend.follow(seq);
            }
            Err(error) => app.toast_error(error.message),
        });
    }

    /// Copies the open workspace into the list of workspaces.
    ///
    /// Only the open one gets events. Without this, the list still has the old name and settings after
    /// the person leaves.
    fn update_workspace_entry(&mut self) {
        let Some(open) = self.home.as_ref().map(|home| home.store.workspace()) else { return };
        if let Some(entry) = self.workspaces.iter_mut().find(|entry| entry.workspace.id == open.id) {
            entry.workspace.clone_from(open);
        }
    }

    /// Shows a workspace that's been loaded. Drafts, edits, pending sends, and the open channel
    /// stay when it's the same workspace.
    pub fn show(&mut self, mut store: Store) {
        let workspace = store.workspace().id;
        crate::actions::news::close(self);
        let old = self.home.take().filter(|old| old.store.workspace().id == workspace);
        let last = match &old {
            Some(old) => old.heading_to.or_else(|| old.transcript.place().map(|place| place.channel)),
            None => self.saved_account().and_then(|account| account.last_channels.get(&workspace).copied()),
        };
        if let Some(old) = &old {
            store.carry_pending_from(&old.store);
        }
        let switching_workspace = old.is_none();
        let mut home = Home::new(store, last);
        home.synced_at = Some(self.now);
        let mut cancelled_downloads: Vec<u64> = Vec::new();
        if let Some(old) = old {
            cancelled_downloads.extend(self.actions.fail_downloads());
            cancelled_downloads.extend(old.files.downloads.values().map(|dl| dl.id));
            home.cache = old.cache;
            home.outbox_in_flight = old.outbox_in_flight;
            home.drafts = old.drafts;
            home.composers = old.composers;
            home.attach = old.attach;
            home.archive = old.archive;
            if home.store.me().id == old.store.me().id {
                home.blocks = old.blocks;
                // Drafts stay, so a command that still runs must keep its draft locked.
                home.slash = old.slash;
            }
            home.emoji_images = old.emoji_images;
            home.emoji_images.prune_removed(&home.store);
            home.toolbar_visible = old.toolbar_visible;
            home.drafts_dirty = old.drafts_dirty;
            home.editing = old.editing;
            home.sidebar.unread_only = old.sidebar.unread_only;
            home.later = old.later;
            home.later.reset_loaded_for_store_replace();
            let thread = old.thread.as_ref().and_then(Transcript::place);
            if home.transcript.place().is_some_and(|shown| thread.is_some_and(|thread| thread.channel == shown.channel)) {
                home.thread = thread.map(|place| Transcript::new(place, None));
            }
        } else if let Some(saved_drafts) = self.saved_account().and_then(|account| account.drafts.get(&workspace)).cloned() {
            for saved_draft in saved_drafts {
                if !saved_draft.text.trim().is_empty() && home.store.channel(saved_draft.channel).is_some() {
                    let place = Place { channel: saved_draft.channel, thread: saved_draft.thread };
                    let edit = compose::from_markup(&saved_draft.text, &home);
                    home.drafts.insert(place, edit);
                }
            }
        }
        for id in cancelled_downloads {
            self.backend.cancel_download(id);
        }
        if switching_workspace {
            for transfer_id in self.actions.fail_workspace_actions(ActionError::workspace_changed()) {
                self.backend.cancel_download(transfer_id);
            }
            self.close_invite();
            self.close_workspace_pages();
        }
        if let Some(place) = home.transcript.place() {
            home.focus(place);
        }
        let had_cache = home.cache.is_some();
        self.home = Some(home);
        self.update_workspace_entry();
        if !switching_workspace {
            self.on_workspace_reloaded_status();
            self.on_workspace_reloaded_files();
            self.refresh_settings_access();
            if self.lists.open {
                self.refresh_lists();
            }
        }
        if had_cache {
            // A fresh `workspaces.boot` may have jumped over missed events; clear stale cached
            // timelines and prune any lost channels while keeping surviving pending sends.
            self.cache_boot(true);
        }
        if self.home.as_ref().is_some_and(|home| home.later.open && home.later.tab == LaterTab::Sent) {
            self.load_sent();
        }
        self.on_workspace_shown_notifications();
        self.changed();
        self.resolve_pending_link(None);
    }

    /// Takes in news from the gateway.
    pub fn apply(&mut self, update: Update) {
        if let Update::Event { event, .. } = &update {
            self.canvas_event(event);
        }
        let now = self.now;
        let Some(home) = &mut self.home else { return };
        match update {
            Update::Connecting => {
                home.connection = Connection::Connecting;
                self.sync_bookmarks();
            }
            Update::Online { active } => {
                home.connection = Connection::Online;
                home.showing_cached = false;
                home.synced_at = Some(now);
                home.reload = None;
                // Clear waiting backoff on initial pin/saved fetches and any failed initial page
                // loads from opening an uncached channel offline so reconnect fetches them right away.
                home.pins_retry.retain(|_, retry| retry.next_at.is_none());
                if home.saved_retry.is_some_and(|retry| retry.next_at.is_some()) {
                    home.saved_retry = None;
                }
                home.later.reset_waiting_retries();
                if home.transcript.has_failed() {
                    home.transcript.clear_failed();
                }
                if let Some(thread) = &mut home.thread
                    && thread.has_failed()
                {
                    thread.clear_failed();
                }
                home.store.set_active(active);
                let stale_threads = home.store.stale_threads();
                let activity_open = home.activity.open;
                let threads_open = home.threads_page.open;
                self.cache_boot(false);
                self.load_if_empty();
                self.sync_bookmarks();
                self.on_gateway_online();
                crate::ui::blocks::refresh(self);
                self.refresh_commands();
                self.flush_outbox();
                if self.workspaces.is_empty() && self.account.is_some() {
                    self.refresh_account_silently();
                }
                self.flush_all_drafts();
                for (ch, root) in stale_threads {
                    self.reload_stale_thread(ch, root);
                }
                if activity_open {
                    self.refresh_activity();
                }
                if threads_open {
                    self.refresh_threads();
                }
                self.reconnect_lists();
            }
            Update::Offline { .. } => {
                home.connection = Connection::Offline;
                self.sync_bookmarks();
            }
            Update::Signal(signal) => match signal {
                rivet_core::event::Signal::ModalOpened { modal } => crate::ui::blocks::open(self, *modal),
                rivet_core::event::Signal::ModalUpdated { modal } => crate::ui::blocks::update(self, *modal),
                rivet_core::event::Signal::ModalClosed { modal_id } => crate::ui::blocks::closed(self, modal_id),
                signal => home.store.signal(signal, now),
            },
            Update::Event { seq, event } => {
                let during_catch_up = home.connection != Connection::Online;
                let mut outbox_settled = false;
                if let rivet_core::Event::MessagePosted { nonce: Some(nonce), .. } = &event {
                    home.attach.finish_pending(*nonce);
                    if home.outbox_in_flight == Some(*nonce) {
                        home.outbox_in_flight = None;
                        outbox_settled = true;
                    }
                }
                let cache_copy = home.cache.is_some().then(|| event.clone());
                // Detect membership changes for the channel currently open in Details before `apply`
                // updates the store's confirmed member count.
                let details_membership_changed = self.details.channel.filter(|&ch| match &event {
                    rivet_core::Event::ChannelUpdated { channel } if channel.id == ch => {
                        home.store.confirmed_member_count(ch).is_some_and(|prev| prev != channel.member_count)
                    }
                    rivet_core::Event::MessagePosted { message, .. } if message.channel == ch => {
                        matches!(message.kind, MessageKind::Joined | MessageKind::Left | MessageKind::Notice)
                    }
                    _ => false,
                });
                let expand_candidate = match &event {
                    rivet_core::Event::MessagePosted { message, .. } | rivet_core::Event::MessageUpdated { message } => {
                        Some(message.clone())
                    }
                    _ => None,
                };
                let prev_message_files = match &event {
                    rivet_core::Event::MessageUpdated { message } => {
                        home.store.find_message(message.channel, message.thread, message.id).map(|prev| (prev.id, message_file_ids(prev)))
                    }
                    _ => None,
                };
                let notify_event = event.clone();
                let apps_may_have_changed = match &event {
                    rivet_core::Event::WorkspaceUpdated { .. } => true,
                    rivet_core::Event::MemberUpdated { member } => member.bot || member.id == home.store.me().id,
                    _ => false,
                };
                let sent_loading = home.later.sent_loading;
                let previous = home.store.seq();
                let was_guest = home.store.me().role == Role::Guest;
                let started = crate::profile::start();
                let applied = home.store.apply(seq, event);
                if applied.applied
                    && let Some(started) = started
                {
                    let scope = rivet_client::api::diagnostic_scope(home.store.workspace().id);
                    tracing::debug!(scope, seq = seq.0, elapsed_us = started.elapsed().as_micros() as u64, "store apply");
                    crate::profile::link(None, Some((scope, seq.0)));
                }
                if applied.applied {
                    // An admin can edit a public preview. Respect a change to its archive or access status.
                    if let rivet_core::Event::ChannelUpdated { channel } = &notify_event
                        && home.is_previewing()
                        && home.channel().is_some_and(|shown| shown.id == channel.id)
                    {
                        home.previewing = Some(channel.clone());
                    }
                    home.synced_at = Some(now);
                    if !was_guest && home.store.me().role == Role::Guest {
                        home.later.invalidate_sent_requests();
                        home.later.sent_hits.retain(|hit| home.store.channel(hit.channel.id).is_some());
                    }
                    if !home.later.sent_hits.is_empty()
                        && matches!(notify_event, rivet_core::Event::MessageUpdated { .. } | rivet_core::Event::MessagesPurged { .. })
                    {
                        home.store.sync_sent_hits(previous, &mut home.later.sent_hits);
                    }
                }
                if applied.workspace {
                    self.update_workspace_entry();
                }
                if let Some(event) = cache_copy {
                    self.cache_event(seq, &event, &applied);
                }
                self.react_to(applied.clone());
                self.sync_bookmarks();
                self.settings_event(&notify_event);
                if applied.applied {
                    self.lists_event(&notify_event);
                }
                self.on_files_gateway_event(&notify_event, prev_message_files);
                // An access change can cancel the first search before the tab has any results.
                if sent_loading
                    && self
                        .home
                        .as_ref()
                        .is_some_and(|home| home.later.open && home.later.tab == LaterTab::Sent && !home.later.sent_loading)
                {
                    self.load_sent();
                }
                if outbox_settled {
                    self.flush_outbox();
                }
                if let Some(ch) = details_membership_changed {
                    self.on_channel_membership_changed(ch);
                }
                if let Some(message) = expand_candidate {
                    self.request_expansions_for(&message);
                }
                if applied.applied {
                    crate::actions::news::publish(self, &notify_event);
                }
                self.on_gateway_event_notify(&notify_event, &applied, during_catch_up);
                self.on_gateway_event_status(seq, &notify_event);
                if apps_may_have_changed {
                    self.on_apps_workspace_event();
                    self.refresh_commands();
                }
            }
            Update::Reload => self.reload_workspace(),
            Update::SignedOut(error) => {
                if error.code == ErrorCode::Forbidden
                    && let Some(workspace) = self.home.as_ref().map(|home| home.store.workspace().id)
                {
                    self.removed_from_workspace(workspace, Some(error.message));
                } else {
                    self.forget();
                    self.sign_in.error = Some(error.message);
                }
            }
        }
    }

    /// Goes elsewhere when the open channel is gone, unselects peers who left view, reconciles
    /// remote drafts, and shows interactive toasts for due reminders.
    fn react_to(&mut self, applied: Applied) {
        if let Some(notice) = applied.reminder_due {
            self.push_due_toast(notice);
        }
        if applied.drafts {
            self.reconcile_remote_drafts();
        }
        if let Some((channel, thread)) = applied.reload_thread {
            self.reload_stale_thread(channel, thread);
        }
        if applied.threads {
            self.on_threads_store_event();
        }
        if applied.activity || applied.reload_activity {
            self.on_activity_store_event(applied.activity, applied.reload_activity);
        }
        let Some(home) = &mut self.home else { return };
        if applied.emoji {
            home.emoji_images.prune_removed(&home.store);
            self.sync_open_emoji_picker();
        }
        let Some(home) = &mut self.home else { return };
        if let Some(member) = applied.member
            && home.store.member(member).is_none()
        {
            self.browser.forget_chosen(member);
            self.details.forget_member(member);
            self.profile.forget_member(member);
            home.groups.forget_member(member);
        }
        if let Some(channel) = applied.channel
            && self.details.channel == Some(channel)
            && home.store.channel(channel).is_none()
        {
            self.details.close();
        }
        let shown = home.transcript.place().map(|place| place.channel);
        if let Some(channel) = applied.channel
            && home.store.channel(channel).is_none()
        {
            home.later.draft_sync.drop_channel(channel);
            let cancelled_ids = home.attach.drop_channel(channel);
            for id in cancelled_ids {
                self.backend.cancel_upload(id);
            }
        }
        let Some(home) = &mut self.home else { return };
        let gone = shown.is_some() && shown == applied.channel && shown.is_some_and(|id| home.store.channel(id).is_none());
        if !gone {
            return;
        }
        home.thread = None;
        home.transcript = Transcript::nowhere();
        let next = home.store.channels().min_by_key(|entry| (entry.channel.kind != ChannelKind::Public, entry.channel.name.clone()));
        if let Some(next) = next.map(|entry| entry.channel.id) {
            self.open_channel(next);
        }
    }

    /// Shows the reader's workspaces, to choose or add one, flushing unsent drafts first.
    pub fn leave_workspace(&mut self) {
        if !self.leave_canvas(Self::leave_workspace) {
            return;
        }
        self.pending_link = None;
        self.flush_all_drafts();
        self.save();
        self.cancel_switch();
        self.sign_in.busy = false;
        self.backend.unfollow();
        self.set_workspace(None);
        if let Some(home) = &mut self.home {
            home.apps.clear_secrets();
        }
        self.home = None;
        self.close_invite();
        self.close_workspace_pages();
        self.on_workspace_left_notifications();
        self.sign_in.error = None;
    }

    /// Closes every page and dialog that shows something from the open workspace.
    ///
    /// Call this before another workspace takes its place, so none of it stays on screen there.
    pub(crate) fn close_workspace_pages(&mut self) {
        self.canvases = Default::default();
        self.leave_lists();
        if let Some(home) = &mut self.home {
            home.reset_bookmarks();
        }
        self.browser.close();
        self.details.close();
        self.profile.reset();
        self.quick_switcher.close();
        self.search.close();
        self.directory.close();
        self.workspace_settings = None;
        self.file_browser.reset();
        self.inspector_over_utility = false;
    }

    /// Closes the workspace invite dialog and invalidates any in-flight invite request.
    pub fn close_invite(&mut self) {
        self.invite_asked += 1;
        self.invite = None;
    }

    /// Makes an invite to the workspace, for the reader to send.
    pub fn invite(&mut self) {
        self.invite_with_role(Role::Member);
    }

    /// Requests a fresh workspace invite granting `role`, clearing any previously issued code at
    /// once so a Member code can never be copied while a Guest code is loading.
    pub fn invite_with_role(&mut self, role: Role) {
        let can_pick_role = self.home.as_ref().is_some_and(|h| h.store.me().role >= Role::Admin);
        let role = if can_pick_role { role } else { Role::Member };
        let workspace = self.home.as_ref().map(|h| h.store.workspace().id);
        self.invite_asked += 1;
        let asked = self.invite_asked;
        self.invite = Some(InviteCode::loading(role));
        self.backend.call(CreateInvite { role, max_uses: None, expires_in_days: INVITE_DAYS }, move |app, answer| {
            if app.invite_asked != asked || app.home.as_ref().map(|h| h.store.workspace().id) != workspace {
                return;
            }
            let Some(dialog) = &mut app.invite else { return };
            if dialog.role != role {
                return;
            }
            match answer {
                Ok(invite) => {
                    dialog.issued = Some(IssuedInvite { code: invite.code, expires: invite.expires_at });
                    dialog.error = None;
                }
                Err(error) => {
                    dialog.issued = None;
                    dialog.error = Some(error.message.clone());
                    app.toast_error(error.message);
                }
            }
        });
    }

    /// Asks before signing out.
    pub fn ask_to_sign_out(&mut self) {
        if self.canvases.dirty() {
            self.confirm = Some(Confirm::new(
                "Sign out of Rivet?",
                "You will lose unsaved canvas changes and unsent drafts.",
                "Sign out",
                Self::sign_out,
            ));
            return;
        }
        self.confirm = Some(Confirm::new("Sign out of Rivet?", "Drafts you haven't sent are lost.", "Sign out", Self::sign_out));
    }

    /// Ends the session on the server and here.
    pub(crate) fn sign_out(&mut self) {
        // Nobody waits for the answer: a session that can't be ended now is useless without its token.
        self.backend.call(SignOut {}, |_, _| {});
        self.forget();
    }

    /// Forgets who was signed in, their token, and every encrypted workspace cache and key.
    pub(crate) fn forget(&mut self) {
        self.pending_link = None;
        self.switching = None;
        self.switch_action = None;
        let active_writer = self.home.as_mut().and_then(|home| home.cache.take());
        let open_ws = self.home.as_ref().map(|home| home.store.workspace().id);
        let server = self.backend.api().map(|api| api.server().clone()).or_else(|| self.saved.last_server.clone());
        if let Some((server, account)) = server.zip(self.account.take()) {
            let mut known_workspaces: Vec<WorkspaceId> = self.workspaces.iter().map(|entry| entry.workspace.id).collect();
            if let Some(ws) = open_ws {
                known_workspaces.push(ws);
            }
            if let Some(known) = self.saved.servers.iter_mut().find(|known| known.url == server) {
                known.last_account = None;
                if let Some(saved_account) = known.accounts.iter_mut().find(|saved| saved.id == account.id) {
                    if let Some(ws) = saved_account.last_workspace.take() {
                        known_workspaces.push(ws);
                    }
                    known_workspaces.extend(saved_account.last_channels.keys().copied());
                    saved_account.last_channels.clear();
                    saved_account.drafts.clear();
                }
            }
            self.wipe_account_caches(server.clone(), account.id, known_workspaces, active_writer);
            self.backend.background(
                move || saved::forget_token(&server, account.id),
                |_, forgotten| {
                    if let Err(error) = forgotten {
                        tracing::warn!(%error, "couldn't remove a token from the keychain");
                    }
                },
            );
        } else if let Some(writer) = active_writer {
            self.backend.background(move || writer.wipe_and_wait(), |_, ()| {});
        }
        if let Some(home) = &mut self.home {
            home.apps.clear_secrets();
        }
        self.home = None;
        self.save();
        self.backend.unfollow();
        self.backend.set_api(None);
        for transfer_id in self.actions.fail_all(ActionError::signed_out()) {
            self.backend.cancel_download(transfer_id);
        }
        self.workspaces.clear();
        // `mem::take` moves the typed server field out and leaves a default `TextEdit` in place.
        let server = std::mem::take(&mut self.sign_in.server);
        self.sign_in = SignIn { server, ..SignIn::default() };
        self.close_invite();
        self.close_workspace_pages();
        self.on_signed_out_notifications();
    }

    // What's kept

    /// What's kept about whoever is signed in.
    #[must_use]
    pub fn saved_account(&self) -> Option<&SavedAccount> {
        let (server, id) = (self.saved.last_server.as_ref()?, self.account.as_ref()?.id);
        self.saved.servers.iter().find(|known| known.url == *server)?.accounts.iter().find(|known| known.id == id)
    }

    /// Mutable reference to what's kept about whoever is signed in.
    pub(crate) fn saved_account_mut(&mut self) -> Option<&mut SavedAccount> {
        let (server, id) = (self.saved.last_server.as_ref()?, self.account.as_ref()?.id);
        self.saved.servers.iter_mut().find(|known| known.url == *server)?.accounts.iter_mut().find(|known| known.id == id)
    }

    /// Crate-visible mutable access to the active [`SavedAccount`], for recent emoji persistence.
    pub(crate) fn saved_account_mut_pub(&mut self) -> Option<&mut SavedAccount> {
        self.saved_account_mut()
    }

    /// Copies the open workspace's non-empty unsent text drafts into [`Self::saved`].
    ///
    /// Staged unsent file attachments stay in memory only and are forgotten after an app restart.
    pub fn sync_saved_drafts(&mut self) {
        let Some(home) = &mut self.home else { return };
        let workspace = home.store.workspace().id;
        let mut entries: Vec<SavedDraft> = home
            .drafts
            .iter()
            .filter_map(|(place, edit)| {
                let text = compose::to_markup(edit);
                (!text.trim().is_empty()).then_some(SavedDraft { channel: place.channel, thread: place.thread, text })
            })
            .collect();
        entries.sort_by_key(|draft| (draft.channel, draft.thread));
        home.drafts_dirty = false;
        if let Some(account) = self.saved_account_mut() {
            if entries.is_empty() {
                account.drafts.remove(&workspace);
            } else {
                account.drafts.insert(workspace, entries);
            }
        }
    }

    /// Queues what's kept between runs, including unsent drafts, to be written off the UI thread.
    pub fn save(&mut self) {
        if !self.saved_loaded {
            return;
        }
        self.sync_saved_drafts();
        if let Some(saver) = &self.saver {
            saver.save(self.saved.clone());
        }
    }

    /// Queues the current saved state, preferences, and workspace cache and waits for background
    /// writers to finish, for quitting.
    pub fn flush_save(&mut self) {
        let flush = self.prepare_flush();
        flush();
    }

    /// Queues the latest state and returns the disk waits so the updater can run them off the window thread.
    pub(crate) fn prepare_flush(&mut self) -> impl FnOnce() + Send + 'static {
        self.record_waiting_attachment_sends_failed();
        self.save();
        self.save_preferences();
        // Share the writers so the app can still save changes if a restart fails.
        let state = self.saver.clone();
        let preferences = self.preferences_saver.clone();
        let cache_dir = self.cache_store.as_ref().map(|store| store.dir.clone());
        move || {
            if let Some(saver) = state {
                saver.flush();
            }
            if let Some(saver) = preferences {
                saver.flush();
            }
            if let Some(dir) = cache_dir {
                // This includes both the open workspace and any recently detached writers.
                rivet_cache::flush_all_in(&dir);
            }
        }
    }

    // Channels

    /// Shows a channel the reader is in, or joins it first if they aren't.
    pub fn open_channel(&mut self, channel: ChannelId) {
        self.open_channel_with_focus(channel, true);
    }

    /// Shows a channel without moving keyboard focus into the composer.
    ///
    /// Used when arrowing through the sidebar so focus stays on the channel list.
    pub fn select_channel(&mut self, channel: ChannelId) {
        self.open_channel_with_focus(channel, false);
    }

    /// Opens `channel`, optionally moving keyboard focus into its composer.
    fn open_channel_with_focus(&mut self, channel: ChannelId, focus_composer: bool) {
        if !self.leave_canvas(move |s| s.open_channel_with_focus(channel, focus_composer)) {
            return;
        }
        if self.search.is_page() {
            self.search.close();
        }
        if self.browser.is_page() {
            self.browser.close();
        }
        self.directory.close();
        self.workspace_settings = None;
        if self.file_browser.open {
            self.file_browser.close();
        }
        let leaving: Vec<Place> = self
            .home
            .as_ref()
            .filter(|home| home.transcript.place().is_some_and(|place| place.channel != channel))
            .map(|home| [home.transcript.place(), home.thread.as_ref().and_then(Transcript::place)].into_iter().flatten().collect())
            .unwrap_or_default();
        for place in leaving {
            self.flush_draft(place);
        }
        let Some(home) = &mut self.home else { return };
        let Some(entry) = home.store.channel(channel) else {
            crate::actions::channels::dispatch_join(self, channel, |app, answer| app.entered(answer.map(|entry| entry.channel.id)));
            return;
        };
        let last_read = entry.membership.last_read;
        self.lists = Default::default();
        home.store.focus_list(None);
        home.later.open = false;
        home.later.schedule_menu = None;
        home.activity.close();
        home.threads_page.close();
        home.editing = None;
        home.message_menu = None;
        home.emoji_picker = None;
        home.heading_to = None;
        if home.pending_jump.is_some_and(|jump| jump.place.channel != channel) {
            home.pending_jump = None;
        }
        home.previewing = None;
        home.before_preview = None;
        home.record_recent(channel);
        if home.transcript.place().is_none_or(|place| place.channel != channel) {
            if let Some(prev) = home.transcript.place() {
                home.manual_unread.remove(&prev.channel);
            }
            home.transcript = Transcript::new(Place { channel, thread: None }, Some(last_read));
            home.thread = None;
        }
        if focus_composer {
            home.focus(Place { channel, thread: None });
        }
        let workspace = home.store.workspace().id;
        let dirty = home.drafts_dirty;
        if let Some(account) = self.saved_account_mut() {
            account.last_channels.insert(workspace, channel);
        }
        if dirty {
            self.save();
        }
        self.changed();
    }

    /// Opens an existing direct message with `member`, or asks the server to start one.
    pub fn open_or_start_direct(&mut self, member: MemberId) {
        let existing = self.home.as_ref().and_then(|home| {
            let me = home.store.me().id;
            home.store.channels().find_map(|entry| {
                if entry.channel.kind != ChannelKind::Dm {
                    return None;
                }
                let matches = if member == me {
                    entry.channel.dm_members.len() == 1 && entry.channel.dm_members[0] == me
                } else {
                    entry.channel.dm_members.len() == 2
                        && entry.channel.dm_members.contains(&me)
                        && entry.channel.dm_members.contains(&member)
                };
                matches.then_some(entry.channel.id)
            })
        });
        if let Some(channel) = existing {
            self.open_channel(channel);
        } else {
            let members = if self.home.as_ref().is_some_and(|home| home.store.me().id == member) { Vec::new() } else { vec![member] };
            self.open_direct(members);
        }
    }

    /// Opens `member`'s profile in the right-hand profile pane.
    pub fn open_member_profile(&mut self, member: MemberId) {
        self.open_profile(member);
    }

    /// Opens an unjoined public channel in read-only preview mode so the reader can inspect its
    /// messages before joining.
    pub fn preview_channel(&mut self, channel: Channel) {
        if self.home.as_ref().is_some_and(|home| home.store.channel(channel.id).is_some()) {
            self.open_channel(channel.id);
            return;
        }
        self.enter_channel_preview(channel);
        self.changed();
    }

    /// Switches the main panel into read-only preview state for an unjoined public `channel`
    /// without firing `changed` yet, so callers jumping to a specific message can queue an
    /// `Anchor::Around` jump through [`App::open_message_link`] without racing `Anchor::Latest`.
    pub(crate) fn enter_channel_preview(&mut self, channel: Channel) {
        if self.search.is_page() {
            self.search.close();
        }
        if self.browser.is_page() {
            self.browser.close();
        }
        self.directory.close();
        self.workspace_settings = None;
        if self.file_browser.open {
            self.file_browser.close();
        }
        let Some(home) = &mut self.home else { return };
        if home.before_preview.is_none()
            && let Some(prev) = home.transcript.place().map(|p| p.channel).filter(|id| home.store.channel(*id).is_some())
        {
            home.before_preview = Some(prev);
        }
        home.editing = None;
        home.message_menu = None;
        home.emoji_picker = None;
        self.lists = Default::default();
        home.store.focus_list(None);
        home.later.open = false;
        home.later.schedule_menu = None;
        home.activity.close();
        home.threads_page.close();
        home.thread = None;
        let id = channel.id;
        home.previewing = Some(channel);
        home.transcript = Transcript::new(Place { channel: id, thread: None }, None);
    }

    /// Leaves read-only channel preview mode, returning to the prior joined channel and optionally
    /// reopening the channel browser.
    pub fn exit_preview(&mut self, return_to_browser: bool, tx: &mut Tx) {
        let fallback = self.home.as_mut().and_then(|home| {
            home.previewing = None;
            home.before_preview.take().filter(|id| home.store.channel(*id).is_some()).or_else(|| {
                home.store
                    .channels()
                    .min_by_key(|entry| (entry.channel.kind != ChannelKind::Public, entry.channel.name.as_str()))
                    .map(|entry| entry.channel.id)
            })
        });
        if let Some(channel) = fallback {
            self.open_channel_with_focus(channel, !return_to_browser);
        } else if let Some(home) = &mut self.home {
            home.transcript = Transcript::nowhere();
            self.changed();
        }
        if return_to_browser {
            self.open_channel_browser(tx);
        }
    }

    /// Recent searches saved locally for the open workspace, newest first.
    #[must_use]
    pub fn recent_searches(&self) -> &[String] {
        let Some(workspace) = self.home.as_ref().map(|home| home.store.workspace().id) else { return &[] };
        self.saved_account().and_then(|account| account.recent_searches.get(&workspace)).map_or(&[], Vec::as_slice)
    }

    /// Records `query` in the open workspace's local recent searches and queues a save.
    pub fn record_recent_search(&mut self, query: &str) {
        let Some(workspace) = self.home.as_ref().map(|home| home.store.workspace().id) else { return };
        if query.trim().is_empty() {
            return;
        }
        if let Some(account) = self.saved_account_mut() {
            let list = account.recent_searches.entry(workspace).or_default();
            record_recent_search(list, query);
        }
        self.save();
    }

    /// Removes one saved recent search from the open workspace and queues a save.
    pub fn remove_recent_search(&mut self, query: &str) {
        let Some(workspace) = self.home.as_ref().map(|home| home.store.workspace().id) else { return };
        if let Some(account) = self.saved_account_mut()
            && let Some(list) = account.recent_searches.get_mut(&workspace)
        {
            remove_recent_search(list, query);
            if list.is_empty() {
                account.recent_searches.remove(&workspace);
            }
        }
        self.save();
    }

    /// Clears every saved recent search for the open workspace and queues a save.
    pub fn clear_recent_searches(&mut self) {
        let Some(workspace) = self.home.as_ref().map(|home| home.store.workspace().id) else { return };
        if let Some(account) = self.saved_account_mut() {
            account.recent_searches.remove(&workspace);
        }
        self.save();
    }

    /// Default focus target when returning from a modal or utility page to what sits underneath.
    #[must_use]
    pub fn default_return_focus(&self) -> Option<String> {
        if self.profile.open.is_some() {
            return Some("close-profile".to_owned());
        }
        if let Some(home) = &self.home {
            if let Some(place) = home.thread.as_ref().and_then(Transcript::place) {
                return Some(crate::pages::composer::composer_key(place).to_owned());
            }
            if !home.is_previewing()
                && let Some(place) = home.transcript.place()
            {
                return Some(crate::pages::composer::composer_key(place).to_owned());
            }
        }
        Some("find".to_owned())
    }

    /// Restores keyboard focus to `saved`, falling back to [`Self::default_return_focus`].
    pub fn restore_focus(&self, saved: Option<String>, tx: &mut Tx) {
        if let Some(key) = saved.or_else(|| self.default_return_focus()) {
            tx.focus_when_shown(key, false);
        }
    }

    /// Opens the direct message with these people, closing any open profile pane once the DM opens.
    pub fn open_direct(&mut self, members: Vec<MemberId>) {
        let workspace = self.home.as_ref().map(|home| home.store.workspace().id);
        crate::actions::channels::dispatch_open_direct(self, members, move |app, answer| {
            if app.home.as_ref().map(|home| home.store.workspace().id) != workspace {
                return;
            }
            if answer.is_ok() {
                app.profile.open = None;
                app.profile.close_hover_card();
            }
            app.entered(answer.map(|entry| entry.channel.id));
        });
    }

    /// Shows a channel just joined or made. The answer often comes before the event that adds the
    /// channel to the store. Then [`changed`](Self::changed) opens it when the event arrives.
    pub fn entered(&mut self, channel: Result<ChannelId, ApiError>) {
        match channel {
            Ok(channel) if self.home.as_ref().is_some_and(|home| home.store.channel(channel).is_some()) => {
                self.browser.close();
                self.open_channel(channel);
            }
            Ok(channel) => {
                self.browser.close();
                let Some(home) = &mut self.home else { return };
                home.heading_to = Some(channel);
                // Without the gateway no event comes, so this loads the workspace with the channel in it.
                if home.connection != Connection::Online {
                    if home.reload.is_some() {
                        self.reload_workspace();
                    } else {
                        self.refresh_workspace();
                    }
                }
            }
            Err(error) => self.toast_error(error.message),
        }
    }

    /// Leaves a channel.
    pub fn leave_channel(&mut self, channel: ChannelId) {
        crate::actions::channels::dispatch_leave(self, channel, |app, answer| app.report(answer));
    }

    /// Opens a message's thread beside the conversation.
    pub fn open_thread(&mut self, message: MessageId) {
        if !self.leave_canvas(move |s| s.open_thread(message)) {
            return;
        }
        if let Some(prev) = self.home.as_ref().and_then(|h| h.thread.as_ref()).and_then(Transcript::place)
            && prev.thread != Some(message)
        {
            self.flush_draft(prev);
        }
        if let Some(home) = &mut self.home {
            self.lists = Default::default();
            home.store.focus_list(None);
            home.later.open = false;
            home.later.schedule_menu = None;
            home.activity.close();
            home.threads_page.close();
        }
        let over_utility = self.showing_utility_page();
        let Some(home) = &mut self.home else { return };
        let Some(place) = home.transcript.place() else { return };
        let place = Place { channel: place.channel, thread: Some(message) };
        self.profile.open = None;
        self.inspector_over_utility = over_utility;
        home.thread = Some(Transcript::new(place, None));
        home.focus(place);
        self.pane.set_open(true);
        self.changed();
    }

    /// Closes the thread.
    pub fn close_thread(&mut self) {
        self.inspector_over_utility = false;
        if let Some(prev) = self.home.as_ref().and_then(|h| h.thread.as_ref()).and_then(Transcript::place) {
            self.flush_draft(prev);
        }
        if let Some(home) = &mut self.home {
            home.later.schedule_menu = None;
            home.thread = None;
            if let Some(place) = home.transcript.place() {
                home.focus(place);
            }
        }
        self.changed();
    }

    // Messages

    /// Asks for the newest messages of any conversation on show that has none yet, plus the open
    /// channel's pins and the member's saved items once per session.
    fn load_if_empty(&mut self) {
        let Some(home) = &self.home else { return };
        let jump_place = home.pending_jump.map(|jump| jump.place);
        let empty: Vec<Place> = [Some(&home.transcript), home.thread.as_ref()]
            .into_iter()
            .flatten()
            .filter(|t| t.wants_first_page(&home.store))
            .filter_map(Transcript::place)
            .filter(|place| Some(*place) != jump_place)
            .collect();
        let need_pins = home
            .transcript
            .place()
            .map(|place| place.channel)
            .filter(|channel| !home.store.pins_loaded(*channel) && !home.pins_retry.contains_key(channel));
        let need_saved = !home.saved_loaded && home.saved_retry.is_none();
        let need_saved_state = (home.later.open
            && home.later.tab == crate::later::LaterTab::Saved
            && home.later.saved_filter != core_saved::SavedState::InProgress
            && !home.later.saved_states_loaded.contains(&home.later.saved_filter)
            && !home.later.saved_state_retry.contains_key(&home.later.saved_filter))
        .then_some(home.later.saved_filter);
        let include_completed = home.later.show_completed_reminders;
        let need_reminders = if include_completed {
            !home.later.completed_reminders_loaded && home.later.reminders_retry.is_none()
        } else {
            !home.store.reminders_loaded() && home.later.reminders_retry.is_none()
        };
        let need_scheduled = !home.store.scheduled_loaded() && home.later.scheduled_retry.is_none();
        let need_drafts = !home.store.drafts_loaded() && home.later.drafts_retry.is_none();
        for place in empty {
            self.load(place, Anchor::Latest);
        }
        if let Some(channel) = need_pins {
            self.load_pins(channel);
        }
        if need_saved {
            self.load_saved(None);
        }
        if let Some(state) = need_saved_state {
            self.load_saved_state(state, None);
        }
        if need_reminders {
            self.load_reminders(include_completed);
        }
        if need_scheduled {
            self.load_scheduled();
        }
        if need_drafts {
            self.load_drafts();
        }
    }

    /// Fetches pinned messages for `channel` and stores them in [`Store`], retrying with
    /// exponential backoff on transport failure or when the store refuses a stale snapshot.
    pub(crate) fn load_pins(&mut self, channel: ChannelId) {
        let now = self.now;
        let Some(home) = &mut self.home else { return };
        if home.store.pins_loaded(channel) {
            home.pins_retry.remove(&channel);
            return;
        }
        if home.pins_retry.get(&channel).is_some_and(|retry| !retry.ready(now)) {
            return;
        }
        home.pins_retry.entry(channel).or_insert_with(Retry::in_flight).next_at = None;
        crate::actions::messages::dispatch_pins_list(self, channel, move |app, answer| {
            let now = app.now;
            let Some(home) = &mut app.home else { return };
            let stored = matches!(answer, Ok((_, true)));
            if stored || home.store.pins_loaded(channel) || home.store.channel(channel).is_none() {
                home.pins_retry.remove(&channel);
            } else {
                home.pins_retry.entry(channel).or_insert_with(Retry::in_flight).failed(now);
            }
        });
    }

    /// Clears any backoff for `channel`'s `pins.list` retry and fetches it immediately.
    pub(crate) fn reload_pins(&mut self, channel: ChannelId) {
        if let Some(home) = &mut self.home {
            home.pins_retry.remove(&channel);
        }
        self.load_pins(channel);
    }

    /// Reports whether `pins.list` for `channel` failed at least once and is waiting to retry.
    #[must_use]
    pub(crate) fn pins_load_failed(&self, channel: ChannelId) -> bool {
        self.home.as_ref().is_some_and(|home| home.pins_retry.get(&channel).is_some_and(|retry| retry.failures > 0))
    }

    /// Fetches one page of the signed-in member's in-progress saved items and follows `next`,
    /// retrying with exponential backoff on failure or when the store refuses a stale snapshot.
    fn load_saved(&mut self, after: Option<String>) {
        let now = self.now;
        let Some(home) = &mut self.home else { return };
        if after.is_none() {
            if home.saved_loaded {
                home.saved_retry = None;
                return;
            }
            if home.saved_retry.is_some_and(|retry| !retry.ready(now)) {
                return;
            }
            home.saved_retry.get_or_insert_with(Retry::in_flight).next_at = None;
        }
        crate::actions::messages::dispatch_saved_list(
            self,
            core_saved::List { state: core_saved::SavedState::InProgress, after, limit: core_saved::MAX_PAGE },
            |app, answer| {
                let now = app.now;
                match answer {
                    Ok((output, stored)) => {
                        if !stored {
                            if let Some(home) = &mut app.home {
                                home.saved_retry.get_or_insert_with(Retry::in_flight).failed(now);
                            }
                            return;
                        }
                        if output.next.is_some() {
                            app.load_saved(output.next);
                        } else if let Some(home) = &mut app.home {
                            home.saved_loaded = true;
                            home.saved_retry = None;
                        }
                    }
                    Err(_) => {
                        if let Some(home) = &mut app.home {
                            home.saved_retry.get_or_insert_with(Retry::in_flight).failed(now);
                        }
                    }
                }
            },
        );
    }

    /// Asks for a page of messages, unless one is already on its way for this place.
    ///
    /// Returns `true` when a new `messages.history` request was sent.
    pub fn load(&mut self, place: Place, from: Anchor) -> bool {
        let Some(transcript) = self.home.as_mut().and_then(|home| home.transcript_at(place)) else { return false };
        if !transcript.start_loading() {
            return false;
        }
        let request = History { channel: place.channel, thread: place.thread, from, limit: PAGE };
        let req_copy = request.clone();
        crate::actions::messages::dispatch_history(self, request, ReadTarget::Window, move |app, answer| {
            app.loaded(place, &req_copy, answer);
        });
        true
    }

    /// Applies a finished `messages.history` answer to the store and clears the loading state.
    ///
    /// The store refuses a page that's too old to bring up to date. This then asks for it again,
    /// unless a queued `rivet://` message jump is waiting to load around a specific message.
    fn loaded(&mut self, place: Place, request: &History, answer: Result<(HistoryOutput, bool), ApiError>) {
        let Some(home) = &mut self.home else { return };
        let failed = answer.as_ref().err().map(|error| error.message.clone());
        let had_error = failed.is_some();
        let refused = matches!(answer, Ok((_, false)));
        if let Some(transcript) = home.transcript_at(place) {
            transcript.finish_loading(failed);
        }
        let queued_jump = home.pending_jump.is_some_and(|jump| jump.place == place && !jump.requested);
        if queued_jump {
            self.complete_jump_if_ready(place, false);
            return;
        }
        // `changed` asks for a first page by itself while there's none, so only the others (or a
        // refused `Anchor::Latest` requested for a jump) are asked for here.
        let retry_jump_latest = home.pending_jump.is_some_and(|jump| jump.place == place && jump.requested);
        if refused && (!matches!(request.from, Anchor::Latest) || retry_jump_latest) {
            self.load(place, request.from);
            return;
        }
        if !refused && !had_error {
            self.cache_timeline(place);
            self.complete_jump_if_ready(place, had_error);
        } else if !refused {
            self.complete_jump_if_ready(place, had_error);
        }
    }

    /// Asks for the page before what's shown, when the reader nears the top.
    pub fn load_older(&mut self, place: Place) {
        let Some(home) = &self.home else { return };
        let timeline = place.thread.map_or_else(|| home.store.timeline(place.channel), |thread| home.store.thread(thread));
        if let Some(seq) = timeline.filter(|t| t.more_before()).and_then(|t| t.oldest_seq()) {
            self.load(place, Anchor::Before(seq));
        }
    }

    /// Asks for the page after what's shown when viewing older history from a message link jump.
    pub fn load_newer(&mut self, place: Place) {
        let Some(home) = &self.home else { return };
        let timeline = place.thread.map_or_else(|| home.store.timeline(place.channel), |thread| home.store.thread(thread));
        if let Some(seq) = timeline.filter(|t| t.more_after()).and_then(|t| t.newest_seq()) {
            self.load(place, Anchor::After(seq));
        }
    }

    /// Sends what's written and attached in a place.
    ///
    /// A message can carry files with no text. If file checks, uploads or renames still run, this marks
    /// the composer as waiting and sends automatically once they finish. If any upload failed,
    /// nothing is sent and nothing is lost.
    pub fn send(&mut self, place: Place) {
        let Some(home) = &self.home else { return };
        if home.later.is_scheduling(place) || home.slash.running.contains(&place) {
            return;
        }
        if home.drafts.get(&place).is_some_and(|d| d.text.starts_with('/')) {
            self.run_slash(place);
        } else {
            self.send_as(place, None);
        }
    }

    /// Queues the current draft, optionally replacing its text with a command's result.
    pub(crate) fn send_as(&mut self, place: Place, replacement: Option<(rivet_core::message::PostKind, String)>) {
        let now = self.now;
        let Some(home) = &mut self.home else { return };
        if home.later.is_scheduling(place) {
            return;
        }
        let (kind, raw) = replacement.unwrap_or_else(|| (Default::default(), compose::to_markup(home.draft(place))));
        let text = raw.trim().to_owned();
        let has_files = home.attach.has_files(place);
        if text.is_empty() && !has_files {
            return;
        }
        if let Some(draft_files) = home.attach.drafts.get_mut(&place) {
            if draft_files.has_failed() {
                draft_files.waiting_to_send = false;
                self.toast_error("Fix or remove failed uploads before sending.");
                return;
            }
            if draft_files.has_in_flight() {
                draft_files.waiting_to_send = true;
                draft_files.announcement = "Waiting for uploads to finish before sending.".to_owned();
                return;
            }
        }
        let files: Vec<rivet_core::file::File> = home
            .attach
            .drafts
            .remove(&place)
            .map(|draft| {
                draft
                    .items
                    .into_iter()
                    .filter_map(|item| match item.state {
                        UploadState::Ready(file) => Some(file),
                        UploadState::Uploading { .. } | UploadState::Failed(_) => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        if home.attach.renaming.as_ref().is_some_and(|r| r.place == place) {
            home.attach.renaming = None;
        }
        let file_ids: Vec<rivet_core::FileId> = files.iter().map(|file| file.id).collect();
        let draft = home.draft(place);
        let focused = draft.focused;
        *draft = TextEdit::default();
        draft.focused = focused;
        home.composers.remove(&place);
        home.drafts_dirty = true;
        home.typing_told = None;
        let broadcast = place.thread.is_some() && home.broadcast_places.remove(&place);
        if place.thread.is_none() || broadcast {
            home.manual_unread.remove(&place.channel);
        }
        let nonce = Uuid::new_v4();
        let post = Post { channel: place.channel, text, thread: place.thread, broadcast, nonce, files: file_ids, kind, blocks: Vec::new() };
        home.attach.record_pending(nonce, files);
        home.store.post_started(&post, now);
        if let Some(transcript) = home.transcript_at(place) {
            transcript.follow();
        }
        let send_now = home.connection == Connection::Online && home.outbox_in_flight.is_none();
        if send_now {
            home.outbox_in_flight = Some(nonce);
        }
        self.cache_pending_send(nonce);
        if send_now {
            self.dispatch_post(post);
        }
        self.clear_synced_draft(place);
        self.save();
        self.changed();
    }

    /// Sends a message again after it failed. It can't be posted twice, as its nonce stays the same.
    ///
    /// Reads channel, thread, broadcast, text, and attached file IDs from the pending send tracked
    /// under `nonce` so retrying a failed send (including a broadcast thread reply with files from
    /// the main channel) keeps both its thread and its files in original tile order.
    pub fn retry(&mut self, place: Place, nonce: Uuid, text: String) {
        if self.home.as_ref().is_some_and(|home| home.store.pending_missing_files(nonce)) {
            self.toast_error("Attach the missing file again before sending.");
            return;
        }
        let fallback_post = {
            let Some(home) = &mut self.home else { return };
            let pending = home.store.pending_send(nonce);
            let attach_files = home.attach.pending_file_ids(nonce);
            home.store.post_retried(nonce);
            match pending {
                Some(_) => None,
                None => Some(Post {
                    channel: place.channel,
                    text,
                    thread: place.thread,
                    broadcast: false,
                    nonce,
                    files: attach_files,
                    kind: Default::default(),
                    blocks: Vec::new(),
                }),
            }
        };
        self.cache_pending_send(nonce);
        if let Some(post) = fallback_post {
            self.dispatch_post(post);
        } else {
            self.flush_outbox();
        }
        self.changed();
    }

    /// Gives up on a message that failed.
    pub fn discard(&mut self, nonce: Uuid) {
        if let Some(home) = &mut self.home {
            if home.outbox_in_flight == Some(nonce) {
                home.outbox_in_flight = None;
            }
            home.attach.finish_pending(nonce);
            home.store.post_discarded(nonce);
        }
        self.cache_remove_pending(nonce);
        self.flush_outbox();
        self.changed();
    }

    /// What the field in a place edits.
    pub fn draft(&mut self, place: Place) -> &mut TextEdit {
        self.home.as_mut().map_or(&mut self.stray, |home| home.draft(place))
    }

    /// What the field over a message being edited edits.
    pub fn editing(&mut self) -> &mut TextEdit {
        self.home.as_mut().and_then(|home| home.editing.as_mut()).map_or(&mut self.stray, |editing| &mut editing.edit)
    }

    /// Starts editing a message in place, restoring its mention pills and unescaped text.
    pub fn start_editing(&mut self, place: Place, message: &Message) {
        self.pause_link_for_edit();
        self.next_edit_session += 1;
        let session = self.next_edit_session;
        let Some(home) = &mut self.home else { return };
        let mut edit = compose::from_markup(&message.text, home);
        let original_markup = compose::to_markup(&edit).trim().to_owned();
        edit.focused = true;
        for draft in home.drafts.values_mut() {
            draft.focused = false;
        }
        home.attach.drop_hover = None;
        home.attach.renaming = None;
        home.editing = Some(Editing {
            session,
            message: message.id,
            place,
            edit,
            original_markup,
            submitted: None,
            saving: false,
            error: None,
            ui: ComposerState::default(),
        });
    }

    /// Starts editing the reader's most recent non-deleted message in `place`. Returns `true` if
    /// one was found.
    pub fn edit_last_message(&mut self, place: Place, tx: &mut Tx) -> bool {
        let last = self.home.as_ref().and_then(|home| {
            let me = home.store.me().id;
            let timeline = place.thread.map_or_else(|| home.store.timeline(place.channel), |t| home.store.thread(t))?;
            timeline.items().iter().rev().find_map(|item| match item {
                Item::Message(message) if message.author == me && !message.deleted && message.kind.is_user() => Some(message.clone()),
                _ => None,
            })
        });
        let Some(message) = last else { return false };
        self.start_editing(place, &message);
        tx.focus_when_shown("edit-field", false);
        true
    }

    /// Cancels inline message editing and returns focus to the conversation's composer.
    pub fn cancel_editing(&mut self, tx: &mut Tx) {
        if let Some(home) = &mut self.home
            && let Some(editing) = home.editing.take()
        {
            home.focus(editing.place);
            tx.focus(crate::pages::composer::composer_key(editing.place), false);
            self.resolve_pending_link(Some(tx));
        }
    }

    /// Saves the message being edited, keeping the text in place until the server confirms.
    ///
    /// Does nothing and closes the editor when the text is unchanged.
    pub fn finish_editing(&mut self) {
        let Some(home) = &mut self.home else { return };
        let Some(editing) = home.editing.as_mut() else { return };
        if editing.saving {
            return;
        }
        let session = editing.session;
        let message = editing.message;
        let submitted_raw = compose::to_markup(&editing.edit);
        let text = submitted_raw.trim().to_owned();
        if text.is_empty() {
            self.ask_to_delete(message);
            return;
        }
        if text == editing.original_markup {
            if let Some(done) = home.editing.take() {
                home.focus(done.place);
            }
            self.resolve_pending_link(None);
            return;
        }
        editing.saving = true;
        // What was saved is final, so an answer that's still to come mustn't change it.
        editing.ui.refining = None;
        editing.submitted = Some(submitted_raw.clone());
        editing.error = None;
        let submitted_trimmed = text.clone();
        // Record the event sequence before sending so a stale edit reply cannot overwrite a newer
        // gateway update that arrives first.
        let since = home.store.seq();
        crate::actions::messages::dispatch_edit(self, message, text, since, move |app, answer| {
            app.edit_finished(session, submitted_raw, submitted_trimmed, answer);
        });
    }

    /// Handles the server's answer to an inline edit, closing the editor only when the reply
    /// belongs to the open edit session and the text has not changed since Save was pressed.
    pub fn edit_finished(&mut self, session: u64, submitted_raw: String, submitted_trimmed: String, answer: Result<Message, ApiError>) {
        let Some(home) = &mut self.home else { return };
        let matches_session = home.editing.as_ref().is_some_and(|e| e.session == session);
        match answer {
            Ok(_) => {
                if matches_session {
                    let unchanged_since_save = home.editing.as_ref().is_some_and(|e| compose::to_markup(&e.edit) == submitted_raw);
                    if unchanged_since_save {
                        if let Some(editing) = home.editing.take() {
                            home.focus(editing.place);
                        }
                    } else if let Some(editing) = home.editing.as_mut() {
                        // The reader kept editing while Save ran; keep the newer text open and advance
                        // the saved baseline to what the server now stores.
                        editing.saving = false;
                        editing.submitted = None;
                        editing.original_markup = submitted_trimmed;
                    }
                }
                let finished = matches_session && home.editing.is_none();
                if finished {
                    self.resolve_pending_link(None);
                }
            }
            Err(error) => {
                if let Some(editing) = home.editing.as_mut().filter(|e| e.session == session) {
                    editing.saving = false;
                    editing.submitted = None;
                    editing.error = Some(error.message);
                } else {
                    // That editor is gone, so a notice is the only place left for the error.
                    self.toast_error(error.message);
                }
            }
        }
    }

    /// Tells others that the reader is writing, every few seconds while they are.
    pub fn typed(&mut self, place: Place) {
        let now = self.now;
        let Some(home) = &mut self.home else { return };
        let recently = home.typing_told.is_some_and(|(at, when)| at == place && now.as_second() - when.as_second() < TYPING_EVERY);
        if recently || home.draft(place).text.trim().is_empty() {
            return;
        }
        home.typing_told = Some((place, now));
        self.backend.tell(ClientFrame::Typing { channel: place.channel, thread: place.thread });
    }

    /// Marks the open channel as read while it is on screen and the reader is at its newest message.
    fn mark_read(&mut self) {
        if !self.focused || !self.channel_visible() {
            return;
        }
        let now = self.now;
        let Some(home) = &mut self.home else { return };
        if !home.transcript.at_end() {
            return;
        }
        let Some(entry) = home.transcript.place().and_then(|place| home.store.channel(place.channel)) else { return };
        let (channel, newest, read) = (entry.channel.id, entry.channel.last_seq, entry.membership.last_read);
        let shown = home.store.timeline(channel).is_some_and(|timeline| !timeline.more_after());
        if !shown
            || home.manual_unread.contains_key(&channel)
            || newest <= read
            || home.read_told.get(&channel).is_some_and(|told| *told >= newest)
            || home.read_retry.get(&channel).is_some_and(|retry| !retry.ready(now))
        {
            return;
        }
        home.read_told.insert(channel, newest);
        if let Some(retry) = home.read_retry.get_mut(&channel) {
            retry.next_at = None;
        }
        self.backend.call(MarkRead { channel, seq: newest }, move |app, answer| {
            let Some(home) = &mut app.home else { return };
            match answer {
                Ok(_) => {
                    home.read_retry.remove(&channel);
                }
                Err(_) => {
                    if home.read_told.get(&channel) == Some(&newest) {
                        home.read_told.remove(&channel);
                    }
                    home.read_retry.entry(channel).or_insert_with(Retry::in_flight).failed(app.now);
                }
            }
        });
    }

    // Notices

    /// Shows a notice for a few seconds.
    pub fn toast(&mut self, text: impl Into<String>) {
        self.push_toast(text.into(), false);
    }

    /// Says that something went wrong.
    pub fn toast_error(&mut self, text: impl Into<String>) {
        self.push_toast(text.into(), true);
    }

    /// Says why a call failed. What it changed arrives as an event, so success needs nothing.
    pub fn report<T>(&mut self, answer: Result<T, ApiError>) {
        if let Err(error) = answer {
            self.toast_error(error.message);
        }
    }

    /// Appends a toast with an expiry time and drops the oldest entries past four.
    fn push_toast(&mut self, text: String, error: bool) {
        self.next_id += 1;
        let seconds = if error { 8 } else { 4 };
        // The clock is the window's, so a notice in a snapshot stays.
        let until = self.now.saturating_add(jiff::SignedDuration::from_secs(seconds)).unwrap_or(Timestamp::MAX);
        self.toasts.push(Toast { id: self.next_id, text, error, until, due: None });
        // More than a few say nothing that the newest don't.
        let excess = self.toasts.len().saturating_sub(4);
        self.toasts.drain(..excess);
    }

    /// Shows an interactive toast with Open, Complete, and Remind me later buttons when a reminder
    /// or saved item reaches its due time while the app is open.
    ///
    /// A person who is in another app gets a desktop notification too.
    pub fn push_due_toast(&mut self, notice: ReminderNotice) {
        self.next_id += 1;
        let (text, target) = match notice {
            ReminderNotice::Reminder(r) => {
                let summary = if !r.text.is_empty() {
                    r.text.clone()
                } else {
                    self.home
                        .as_ref()
                        .and_then(|home| {
                            let (ch, msg_id) = (r.channel?, r.message?);
                            let msg = home.store.find_message(ch, None, msg_id)?;
                            Some(format!("{}: {}", home.member_name(msg.author), home.plain(&msg.text)))
                        })
                        .unwrap_or_else(|| "Reminder about a message".to_owned())
                };
                (summary, DueToastTarget::Reminder { id: r.id, channel: r.channel, message: r.message, text: r.text })
            }
            ReminderNotice::SavedItem(entry) => {
                let summary = self
                    .home
                    .as_ref()
                    .and_then(|home| {
                        let msg = home
                            .store
                            .saved_item(entry.message)
                            .and_then(|r| r.message.as_ref())
                            .or_else(|| home.store.find_message(entry.channel, None, entry.message))?;
                        Some(format!("{}: {}", home.member_name(msg.author), home.plain(&msg.text)))
                    })
                    .unwrap_or_else(|| "Saved message is due".to_owned());
                (summary, DueToastTarget::SavedItem { message: entry.message, channel: entry.channel })
            }
        };
        self.notify_due(&target, &text);
        let until = self.now.saturating_add(jiff::SignedDuration::from_secs(60)).unwrap_or(Timestamp::MAX);
        self.toasts.push(Toast { id: self.next_id, text, error: false, until, due: Some(target) });
        let excess = self.toasts.len().saturating_sub(4);
        self.toasts.drain(..excess);
    }

    // Preferences and keyboard navigation

    /// Opens the Preferences dialog at `section`.
    pub fn open_preferences(&mut self, section: Section) {
        self.workspace_menu = false;
        self.preferences_open = Some(section);
        if section == Section::Notifications
            && let Some(home) = &self.home
        {
            self.notifications.sync_schedule_editor(home.store.workspace().id, home.store.me().dnd_schedule.as_ref());
        }
        if section == Section::Writing {
            // The person may have installed a tool or signed in to one since the last time.
            self.check_providers();
        }
        if section == Section::General {
            // Query real OS autostart state in case the person changed it outside Rivet.
            self.refresh_autostart();
        }
    }

    /// Closes the Preferences dialog.
    pub fn close_preferences(&mut self) {
        self.preferences_open = None;
        // An API key that was typed and not saved doesn't stay in memory.
        self.writing.key = TextEdit::default();
        self.writing.error = None;
        self.writing.close_menus();
        self.notifications.custom_pause_open = false;
        self.notifications.keyword_error = None;
        self.notifications.custom_pause_error = None;
        self.notifications.schedule_error = None;
    }

    /// Queues local preferences to be written off the UI thread when persistence is configured.
    pub fn save_preferences(&self) {
        if let Some(saver) = &self.preferences_saver {
            saver.save(self.preferences.clone());
        }
    }

    /// Changes light, dark, or system appearance, updates window chrome, and saves immediately.
    pub fn set_appearance(&mut self, appearance: Appearance, tx: &mut rune::Tx) {
        if self.apply_appearance(appearance, Some(tx)) {
            self.save_preferences();
        }
    }

    /// Updates the preference and the window together. The caller saves any changes in one batch.
    pub(crate) fn apply_appearance(&mut self, appearance: Appearance, tx: Option<&mut Tx>) -> bool {
        if self.preferences.appearance == appearance {
            return false;
        }
        self.preferences.appearance = appearance;
        let scheme = appearance.color_scheme();
        if let Some(tx) = tx {
            tx.set_color_scheme(scheme);
        } else {
            self.backend.set_color_scheme(scheme);
        }
        true
    }

    /// Changes the active colour theme and saves immediately.
    pub fn set_theme(&mut self, theme: ThemeId) {
        if self.preferences.theme == theme {
            return;
        }
        self.preferences.theme = theme;
        self.save_preferences();
    }

    /// Changes the message layout density and saves immediately.
    pub fn set_density(&mut self, density: Density) {
        if self.preferences.density == density {
            return;
        }
        self.preferences.density = density;
        self.save_preferences();
    }

    /// Moves text size one step larger (`up == true`) or smaller (`up == false`), saving if changed.
    pub fn step_text_size(&mut self, up: bool) {
        let changed = if up { self.preferences.step_text_up() } else { self.preferences.step_text_down() };
        if changed {
            self.save_preferences();
        }
    }

    /// Resets text size to 100%, saving if changed.
    pub fn reset_text_size(&mut self) {
        if self.preferences.reset_text_size() {
            self.save_preferences();
        }
    }

    /// Sets or clears the reduced-motion override and saves immediately.
    pub fn set_reduced_motion(&mut self, reduced: Option<bool>) {
        if self.preferences.reduced_motion == reduced {
            return;
        }
        self.preferences.reduced_motion = reduced;
        self.save_preferences();
    }

    /// Toggles always-underlined links in messages and saves immediately.
    pub fn toggle_underline_links(&mut self) {
        self.preferences.underline_links = !self.preferences.underline_links;
        self.save_preferences();
    }

    /// Toggles link preview cards and message expansions below messages and saves immediately.
    pub fn toggle_link_previews(&mut self) {
        self.preferences.show_link_previews = !self.preferences.show_link_previews;
        self.save_preferences();
        self.request_preview_images();
    }

    /// Toggles pictures inside external link preview cards and saves immediately.
    pub fn toggle_link_preview_images(&mut self) {
        self.preferences.show_link_preview_images = !self.preferences.show_link_preview_images;
        self.save_preferences();
        self.request_preview_images();
    }

    /// Moves to the next (`forward == true`) or previous channel in sidebar order.
    ///
    /// When `unread_only` is `true`, skips muted channels and already-read channels, staying put if
    /// no other unread channel exists. When the open channel is not among the visible sidebar rows
    /// (for example, hidden by the "Unread only" filter), forward picks the first visible candidate
    /// and backward picks the last.
    pub fn step_channel(&mut self, forward: bool, unread_only: bool) {
        let Some(home) = &self.home else { return };
        let ordered = sidebar::ordered_channels(home);
        if ordered.is_empty() {
            return;
        }
        let is_unread = |id: ChannelId| {
            let Some(entry) = home.store.channel(id) else { return false };
            home.store.unread(id).has_unread && !entry.membership.muted
        };
        let current = home.channel().map(|channel| channel.id);
        let len = ordered.len();
        let target = match current.and_then(|id| ordered.iter().position(|other| *other == id)) {
            Some(index) if unread_only => (1..len).find_map(|offset| {
                let candidate = if forward { (index + offset) % len } else { (index + len - offset) % len };
                let id = ordered[candidate];
                is_unread(id).then_some(id)
            }),
            Some(index) => {
                let next = if forward { (index + 1) % len } else { (index + len - 1) % len };
                Some(ordered[next])
            }
            None if unread_only => {
                if forward {
                    ordered.iter().copied().find(|&id| is_unread(id))
                } else {
                    ordered.iter().rev().copied().find(|&id| is_unread(id))
                }
            }
            None => {
                if forward {
                    ordered.first().copied()
                } else {
                    ordered.last().copied()
                }
            }
        };
        if let Some(channel) = target
            && current != Some(channel)
        {
            self.open_channel(channel);
        }
    }

    /// Fires any debounced quick switcher, message search, or channel browser request due at `now`.
    ///
    /// Consumes the same [`crate::find::Debounce`] slot as `Backend::delay`, so whichever fires
    /// first sends one request set and invalidates the other.
    fn flush_due_find_debounces(&mut self, now: Timestamp) {
        if self.quick_switcher.open && self.quick_switcher.debounce.take_due(now) {
            self.dispatch_quick_search();
        }
        if self.search.is_open() && self.search.debounce.take_due(now) {
            self.dispatch_search();
        }
        if self.browser.is_page() && self.browser.take_due_debounce(now) {
            self.search_channels();
        }
    }

    /// Escape first refuses an agent question, then cancels a pending join, then closes the first open item below.
    /// 1. Confirmation dialog (`confirm`), then the app prompt, picker, or form (`home.blocks`)
    /// 2. Full-window file viewer (`home.files.viewer`)
    /// 3. Workspace invite dialog (`invite`)
    /// 4. Status dialog inner layer (its emoji picker, then `profile` inner: date picker popover, cancel confirmation, or scheduled-status edit view)
    /// 5. Edit-profile inner layer (time zone picker, or the question about unsaved edits), then the
    ///    status or edit-profile dialog itself (`profile` dialogs)
    /// 6. Custom notification pause input, or a menu of models or efforts, inside Preferences
    ///    (`notifications.custom_pause_open`, `writing`)
    /// 7. Preferences dialog (`preferences_open`)
    /// 8. Quick switcher (`quick_switcher`)
    /// 9. Create-channel, add-people, or direct-message dialog (`browser` dialogs)
    /// 10. Bookmark picker, form or menu, then the channel details editor or the people picker
    /// 11. Channel details dialog (`details`)
    /// 12. Workspace settings confirmation or one-time secret, then user groups dialog, or a group card opened over it (`home.groups.manager`)
    /// 13. Forward, Remind, Schedule, or Edit-scheduled dialog (`home.later` dialogs)
    /// 14. Workspace apps dialog, stepping back one inner layer at a time (`home.apps.manager`)
    /// 15. Custom emoji management dialog, or its inner form/rename (`home.emoji_manager`)
    /// 16. Workspace menu (`workspace_menu`)
    /// 17. Own-avatar account menu (`profile.self_menu`)
    /// 18. Search filter or sort menu (`search.menu`)
    /// 19. File browser filter menu (`file_browser.menu`)
    /// 20. Schedule-send menu (`home.later.schedule_menu`)
    /// 21. Unified emoji picker for a reaction or a composer (`home.emoji_picker`)
    /// 22. Message context menu (`home.message_menu`)
    /// 23. Sidebar section dialog (`home.sidebar.dialog`)
    /// 24. Sidebar context menu (`home.sidebar.menu`)
    /// 25. File-drop highlight (`home.attach.drop_hover`)
    /// 26. Member hover card (`profile` hover card)
    /// 27. Standalone user group card (`home.groups.card`)
    /// 28. Composer suggestions or link form
    /// 29. Inline attachment rename (`home.attach.renaming`)
    /// 30. Waiting-to-send attachment bar (`cancel_active_waiting_send`)
    /// 31. Inline message edit (`home.editing`)
    /// 32. Thread pane (`home.thread`)
    /// 33. Profile pane (`profile.open`)
    /// 34. Full search page (`search.is_page()`)
    /// 35. Channel browser page (`browser.is_page()`)
    /// 36. People directory page (`directory.open`)
    /// 37. Workspace settings editor or page, or file browser page (`file_browser.open`)
    /// 38. Activity page (`home.activity.open`)
    /// 39. Threads page (`home.threads_page.open`)
    /// 40. Later page (`home.later.open`)
    /// 41. Read-only channel preview (`home.is_previewing()`)
    /// 42. Docked search results pane (`search.is_docked()`)
    ///
    /// Restores keyboard focus cleanly on close. Returns `true` when something closed.
    pub fn close_top(&mut self, tx: &mut rune::Tx) -> bool {
        if self.agents.question.is_some() {
            crate::mcp::answer(self, false);
            return true;
        }
        if self.account.is_some() && self.sign_in.invite.is_some() {
            self.cancel_join();
            return true;
        }
        if self.confirm.take().is_some() {
            return true;
        }
        if crate::ui::blocks::escape(self) {
            return true;
        }
        if self.canvases.dialog.is_some() {
            self.canvases.dismiss(tx);
            return true;
        }
        if self.home.as_ref().is_some_and(|home| home.files.viewer.is_some()) {
            self.close_file_viewer(tx);
            return true;
        }
        if self.invite.is_some() {
            self.close_invite();
            tx.focus("workspace", false);
            return true;
        }
        if self.status_emoji_picker_open() {
            self.close_emoji_picker_with_focus(tx);
            return true;
        }
        if self.profile.close_inner_escape(tx) {
            return true;
        }
        if self.profile.close_dialogs(tx) {
            return true;
        }
        if self.preferences_open == Some(Section::Notifications) && self.notifications.custom_pause_open {
            self.notifications.custom_pause_open = false;
            self.notifications.custom_pause_error = None;
            tx.focus("dnd-pause-custom", false);
            return true;
        }
        if self.preferences_open == Some(Section::Writing) && self.writing.close_menus() {
            return true;
        }
        if self.preferences_open.is_some() {
            self.close_preferences();
            tx.focus("workspace", false);
            return true;
        }
        if self.quick_switcher.open {
            self.close_quick_switcher(tx);
            return true;
        }
        if self.browser.is_dialog_open() {
            self.browser.close_dialog_with_focus(tx);
            return true;
        }
        if self.close_bookmark_layer(tx) {
            return true;
        }
        if self.details.close_inner_escape(tx) {
            return true;
        }
        if self.details.is_open() {
            self.details.close_with_focus(tx);
            return true;
        }
        if self.settings_dialog_open() {
            self.close_settings_layer(tx);
            return true;
        }
        if self.close_groups_manager_top(tx) {
            return true;
        }
        if self.lists.blocking() {
            return self.close_list_layer(tx);
        }
        if self.home.as_mut().is_some_and(|home| home.later.close_top_dialog()) {
            return true;
        }
        if self.close_apps_top(tx) {
            return true;
        }
        if self.close_emoji_manager_layer() {
            if self.home.as_ref().is_none_or(|home| !home.emoji_manager.is_open()) {
                tx.focus("workspace", false);
            }
            return true;
        }
        if self.workspace_menu {
            self.workspace_menu = false;
            tx.focus("workspace", false);
            return true;
        }
        if self.profile.self_menu {
            self.profile.self_menu = false;
            tx.focus("self-menu-trigger", false);
            return true;
        }
        if self.search.menu.take().is_some() {
            return true;
        }
        if self.file_browser.menu.take().is_some() {
            return true;
        }
        if self.home.as_mut().is_some_and(|home| home.later.close_schedule_menu()) {
            return true;
        }
        if self.home.as_ref().is_some_and(|home| home.emoji_picker.is_some()) {
            self.close_emoji_picker_with_focus(tx);
            return true;
        }
        if self.home.as_ref().is_some_and(|home| home.message_menu.is_some()) {
            self.close_message_menu();
            return true;
        }
        if self.home.as_ref().is_some_and(|home| home.sidebar.dialog.is_some()) {
            self.close_section_dialog();
            return true;
        }
        if self.home.as_ref().is_some_and(|home| home.sidebar.menu.is_some()) {
            self.close_sidebar_menu();
            return true;
        }
        if self.home.as_mut().is_some_and(|home| home.attach.drop_hover.take().is_some()) {
            return true;
        }
        if self.profile.has_hover_card() {
            self.profile.close_hover_card();
            return true;
        }
        if self.close_standalone_group_card() {
            return true;
        }
        if self.workspace_settings.is_some() && !self.inspector_visible() {
            self.close_settings_layer(tx);
            return true;
        }
        if self.lists.open && !self.inspector_visible() {
            return self.close_list_layer(tx);
        }
        if self.close_composer_overlays(tx) {
            return true;
        }
        if self.home.as_ref().is_some_and(|home| home.attach.renaming.is_some()) {
            self.cancel_rename_attachment(tx);
            return true;
        }
        if self.cancel_active_waiting_send() {
            return true;
        }
        if self.home.as_ref().is_some_and(|home| home.editing.is_some()) {
            self.cancel_editing(tx);
            return true;
        }
        if self.canvases.visible {
            if self.canvases.preview.is_some() {
                self.canvases.clear_preview();
            } else if self.canvases.panel.is_some() {
                self.canvases.close_panel();
            } else {
                self.close_canvas();
            }
            return true;
        }
        // When a utility page was opened over an existing thread or profile, dismiss the visible
        // utility page first so Escape always closes what is on screen and returns to what sat
        // underneath.
        if self.showing_utility_page() && !self.inspector_over_utility {
            if self.search.is_page() {
                self.close_search(tx);
                return true;
            }
            if self.browser.is_page() {
                self.close_channel_browser(tx);
                return true;
            }
            if self.directory.open {
                self.close_directory(tx);
                return true;
            }
            if self.file_browser.open {
                self.close_file_browser(tx);
                return true;
            }
            if self.home.as_ref().is_some_and(|home| home.activity.open) {
                self.close_activity(tx);
                return true;
            }
            if self.home.as_ref().is_some_and(|home| home.threads_page.open) {
                self.close_threads(tx);
                return true;
            }
            if self.home.as_ref().is_some_and(|home| home.later.open) {
                self.close_later(tx);
                return true;
            }
        }
        if self.home.as_ref().is_some_and(|home| home.thread.is_some()) {
            let main_place = self.home.as_ref().and_then(|home| home.transcript.place());
            self.close_thread();
            if let Some(place) = main_place {
                tx.focus(crate::pages::transcript::focus_key(place), false);
            }
            return true;
        }
        if self.profile.open.is_some() {
            self.close_profile_with_focus(tx);
            return true;
        }
        if self.search.is_page() {
            self.close_search(tx);
            return true;
        }
        if self.browser.is_page() {
            self.close_channel_browser(tx);
            return true;
        }
        if self.directory.open {
            self.close_directory(tx);
            return true;
        }
        if self.file_browser.open {
            self.close_file_browser(tx);
            return true;
        }
        if self.home.as_ref().is_some_and(|home| home.activity.open) {
            self.close_activity(tx);
            return true;
        }
        if self.home.as_ref().is_some_and(|home| home.threads_page.open) {
            self.close_threads(tx);
            return true;
        }
        if self.home.as_ref().is_some_and(|home| home.later.open) {
            self.close_later(tx);
            return true;
        }
        if self.home.as_ref().is_some_and(Home::is_previewing) {
            self.exit_preview(false, tx);
            return true;
        }
        if self.search.is_docked() {
            self.close_search(tx);
            return true;
        }
        false
    }
}
