//! Everything the window shows, and how it changes.
//!
//! One rule keeps this simple: after anything changes, [`App::changed`] runs. It brings what each
//! page derives from the workspace up to date. Handlers that change something call it last; answers
//! and updates from the server do so in [`crate::backend`].

use std::collections::HashMap;
use std::path::PathBuf;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use rivet_client::gateway::Update;
use rivet_client::session::{SavedAccount, SavedState};
use rivet_client::store::{Applied, Store};
use rivet_core::account::{Account, SignOut};
use rivet_core::channel::{Channel, ChannelKind, Join, Leave, MarkRead, OpenDirect};
use rivet_core::event::ClientFrame;
use rivet_core::message::{Anchor, Delete, Edit, History, HistoryOutput, MAX_PAGE, Message, Post, React};
use rivet_core::workspace::{Boot, CreateInvite, Member, Role, WorkspaceEntry};
use rivet_core::{ApiError, ChannelId, EventSeq, MemberId, MessageId, WorkspaceId};
use rune::TextEdit;
use rune_kit::shell::PaneState;
use uuid::Uuid;

use crate::backend::Backend;
use crate::pages::browse::Browser;
use crate::pages::sign_in::SignIn;
use crate::pages::transcript::Transcript;
use crate::saved;
use crate::ui::dialogs::{Confirm, InviteCode};
use crate::ui::markup::Names;

/// Messages asked for at a time: about three screens.
const PAGE: u16 = 60;
// Unnamed `const _` runs this assertion at compile time without defining a named constant.
const _: () = assert!(PAGE <= MAX_PAGE, "the server refuses larger pages");
/// How often to say that someone is still writing, in seconds. It lasts a little longer than this.
const TYPING_EVERY: i64 = 4;
/// How long an invite made from the menu lasts.
const INVITE_DAYS: u16 = 14;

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
}

/// A workspace being shown.
pub struct Home {
    /// What the server has told us.
    pub store: Store,
    /// Whether what's shown is live.
    pub connection: Connection,
    /// The conversation in the main panel.
    pub transcript: Transcript,
    /// The thread open beside it.
    pub thread: Option<Transcript>,
    /// What's been written and not sent, in each place.
    pub drafts: HashMap<Place, TextEdit>,
    /// The message being edited, and its new text.
    pub editing: Option<(MessageId, TextEdit)>,
    /// When the server was last told that the reader is writing, and where.
    typing_told: Option<(Place, Timestamp)>,
    /// Reads sent and not yet confirmed, so that each is sent once.
    read_told: HashMap<ChannelId, EventSeq>,
    /// A channel just joined or made, to open as soon as the event that adds it arrives.
    heading_to: Option<ChannelId>,
}

impl Home {
    /// Shows `channel`, or the first one by name when the reader isn't in it any more.
    fn new(store: Store, channel: Option<ChannelId>) -> Self {
        let first = || store.channels().min_by_key(|entry| (entry.channel.kind != ChannelKind::Public, entry.channel.name.as_str()));
        let channel = channel.and_then(|id| store.channel(id)).or_else(first).map(|entry| (entry.channel.id, entry.membership.last_read));
        Self {
            store,
            connection: Connection::Connecting,
            transcript: channel
                .map_or_else(Transcript::nowhere, |(channel, read)| Transcript::new(Place { channel, thread: None }, Some(read))),
            thread: None,
            drafts: HashMap::new(),
            editing: None,
            typing_told: None,
            read_told: HashMap::new(),
            heading_to: None,
        }
    }

    /// The channel in the main panel. `None` when the reader is in none.
    #[must_use]
    pub fn channel(&self) -> Option<&Channel> {
        Some(&self.store.channel(self.transcript.place()?.channel)?.channel)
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
        rivet_core::markup::plain(source, |id| self.member_name(id).to_owned(), channel)
    }

    /// Returns the display title of `id` if the current member belongs to that channel.
    fn channel_name(&self, id: ChannelId) -> Option<String> {
        self.store.channel(id).map(|entry| self.channel_title(&entry.channel))
    }

    /// What to call a member, even one this copy hasn't heard of.
    #[must_use]
    pub fn member_name(&self, id: MemberId) -> &str {
        self.store.member(id).map_or("Someone", |member| member.display_name.as_str())
    }

    /// What's been written in a place and not sent.
    pub fn draft(&mut self, place: Place) -> &mut TextEdit {
        self.drafts.entry(place).or_default()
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
}

// Lets message markup resolve member and channel mentions against the open workspace's `Store`.
impl Names for Home {
    fn member(&self, id: MemberId) -> Option<String> {
        self.store.member(id).map(|member| member.display_name.clone())
    }

    fn channel(&self, id: ChannelId) -> Option<String> {
        self.channel_name(id)
    }

    fn is_me(&self, id: MemberId) -> bool {
        self.store.me().id == id
    }
}

/// The whole app.
pub struct App {
    /// Where calls go.
    pub backend: Backend,
    /// What's kept between runs.
    pub saved: SavedState,
    /// Where it's kept. `None` keeps nothing, for snapshots and tests.
    pub saved_path: Option<PathBuf>,
    /// The time, moved on every second so that "just now" stays true.
    pub now: Timestamp,
    /// Where the reader is, for showing times.
    pub zone: TimeZone,
    /// Whether the window has the keyboard. Nothing is read while it hasn't.
    pub focused: bool,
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
    /// The sidebar's width, and whether it's open.
    pub sidebar: PaneState,
    /// The same for the pane on the right.
    pub pane: PaneState,
    /// A question to answer before something that can't be undone.
    pub confirm: Option<Confirm>,
    /// Notices, oldest first.
    pub toasts: Vec<Toast>,
    /// An invite just made, to copy and send.
    pub invite: Option<InviteCode>,
    /// The menu under the workspace's name is open.
    pub workspace_menu: bool,
    /// What a field edits when what it belonged to went away with its last key on the way.
    stray: TextEdit,
    /// Monotonic counter assigning a unique ID to each [`Toast`].
    next_id: u64,
}

impl App {
    /// An app showing the sign-in page.
    #[must_use]
    pub fn new(backend: Backend, saved: SavedState, now: Timestamp, zone: TimeZone) -> Self {
        Self {
            backend,
            saved,
            saved_path: None,
            now,
            zone,
            focused: true,
            account: None,
            workspaces: Vec::new(),
            home: None,
            sign_in: SignIn::default(),
            browser: Browser::default(),
            sidebar: PaneState::new(304.0).range(240.0, 420.0),
            pane: PaneState::new(400.0).range(320.0, 640.0),
            confirm: None,
            toasts: Vec::new(),
            invite: None,
            workspace_menu: false,
            stray: TextEdit::default(),
            next_id: 0,
        }
    }

    /// Brings what pages derive up to date, and marks what's been seen as read. Call it last in any
    /// handler that changed something; it's cheap when nothing did.
    pub fn changed(&mut self) {
        let arrived = self.home.as_ref().and_then(|home| home.heading_to.filter(|id| home.store.channel(*id).is_some()));
        if let Some(channel) = arrived {
            // This calls `changed` again, once: opening a channel clears `heading_to`.
            return self.open_channel(channel);
        }
        let zone = self.zone.clone();
        if let Some(home) = &mut self.home {
            if self.focused {
                home.transcript.seen(&home.store);
            }
            for transcript in [Some(&mut home.transcript), home.thread.as_mut()].into_iter().flatten() {
                transcript.sync(&home.store, &zone);
            }
        }
        self.load_if_empty();
        self.mark_read();
    }

    /// Moves the clock on.
    pub fn tick(&mut self, now: Timestamp) {
        self.now = now;
        self.toasts.retain(|toast| toast.until > now);
    }

    // The workspace

    /// Shows a workspace, loading it first.
    pub fn open_workspace(&mut self, id: WorkspaceId) {
        if let Some(account) = self.saved_account_mut() {
            account.last_workspace = Some(id);
        }
        self.save();
        self.browser.close();
        let api = self.backend.api().map(|api| api.with_workspace(id));
        self.backend.set_api(api);
        self.backend.unfollow();
        self.sign_in.busy = true;
        self.boot();
    }

    /// Loads the workspace from the start, and follows it from there.
    fn boot(&mut self) {
        self.backend.call(Boot {}, |app, answer| {
            app.sign_in.busy = false;
            match answer.and_then(Store::new) {
                Ok(store) => {
                    let seq = store.seq();
                    app.show(store);
                    app.backend.follow(seq);
                }
                // The notice would be gone before anyone who's signing in had read it.
                Err(error) if app.home.is_none() => app.sign_in.error = Some(error.message),
                Err(error) => app.toast_error(error.message),
            }
        });
    }

    /// Shows a workspace that's been loaded. Drafts and the open channel stay when it's the same one.
    pub fn show(&mut self, store: Store) {
        let workspace = store.workspace().id;
        let old = self.home.take().filter(|old| old.store.workspace().id == workspace);
        let last = match &old {
            Some(old) => old.heading_to.or_else(|| old.transcript.place().map(|place| place.channel)),
            None => self.saved_account().and_then(|account| account.last_channels.get(&workspace).copied()),
        };
        let mut home = Home::new(store, last);
        if let Some(old) = old {
            home.drafts = old.drafts;
            home.editing = old.editing;
            let thread = old.thread.as_ref().and_then(Transcript::place);
            if home.transcript.place().is_some_and(|shown| thread.is_some_and(|thread| thread.channel == shown.channel)) {
                home.thread = thread.map(|place| Transcript::new(place, None));
            }
        }
        if let Some(place) = home.transcript.place() {
            home.focus(place);
        }
        self.home = Some(home);
        self.changed();
    }

    /// Takes in news from the gateway.
    pub fn apply(&mut self, update: Update) {
        let now = self.now;
        let Some(home) = &mut self.home else { return };
        match update {
            Update::Connecting => home.connection = Connection::Connecting,
            Update::Online { active } => {
                home.connection = Connection::Online;
                home.store.set_active(active);
            }
            Update::Offline { .. } => home.connection = Connection::Offline,
            Update::Signal(signal) => home.store.signal(signal, now),
            Update::Event { seq, event } => {
                let applied = home.store.apply(seq, event);
                self.react_to(applied);
            }
            Update::Reload => self.boot(),
            Update::SignedOut(error) => {
                self.forget();
                self.sign_in.error = Some(error.message);
            }
        }
    }

    /// Goes elsewhere when the open channel is gone, after an event.
    fn react_to(&mut self, applied: Applied) {
        let Some(home) = &mut self.home else { return };
        let shown = home.transcript.place().map(|place| place.channel);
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

    /// Shows the reader's workspaces, to choose or add one.
    pub fn leave_workspace(&mut self) {
        self.backend.unfollow();
        self.home = None;
        self.sign_in.error = None;
    }

    /// Makes an invite to the workspace, for the reader to send.
    pub fn invite(&mut self) {
        self.backend.call(CreateInvite { role: Role::Member, max_uses: None, expires_in_days: INVITE_DAYS }, |app, answer| match answer {
            Ok(invite) => app.invite = Some(InviteCode { code: invite.code, expires: invite.expires_at }),
            Err(error) => app.toast_error(error.message),
        });
    }

    /// Asks before signing out.
    pub fn ask_to_sign_out(&mut self) {
        self.confirm = Some(Confirm::new("Sign out of Rivet?", "Drafts you haven't sent are lost.", "Sign out", Self::sign_out));
    }

    /// Ends the session on the server and here.
    fn sign_out(&mut self) {
        // Nobody waits for the answer: a session that can't be ended now is useless without its token.
        self.backend.call(SignOut {}, |_, _| {});
        self.forget();
    }

    /// Forgets who was signed in, and their token.
    fn forget(&mut self) {
        if let Some((server, account)) = self.backend.api().map(|api| api.server().clone()).zip(self.account.take()) {
            if let Some(known) = self.saved.servers.iter_mut().find(|known| known.url == server) {
                known.last_account = None;
            }
            self.backend.background(
                move || saved::forget_token(&server, account.id),
                |_, forgotten| {
                    if let Err(error) = forgotten {
                        tracing::warn!(%error, "couldn't remove a token from the keychain");
                    }
                },
            );
        }
        self.save();
        self.backend.unfollow();
        self.backend.set_api(None);
        self.home = None;
        self.workspaces.clear();
        // `mem::take` moves the typed server field out and leaves a default `TextEdit` in place.
        let server = std::mem::take(&mut self.sign_in.server);
        self.sign_in = SignIn { server, ..SignIn::default() };
        self.invite = None;
        self.browser.close();
    }

    // What's kept

    /// What's kept about whoever is signed in.
    #[must_use]
    pub fn saved_account(&self) -> Option<&SavedAccount> {
        let (server, id) = (self.saved.last_server.as_ref()?, self.account.as_ref()?.id);
        self.saved.servers.iter().find(|known| known.url == *server)?.accounts.iter().find(|known| known.id == id)
    }

    /// Mutable reference to what's kept about whoever is signed in.
    fn saved_account_mut(&mut self) -> Option<&mut SavedAccount> {
        let (server, id) = (self.saved.last_server.as_ref()?, self.account.as_ref()?.id);
        self.saved.servers.iter_mut().find(|known| known.url == *server)?.accounts.iter_mut().find(|known| known.id == id)
    }

    /// Writes down what's kept between runs.
    pub fn save(&self) {
        let Some(path) = &self.saved_path else { return };
        if let Err(error) = saved::save(path, &self.saved) {
            tracing::warn!(%error, "couldn't save who's signed in");
        }
    }

    // Channels

    /// Shows a channel the reader is in, or joins it first if they aren't.
    pub fn open_channel(&mut self, channel: ChannelId) {
        let Some(home) = &mut self.home else { return };
        let Some(entry) = home.store.channel(channel) else {
            self.backend.call(Join { channel }, |app, answer| app.entered(answer.map(|entry| entry.channel.id)));
            return;
        };
        home.editing = None;
        home.heading_to = None;
        if home.transcript.place().is_none_or(|place| place.channel != channel) {
            home.transcript = Transcript::new(Place { channel, thread: None }, Some(entry.membership.last_read));
            home.thread = None;
        }
        home.focus(Place { channel, thread: None });
        let workspace = home.store.workspace().id;
        if let Some(account) = self.saved_account_mut() {
            account.last_channels.insert(workspace, channel);
        }
        self.changed();
    }

    /// Opens the direct message with these people.
    pub fn open_direct(&mut self, members: Vec<MemberId>) {
        self.backend.call(OpenDirect { members }, |app, answer| app.entered(answer.map(|entry| entry.channel.id)));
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
                    self.boot();
                }
            }
            Err(error) => self.toast_error(error.message),
        }
    }

    /// Leaves a channel.
    pub fn leave_channel(&mut self, channel: ChannelId) {
        self.backend.call(Leave { channel }, |app, answer| app.report(answer));
    }

    /// Opens a message's thread beside the conversation.
    pub fn open_thread(&mut self, message: MessageId) {
        let Some(home) = &mut self.home else { return };
        let Some(place) = home.transcript.place() else { return };
        let place = Place { channel: place.channel, thread: Some(message) };
        home.thread = Some(Transcript::new(place, None));
        home.focus(place);
        self.pane.set_open(true);
        self.changed();
    }

    /// Closes the thread.
    pub fn close_thread(&mut self) {
        if let Some(home) = &mut self.home {
            home.thread = None;
            if let Some(place) = home.transcript.place() {
                home.focus(place);
            }
        }
    }

    // Messages

    /// Asks for the newest messages of any conversation on show that has none yet.
    fn load_if_empty(&mut self) {
        let Some(home) = &self.home else { return };
        let empty: Vec<Place> = [Some(&home.transcript), home.thread.as_ref()]
            .into_iter()
            .flatten()
            .filter(|t| t.wants_first_page(&home.store))
            .filter_map(Transcript::place)
            .collect();
        for place in empty {
            self.load(place, Anchor::Latest);
        }
    }

    /// Asks for a page of messages, unless one is already on its way for this place.
    pub fn load(&mut self, place: Place, from: Anchor) {
        let Some(transcript) = self.home.as_mut().and_then(|home| home.transcript_at(place)) else { return };
        if !transcript.start_loading() {
            return;
        }
        let request = History { channel: place.channel, thread: place.thread, from, limit: PAGE };
        self.backend.call(request.clone(), move |app, answer| app.loaded(place, &request, answer));
    }

    /// Applies a finished `messages.history` answer to the store and clears the loading state.
    ///
    /// The store refuses a page that's too old to bring up to date. This then asks for it again.
    fn loaded(&mut self, place: Place, request: &History, answer: Result<HistoryOutput, ApiError>) {
        let Some(home) = &mut self.home else { return };
        let failed = answer.as_ref().err().map(|error| error.message.clone());
        let refused = answer.is_ok_and(|page| !home.store.add_page(request.clone(), page));
        if let Some(transcript) = home.transcript_at(place) {
            transcript.finish_loading(failed);
        }
        // `changed` asks for a first page by itself while there's none, so only the others are asked for here.
        if refused && !matches!(request.from, Anchor::Latest) {
            self.load(place, request.from);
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

    /// Sends what's written in a place.
    pub fn send(&mut self, place: Place) {
        let now = self.now;
        let Some(home) = &mut self.home else { return };
        let draft = home.draft(place);
        let text = draft.text.trim();
        if text.is_empty() {
            return;
        }
        // Formatting typed as `*bold*` stays; anything that could pass for a mention or link doesn't.
        let text = rivet_core::markup::escape(text);
        let focused = draft.focused;
        *draft = TextEdit::default();
        draft.focused = focused;
        home.typing_told = None;
        let post = Post { channel: place.channel, text, thread: place.thread, broadcast: false, nonce: Uuid::new_v4() };
        home.store.post_started(&post, now);
        if let Some(transcript) = home.transcript_at(place) {
            transcript.follow();
        }
        self.post(post);
        self.changed();
    }

    /// Sends `post` to the server and settles or fails its pending entry on completion.
    fn post(&mut self, post: Post) {
        let nonce = post.nonce;
        self.backend.call(post, move |app, answer| {
            let Some(home) = &mut app.home else { return };
            match answer {
                Ok(message) => home.store.post_finished(nonce, message),
                Err(error) => home.store.post_failed(nonce, error),
            }
        });
    }

    /// Sends a message again after it failed. It can't be posted twice, as its nonce is the same.
    pub fn retry(&mut self, place: Place, nonce: Uuid, text: String) {
        if let Some(home) = &mut self.home {
            home.store.post_retried(nonce);
        }
        self.post(Post { channel: place.channel, text, thread: place.thread, broadcast: false, nonce });
        self.changed();
    }

    /// Gives up on a message that failed.
    pub fn discard(&mut self, nonce: Uuid) {
        if let Some(home) = &mut self.home {
            home.store.post_discarded(nonce);
        }
        self.changed();
    }

    /// What the field in a place edits.
    pub fn draft(&mut self, place: Place) -> &mut TextEdit {
        self.home.as_mut().map_or(&mut self.stray, |home| home.draft(place))
    }

    /// What the field over a message being edited edits.
    pub fn editing(&mut self) -> &mut TextEdit {
        self.home.as_mut().and_then(|home| home.editing.as_mut()).map_or(&mut self.stray, |(_, edit)| edit)
    }

    /// Starts editing a message, with its text as it was typed.
    pub fn start_editing(&mut self, message: &Message) {
        let Some(home) = &mut self.home else { return };
        let mut edit = TextEdit::new(rivet_core::markup::unescape(&message.text));
        edit.focused = true;
        home.editing = Some((message.id, edit));
    }

    /// Saves the message being edited.
    pub fn finish_editing(&mut self) {
        let Some((message, edit)) = self.home.as_mut().and_then(|home| home.editing.take()) else { return };
        let text = rivet_core::markup::escape(edit.text.trim());
        if text.is_empty() {
            self.ask_to_delete(message);
        } else {
            self.backend.call(Edit { message, text }, |app, answer| app.report(answer));
        }
    }

    /// Asks before deleting a message.
    pub fn ask_to_delete(&mut self, message: MessageId) {
        self.confirm =
            Some(Confirm::new("Delete this message?", "It's deleted for everyone, and can't be brought back.", "Delete", move |app| {
                app.backend.call(Delete { message }, |app, answer| app.report(answer));
            }));
    }

    /// Adds the reader's reaction, or takes it back if it's there.
    pub fn toggle_reaction(&mut self, message: &Message, emoji: &str) {
        let Some(home) = &self.home else { return };
        let me = home.store.me().id;
        let on = !message.reactions.iter().any(|reaction| reaction.emoji == emoji && reaction.members.contains(&me));
        self.backend.call(React { message: message.id, emoji: emoji.to_owned(), on }, |app, answer| app.report(answer));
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

    /// Marks the open channel as read while the reader is looking at its newest message.
    fn mark_read(&mut self) {
        if !self.focused {
            return;
        }
        let Some(home) = &mut self.home else { return };
        if !home.transcript.at_end() {
            return;
        }
        let Some(entry) = home.transcript.place().and_then(|place| home.store.channel(place.channel)) else { return };
        let (channel, newest, read) = (entry.channel.id, entry.channel.last_seq, entry.membership.last_read);
        let shown = home.store.timeline(channel).is_some_and(|timeline| !timeline.more_after());
        if !shown || newest <= read || home.read_told.get(&channel).is_some_and(|told| *told >= newest) {
            return;
        }
        home.read_told.insert(channel, newest);
        self.backend.call(MarkRead { channel, seq: newest }, move |app, answer| {
            // A read that failed is sent again with the next change.
            if answer.is_err()
                && let Some(home) = &mut app.home
            {
                home.read_told.remove(&channel);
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
        self.toasts.push(Toast { id: self.next_id, text, error, until });
        // More than a few say nothing that the newest don't.
        let excess = self.toasts.len().saturating_sub(4);
        self.toasts.drain(..excess);
    }
}
