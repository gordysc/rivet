//! State and requests for the open conversation's bookmarks.

use rivet_core::bookmarks::{self, Bookmark, check_emoji, check_title, check_url};
use rivet_core::channel::{ChannelKind, Permissions};
use rivet_core::workspace::Role;
use rivet_core::{BookmarkId, ChannelId};
use rune::{TextEdit, Tx};
use uuid::Uuid;

use super::{App, Connection, Home, Retry};
use crate::actions::bookmarks::{dispatch_add, dispatch_move, dispatch_remove, dispatch_update};
use crate::emoji_picker::PickerTarget;

/// The menu follows its bookmark even when another reader changes the order.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Menu {
    /// All links beyond the last one that fits.
    More,
    /// Actions for one link.
    Item(BookmarkId),
}

/// One edit or removal. The original fields let us preserve concurrent edits.
pub(crate) struct Form {
    /// The bookmark at the last update, or none for a new link.
    pub original: Option<Bookmark>,
    /// Whether the reader wants to remove this link.
    pub remove: bool,
    /// Title field.
    pub title: TextEdit,
    /// Address field.
    pub url: TextEdit,
    /// Short name without colons. An empty name clears the emoji.
    pub emoji: String,
    /// Show field errors after the first submit.
    pub validate: bool,
    /// Why the reader should check the fields or try again.
    pub error: Option<&'static str>,
    /// Identifies this request even if the reader reopens the same bookmark.
    pub pending: Option<Uuid>,
    /// The control that opened the form.
    pub trigger: String,
}

impl Form {
    /// Copies the latest fields into an editor independent of the store.
    fn new(original: Option<Bookmark>, remove: bool, trigger: String) -> Self {
        let item = original.as_ref();
        Self {
            title: TextEdit::new(item.map_or("", |b| &b.title)),
            url: TextEdit::new(item.map_or("", |b| &b.url)),
            emoji: item.and_then(|b| b.emoji.clone()).unwrap_or_default(),
            original,
            remove,
            trigger,
            validate: false,
            error: None,
            pending: None,
        }
    }

    /// Follows remote changes in untouched fields. Retain local input if two people edit the same field.
    fn reconcile(&mut self, current: &Bookmark) {
        let Some(old) = &self.original else { return };
        if old.title == current.title && old.url == current.url && old.emoji == current.emoji {
            return;
        }
        if self.title.text == old.title {
            self.title = TextEdit::new(&current.title);
        }
        if self.url.text == old.url {
            self.url = TextEdit::new(&current.url);
        }
        if self.emoji == old.emoji.as_deref().unwrap_or_default() {
            self.emoji = current.emoji.clone().unwrap_or_default();
        }
        self.original = Some(current.clone());
        self.error = Some("This bookmark changed. Check the details before you continue.");
    }
}

/// Requests and overlays belong to one visit. The store keeps complete lists across visits.
#[derive(Default)]
pub(crate) struct Bookmarks {
    /// The current conversation, including a public preview.
    channel: Option<ChannelId>,
    /// A join changes which events reach this conversation, even when its ID stays the same.
    preview: bool,
    /// A unique request ID and its retry schedule.
    load: Option<(Uuid, Retry)>,
    /// A write without a sequence number needs a fresh list if the gateway has not caught up.
    refresh: bool,
    /// Only one move can run at a time.
    pub moving: Option<Uuid>,
    /// Open menu, if any.
    pub menu: Option<Menu>,
    /// Add, edit or remove dialog.
    pub form: Option<Form>,
}

impl Home {
    /// Uses the same permission as the server, including public channels for admins.
    pub(crate) fn can_manage_bookmarks(&self) -> bool {
        let me = self.store.me();
        self.connection == Connection::Online
            && !self.showing_cached
            && self.channel().is_some_and(|channel| Permissions::for_channel(me.role, me.id, channel, !self.is_previewing()).edit_details)
    }

    /// The visible links, in server order.
    pub(crate) fn links(&self) -> &[Bookmark] {
        self.channel().and_then(|ch| self.store.bookmarks(ch.id)).unwrap_or_default()
    }

    /// Finds a link by identity so a remote reorder cannot redirect an action.
    pub(crate) fn bookmark(&self, id: BookmarkId) -> Option<&Bookmark> {
        self.links().iter().find(|b| b.id == id)
    }

    /// Discards the form and only its own emoji picker.
    fn close_bookmark_form(&mut self) {
        self.bookmarks.form = None;
        if self.emoji_picker.as_ref().is_some_and(|p| p.target == PickerTarget::Bookmark) {
            self.emoji_picker = None;
        }
    }

    /// Invalidates all callbacks from the previous conversation.
    pub(super) fn reset_bookmarks(&mut self) {
        self.close_bookmark_form();
        if let Some(previous) = self.bookmarks.channel {
            self.store.forget_preview_bookmarks(previous);
        }
        self.bookmarks = Bookmarks::default();
    }

    /// Reconciles open controls after a gateway event or an API answer.
    fn sync_bookmark_controls(&mut self) {
        let preview = self.is_previewing();
        let channel = self.channel().map(|ch| ch.id);
        if preview && (self.store.me().role == Role::Guest || self.channel().is_none_or(|ch| ch.kind != ChannelKind::Public)) {
            self.reset_bookmarks();
            return;
        }
        if self.bookmarks.channel != channel || self.bookmarks.preview != preview {
            self.reset_bookmarks();
            self.bookmarks.channel = channel;
            self.bookmarks.preview = preview;
        }
        if self.links().is_empty() || matches!(self.bookmarks.menu, Some(Menu::Item(id)) if self.bookmark(id).is_none()) {
            self.bookmarks.menu = None;
        }
        if !self.can_manage_bookmarks() {
            self.close_bookmark_form();
        } else if let Some(form) = &mut self.bookmarks.form
            && let Some(original) = &form.original
        {
            if let Some(item) = self.store.bookmarks(original.channel).and_then(|items| items.iter().find(|b| b.id == original.id)) {
                form.reconcile(item);
            } else {
                self.close_bookmark_form();
            }
        }
    }
}

impl App {
    /// Requests the list once and backs off on failure. A replacement home has no matching request ID.
    pub(super) fn sync_bookmarks(&mut self) {
        let Some(home) = &mut self.home else { return };
        home.sync_bookmark_controls();
        let Some(channel) = home.bookmarks.channel else { return };
        if home.connection != Connection::Online || home.showing_cached {
            home.bookmarks.load = None;
            home.bookmarks.moving = None;
            home.bookmarks.refresh |= home.is_previewing();
            return;
        }
        if !home.bookmarks.refresh && home.store.bookmarks(channel).is_some() {
            return;
        }
        let mut retry = match home.bookmarks.load {
            Some((_, retry)) if !retry.ready(self.now) => return,
            Some((_, retry)) => retry,
            None => Retry::in_flight(),
        };
        retry.next_at = None;
        let id = Uuid::new_v4();
        home.bookmarks.load = Some((id, retry));
        self.backend.call(bookmarks::List { channel }, move |app, answer| {
            let Some(home) = &mut app.home else { return };
            if home.bookmarks.load.map(|(token, _)| token) != Some(id) || home.channel().map(|ch| ch.id) != Some(channel) {
                return;
            }
            if answer.is_ok_and(|output| home.store.set_bookmarks(channel, output)) {
                home.bookmarks.load = None;
                home.bookmarks.refresh = false;
                app.cache_bookmarks(channel);
            } else {
                retry.failed(app.now);
                home.bookmarks.load = Some((id, retry));
            }
        });
    }

    /// Opens one form and transfers focus from the menu or channel details.
    pub(crate) fn open_bookmark_form(&mut self, id: Option<BookmarkId>, remove: bool, trigger: String, tx: &mut Tx) {
        let Some(home) = self.home.as_mut().filter(|h| h.can_manage_bookmarks()) else { return };
        let item = id.and_then(|id| home.bookmark(id)).cloned();
        if id.is_some() && item.is_none() {
            return;
        }
        home.bookmarks.menu = None;
        home.bookmarks.form = Some(Form::new(item, remove, trigger));
        tx.focus_when_shown(if remove { "bookmark-cancel" } else { "bookmark-title" }, false);
    }

    /// A late input after a remote removal goes to the same scratch field as other closed editors.
    pub(crate) fn bookmark_title(&mut self) -> &mut TextEdit {
        self.home.as_mut().and_then(|h| h.bookmarks.form.as_mut()).map_or(&mut self.stray, |form| &mut form.title)
    }

    /// Returns the address field while the editor exists.
    pub(crate) fn bookmark_url(&mut self) -> &mut TextEdit {
        self.home.as_mut().and_then(|h| h.bookmarks.form.as_mut()).map_or(&mut self.stray, |form| &mut form.url)
    }

    /// An empty short name restores the link icon.
    pub(crate) fn set_bookmark_emoji(&mut self, name: &str) {
        if let Some(form) = self.home.as_mut().and_then(|h| h.bookmarks.form.as_mut()).filter(|f| f.pending.is_none()) {
            form.emoji = name.to_owned();
        }
    }

    /// Checks every field before dispatch. Send only the fields the reader changed.
    pub(crate) fn submit_bookmark(&mut self, _: &mut Tx) {
        let Some(home) = self.home.as_mut().filter(|h| h.can_manage_bookmarks()) else { return };
        let Some(channel) = home.channel().map(|ch| ch.id) else { return };
        let Some(form) = home.bookmarks.form.as_mut().filter(|f| f.pending.is_none()) else { return };
        let token = Uuid::new_v4();
        form.error = None;
        if form.remove
            && let Some(item) = &form.original
        {
            let bookmark = item.id;
            form.pending = Some(token);
            dispatch_remove(self, bookmarks::Remove { bookmark }, move |app, result| app.finish_bookmark_form(token, result.is_ok()));
            return;
        }
        form.validate = true;
        let (Ok(title), Ok(url), Ok(emoji)) = (check_title(&form.title.text), check_url(&form.url.text), check_emoji(&form.emoji)) else {
            return;
        };
        form.pending = Some(token);
        let done = move |app: &mut App, result: Result<Bookmark, rivet_core::ApiError>| app.finish_bookmark_form(token, result.is_ok());
        if let Some(old) = &form.original {
            let request = bookmarks::Update {
                bookmark: old.id,
                title: (title != old.title).then(|| title.to_owned()),
                url: (url != old.url).then(|| url.to_owned()),
                emoji: (emoji != old.emoji.as_deref()).then(|| emoji.unwrap_or_default().to_owned()),
            };
            dispatch_update(self, request, done);
        } else {
            let request = bookmarks::Add { channel, title: title.into(), url: url.into(), emoji: emoji.map(str::to_owned) };
            dispatch_add(self, request, done);
        }
    }

    /// Closes the form of one write, or says why it failed.
    ///
    /// The reader can close the form before the reply arrives. The shared dispatch refreshes the list in
    /// either case.
    fn finish_bookmark_form(&mut self, token: Uuid, success: bool) {
        let Some(home) = &mut self.home else { return };
        // A different token means that the reader closed this form, and perhaps opened another one.
        let form = home.bookmarks.form.as_mut().filter(|f| f.pending == Some(token));
        match form {
            Some(_) if success => home.close_bookmark_form(),
            None if success => {}
            Some(form) => {
                form.pending = None;
                form.error = Some("Could not change the bookmark. Try again.");
            }
            None => self.toast_error("Could not change the bookmark. Try again."),
        }
    }

    /// Reads the visible list again after a change that it does not show yet.
    ///
    /// Only members get bookmark events, so a public preview always needs this. A write reply has no
    /// event position, but a list can safely reconcile edits that race with the reply.
    fn reread_bookmarks(&mut self) {
        let Some(home) = &mut self.home else { return };
        home.bookmarks.load = None;
        home.bookmarks.refresh = true;
        self.sync_bookmarks();
    }

    /// Follows an added or changed bookmark if its conversation is open.
    pub(crate) fn show_saved_bookmark(&mut self, saved: &Bookmark) {
        let Some(home) = &self.home else { return };
        if home.channel().map(|ch| ch.id) == Some(saved.channel) && home.bookmark(saved.id) != Some(saved) {
            self.reread_bookmarks();
        }
    }

    /// Follows a removal. A list that is still loading can come from before it, so read that again too.
    pub(crate) fn show_removed_bookmark(&mut self, removed: BookmarkId) {
        let Some(home) = &self.home else { return };
        if home.bookmarks.load.is_some() || home.bookmark(removed).is_some() {
            self.reread_bookmarks();
        }
    }

    /// Follows a new order if its conversation is open. The answer is the whole list.
    pub(crate) fn show_moved_bookmarks(&mut self, moved: &bookmarks::ListOutput) {
        let Some(channel) = moved.bookmarks.first().map(|bookmark| bookmark.channel) else { return };
        let Some(home) = self.home.as_mut().filter(|home| home.channel().map(|ch| ch.id) == Some(channel)) else { return };
        // The store rejects an answer if a later gateway event already changed the list. The caller
        // needs the answer too, so the store gets a copy.
        if home.store.set_bookmarks(channel, moved.clone()) {
            self.cache_bookmarks(channel);
        }
    }

    /// Moves the link onto a neighbour's current position. Both drag and menu actions use this path.
    pub(crate) fn move_bookmark(&mut self, bookmark: BookmarkId, target: BookmarkId) {
        let Some(home) = self.home.as_mut().filter(|h| h.can_manage_bookmarks()) else { return };
        if home.bookmarks.moving.is_some() || bookmark == target || home.bookmark(bookmark).is_none() {
            return;
        }
        let Some(item) = home.bookmark(target) else { return };
        let (channel, position) = (item.channel, item.position);
        let token = Uuid::new_v4();
        home.bookmarks.moving = Some(token);
        home.bookmarks.menu = None;
        dispatch_move(self, bookmarks::Move { bookmark, position }, move |app, answer| {
            let Some(home) = &mut app.home else { return };
            if home.bookmarks.moving != Some(token) || home.channel().map(|ch| ch.id) != Some(channel) {
                return;
            }
            home.bookmarks.moving = None;
            if answer.is_err() {
                app.toast_error("Could not move the bookmark. Try again.");
            }
        });
    }

    /// Closes one layer. Rune restores the focus key on the popover or dialog.
    pub(super) fn close_bookmark_layer(&mut self, tx: &mut Tx) -> bool {
        let Some(home) = &mut self.home else { return false };
        if home.emoji_picker.as_ref().is_some_and(|p| p.target == PickerTarget::Bookmark) {
            self.close_emoji_picker_with_focus(tx);
        } else if let Some(form) = &home.bookmarks.form {
            tx.focus_when_shown(form.trigger.clone(), false);
            home.close_bookmark_form();
        } else if home.bookmarks.menu.take().is_none() {
            return false;
        }
        true
    }
}
