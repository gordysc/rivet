//! Window state for canvases. Nothing here participates in saved drafts or the disk cache.
pub(crate) mod editor;
use crate::{app::App, ui::dialogs::Confirm};
use editor::Editor;
use rivet_client::{
    CanvasDocument,
    canvas_live::{self, Update},
};
use rivet_core::{
    CanvasBlockId, CanvasCommentId, CanvasId, CanvasVersionId, ChannelId, ErrorCode, Event, MemberId, Method, canvas::*, search,
};
use rune::{TextEdit, Tx};
use rune_kit::SortableState;
use std::collections::{BTreeMap, HashMap};
use uuid::Uuid;

/// Secondary panels in the document.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Panel {
    /// Discussion on a stable block ID.
    Comments(CanvasBlockId),
    /// Versions and the current preview.
    History,
}

/// One modal at a time. The text field belongs to this opening.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dialog {
    /// Choose a title before creating a canvas.
    Create,
    /// Change the current title.
    Rename,
    /// Name a saved version.
    Save,
    /// Find a person or channel to share with.
    Share,
    /// Choose a block or an embed.
    Insert,
    /// Select a readable workspace file.
    Files,
    /// Apply a link to the current selection.
    Link,
    /// Actions that affect the whole canvas.
    Manage,
    /// Ask before quitting with pending edits.
    Quit,
}

/// A document and its temporary collaboration data.
pub(crate) struct Open {
    /// Title and ownership, independent of the replay position.
    pub summary: CanvasSummary,
    /// Current server permission.
    pub access: CanvasAccess,
    /// Local replica and fields.
    pub editor: Editor,
    /// Disconnected when the window drops this value.
    live: Option<canvas_live::Handle>,
    /// What the user needs to know about the transport.
    pub status: &'static str,
    /// Online peers and their last known selections.
    pub viewers: BTreeMap<MemberId, Option<CanvasCursor>>,
    /// Cards come only from server resolution, keyed by the exact target.
    pub cards: HashMap<EmbedTarget, ResolvedEmbed>,
    /// Standalone access list for a manager.
    pub shares: Vec<CanvasShare>,
}

impl Open {
    /// Builds a new replica per opening so clocks never collide across windows.
    pub fn new(view: CanvasView) -> Self {
        let doc = CanvasDocument::from_snapshot(Uuid::new_v4(), &view.snapshot, view.canvas.seq);
        let cards = view.blocks.into_iter().filter_map(|b| Some((doc.state().block(b.id)?.embed.clone()?, b.embed?))).collect();
        Self {
            summary: view.canvas,
            access: view.access,
            editor: Editor::new(doc),
            live: None,
            status: "Connecting…",
            viewers: BTreeMap::new(),
            cards,
            shares: view.shares,
        }
    }

    /// Sends only the current queue head and selection.
    pub fn publish(&self) {
        if let Some(link) = &self.live {
            link.publish(&self.editor.doc, self.editor.cursor());
        }
    }
}

/// In-memory canvas browser and reader.
#[derive(Default)]
pub(crate) struct Canvases {
    /// Whether the browser or a document is visible.
    pub visible: bool,
    /// Requested layout. Small windows always give the document a full page.
    pub beside: bool,
    /// Channel whose main canvas was requested.
    pub channel: Option<ChannelId>,
    /// Rejects callbacks from a previous opening, even for the same document.
    pub generation: Uuid,
    /// Search text kept outside the global recent search list.
    pub query: TextEdit,
    /// Visible summaries in server order.
    pub list: Vec<CanvasSummary>,
    /// Continuation of the current list or search.
    pub next: Option<String>,
    /// Request for the primary screen in progress.
    pub busy: bool,
    /// A recoverable error. Server text is never shown here.
    pub error: bool,
    /// The only active replica in this window.
    pub open: Option<Open>,
    /// Current modal.
    pub dialog: Option<Dialog>,
    /// File choices returned by the server for the insert dialog.
    pub files: Vec<rivet_core::file::File>,
    /// Modal input.
    pub input: TextEdit,
    /// Optional panel at the right.
    pub panel: Option<Panel>,
    /// Threads on the selected block.
    pub comments: Vec<CanvasCommentThread>,
    /// Root comment to reply to, if any.
    pub reply: Option<CanvasCommentId>,
    /// Unsent comment, never stored on disk.
    pub comment: TextEdit,
    /// Version history in reverse order.
    pub versions: Vec<CanvasVersionSummary>,
    /// Older versions after this ID.
    pub older: Option<CanvasVersionId>,
    /// A server-resolved read-only historical view.
    pub preview: Option<CanvasVersionView>,
    /// Drag session for the current document.
    pub sort: SortableState,
}

impl Canvases {
    /// The server has yet to confirm some local changes.
    pub fn dirty(&self) -> bool {
        self.open.as_ref().is_some_and(|o| !o.editor.doc.pending_batches().is_empty())
    }

    /// Closes tools the reader can no longer use. Keep any pending quit question.
    fn update_access(&mut self, access: CanvasAccess) {
        let Some(o) = &mut self.open else { return };
        o.access = access;
        if !access.can_manage() {
            o.shares.clear();
        }
        let allowed = match self.dialog {
            Some(Dialog::Share) => access.can_manage(),
            Some(Dialog::Insert | Dialog::Link | Dialog::Files | Dialog::Rename | Dialog::Save) => access.can_edit(),
            _ => true,
        };
        if !allowed {
            self.dialog = None;
            self.input = TextEdit::default();
            self.files.clear();
        }
    }

    /// Starts a modal without leaking input from the last one.
    pub fn ask(&mut self, dialog: Dialog) {
        self.input = TextEdit::new(if dialog == Dialog::Rename { self.open.as_ref().map_or("", |o| o.summary.title.as_str()) } else { "" });
        self.dialog = Some(dialog);
    }

    /// Closes the innermost canvas surface.
    pub fn dismiss(&mut self, tx: &mut Tx) {
        if self.dialog.take() == Some(Dialog::Quit) {
            tx.cancel_quit();
        }
        self.input = TextEdit::default();
    }
}

impl App {
    /// Guards a navigation that would drop the pending queue.
    pub(crate) fn leave_canvas(&mut self, then: impl Fn(&mut App) + 'static) -> bool {
        self.leave_canvas_tx(move |s, _| then(s))
    }

    /// Resumes the original navigation with the confirmation button's transaction.
    pub(crate) fn leave_canvas_tx(&mut self, then: impl Fn(&mut App, &mut Tx) + 'static) -> bool {
        if !self.canvases.visible {
            return true;
        }
        if self.canvases.dirty() {
            let generation = self.canvases.generation;
            self.confirm = Some(Confirm::with_tx(
                "Discard unsaved changes?",
                "These changes are only on this computer. Leaving now will lose them.",
                "Discard",
                move |s, tx| {
                    if s.canvases.generation == generation {
                        s.canvases = Canvases::default();
                        then(s, tx);
                    }
                },
            ));
            return false;
        }
        self.canvases = Canvases::default();
        true
    }

    /// Leaves the document, returning to its original list or conversation.
    pub(crate) fn close_canvas(&mut self) {
        let list = self.canvases.open.is_some() && self.canvases.channel.is_none();
        let close = move |s: &mut App| {
            if list { s.browse_canvases() } else { s.changed() }
        };
        if self.leave_canvas(close) {
            close(self);
        }
    }

    /// Starts an opening with a new generation to fence late HTTP and socket callbacks.
    fn begin_canvas(&mut self, channel: Option<ChannelId>) {
        if channel.is_some() {
            self.pane.set_open(true);
        }
        self.close_workspace_pages();
        if let Some(home) = &mut self.home {
            home.later.open = false;
            home.activity.close();
            home.threads_page.close();
            home.thread = None;
        }
        self.canvases = Canvases { visible: true, beside: channel.is_some(), channel, generation: Uuid::new_v4(), ..Default::default() };
        self.changed();
    }

    /// Opens the workspace collection.
    pub fn browse_canvases(&mut self) {
        if self.home.is_none() || !self.leave_canvas(Self::browse_canvases) {
            return;
        }
        self.begin_canvas(None);
        self.list_canvases(false);
    }

    /// Queries the current workspace by title and body without writing search history.
    pub(crate) fn list_canvases(&mut self, more: bool) {
        let c = &mut self.canvases;
        if c.open.is_some() {
            return;
        }
        c.generation = Uuid::new_v4();
        c.busy = true;
        c.error = false;
        if !more {
            c.list.clear();
            c.next = None;
        }
        let after = c.next.clone();
        let query = c.query.text.trim().to_owned();
        if query.is_empty() {
            self.canvas_call(List { after, ..Default::default() }, |s, out| {
                s.canvases.list.extend(out.canvases);
                s.canvases.next = out.next;
            });
        } else {
            self.canvas_call(search::Canvases { query, after, zone: None, limit: None, sort: search::Sort::Relevance }, |s, out| {
                s.canvases.list.extend(out.hits.into_iter().map(|h| h.canvas));
                s.canvases.next = out.next;
            });
        }
    }

    /// Opens one standalone or shared document from the collection.
    pub fn open_canvas(&mut self, canvas: CanvasId) {
        if self.home.is_none() || !self.leave_canvas(move |s| s.open_canvas(canvas)) {
            return;
        }
        self.begin_canvas(None);
        self.canvases.busy = true;
        self.canvas_call(Get { canvas }, Self::install_canvas);
    }

    /// Loads a channel's main canvas, offering creation only for a writable channel.
    pub fn channel_canvas(&mut self, channel: ChannelId) {
        if self.home.is_none() || !self.leave_canvas(move |s| s.channel_canvas(channel)) {
            return;
        }
        self.begin_canvas(Some(channel));
        self.canvases.busy = true;
        self.canvas_call(GetForChannel { channel }, move |s, view| {
            if let Some(view) = view {
                s.install_canvas(view)
            } else if s.home.as_ref().and_then(|h| h.store.channel(channel)).is_some_and(|e| !e.channel.archived) {
                s.canvases.ask(Dialog::Create);
            }
        });
    }

    /// Guards callbacks against dismissal, workspace switches and a later opening of the same ID.
    fn canvas_call<M: Method>(&mut self, req: M, done: impl FnOnce(&mut App, M::Output) + Send + 'static) {
        let generation = self.canvases.generation;
        self.backend.call(req, move |s, result| {
            if s.canvases.generation != generation || !s.canvases.visible {
                return;
            }
            s.canvases.busy = false;
            match result {
                Ok(out) => {
                    s.canvases.error = false;
                    done(s, out);
                }
                Err(e) if matches!(e.code, ErrorCode::NotFound | ErrorCode::Forbidden) && s.canvases.open.is_some() => {
                    s.refresh_canvas_access();
                }
                Err(_) => {
                    s.canvases.error = true;
                    s.toast_error("Couldn’t complete that canvas request. Try again.");
                }
            }
        });
    }

    /// Rechecks visibility before closing. Losing one share can still leave another.
    fn refresh_canvas_access(&mut self) {
        let Some(o) = &mut self.canvases.open else { return };
        let canvas = o.summary.id;
        o.cards.clear();
        self.canvases.preview = None;
        let generation = self.canvases.generation;
        self.backend.call(Get { canvas }, move |s, answer| {
            if generation != s.canvases.generation {
                return;
            }
            match answer {
                Ok(view) => {
                    s.canvases.update_access(view.access);
                    if let Some(o) = &mut s.canvases.open {
                        o.shares = view.shares;
                        o.summary = view.canvas;
                        for block in view.blocks {
                            if let Some(card) = block.embed
                                && let Some(target) = view.snapshot.blocks.iter().find(|b| b.id == block.id).and_then(|b| b.embed.clone())
                            {
                                o.cards.insert(target, card);
                            }
                        }
                    }
                }
                Err(e) if matches!(e.code, ErrorCode::Forbidden | ErrorCode::NotFound | ErrorCode::Unauthenticated) => s.canvas_revoked(),
                Err(_) => s.toast_error("Couldn’t check canvas access. Try again."),
            }
        });
    }

    /// Deletes every local copy, including preview and comment text.
    fn canvas_revoked(&mut self) {
        self.canvases = Canvases::default();
        self.toast("You can no longer open this canvas.");
        self.changed();
    }

    /// Updates permissions and titles after workspace events.
    pub(crate) fn canvas_event(&mut self, event: &Event) {
        if !self.canvases.visible {
            return;
        }
        let current = self.canvases.open.as_ref().map(|o| o.summary.id);
        if let Event::MessageUpdated { message } = event
            && self.canvases.open.as_ref().is_some_and(|o| o.cards.contains_key(&EmbedTarget::Message { message: message.id }))
        {
            self.refresh_canvas_access();
        }
        match event {
            Event::ChannelLeft { .. } | Event::ChannelDeleted { .. } | Event::MessagesPurged { .. } if current.is_some() => {
                self.refresh_canvas_access()
            }
            Event::ChannelLeft { .. } | Event::ChannelDeleted { .. } if self.canvases.channel.is_none() => self.list_canvases(false),
            Event::MemberUpdated { member }
                if self.home.as_ref().is_some_and(|h| h.store.me().id == member.id && h.store.me().role != member.role) =>
            {
                self.refresh_canvas_access()
            }
            Event::CanvasDeleted { canvas } if current == Some(*canvas) => self.canvas_revoked(),
            Event::CanvasAccessChanged { canvas } if current == Some(*canvas) => self.refresh_canvas_access(),
            Event::CanvasUpdated { canvas } if current == Some(canvas.id) => {
                if let Some(o) = &mut self.canvases.open {
                    o.summary = canvas.clone();
                }
            }
            Event::CanvasAccessChanged { .. } | Event::CanvasDeleted { .. } | Event::CanvasUpdated { .. }
                if current.is_none() && !self.canvases.busy && self.canvases.channel.is_none() && self.canvases.dialog.is_none() =>
            {
                self.list_canvases(false)
            }
            _ => {}
        }
    }

    /// Installs the initial snapshot and begins collaboration without blocking the window.
    pub(crate) fn install_canvas(&mut self, view: CanvasView) {
        let mut open = Open::new(view);
        let generation = Uuid::new_v4();
        open.live = self.backend.canvas_live(open.summary.id, &open.editor.doc, generation);
        self.canvases = Canvases {
            generation,
            open: Some(open),
            visible: true,
            channel: self.canvases.channel,
            beside: self.canvases.beside,
            ..Default::default()
        };
    }

    /// Applies one ordered transport update before the delivery receipt drops.
    pub(crate) fn canvas_update(&mut self, update: Update) {
        use CanvasServerFrame as Frame;
        if let Update::Frame(Frame::Ready { access, .. } | Frame::Access { access }) = &update {
            self.canvases.update_access(*access);
        }
        let Some(o) = &mut self.canvases.open else { return };
        let mut resolve = false;
        match update {
            Update::Revoked => return self.canvas_revoked(),
            Update::Offline => {
                o.status = "Offline";
                o.viewers.clear();
            }
            Update::Polling => o.status = "Connected without live cursors",
            Update::Refused => o.status = "Couldn’t save changes",
            Update::Frame(frame) => {
                o.editor.remote(&frame);
                match frame {
                    Frame::Ready { viewers, .. } => {
                        o.status = "";
                        o.viewers = viewers.into_iter().map(|id| (id, None)).collect();
                    }
                    Frame::Viewer { member, present } => {
                        if present {
                            o.viewers.entry(member).or_default();
                        } else {
                            o.viewers.remove(&member);
                        }
                    }
                    Frame::Cursor { member, cursor } => {
                        o.viewers.insert(member, cursor);
                    }
                    Frame::CommentsChanged => {
                        if let Some(Panel::Comments(id)) = self.canvases.panel {
                            self.load_canvas_comments(id);
                        }
                        return;
                    }
                    Frame::Ops { .. } | Frame::Reload { .. } => resolve = true,
                    _ => {}
                }
            }
        }
        o.publish();
        if resolve {
            self.resolve_cards();
        }
    }

    /// Resolves new cards using this reader's access. Missing answers stay neutral.
    fn resolve_cards(&mut self) {
        let Some(o) = &mut self.canvases.open else { return };
        let targets: Vec<_> = o.editor.doc.state().ordered_blocks().into_iter().filter_map(|b| b.embed.clone()).collect();
        o.cards.retain(|target, _| targets.contains(target));
        let missing: Vec<_> = targets.into_iter().filter(|target| !o.cards.contains_key(target)).collect();
        let canvas = o.summary.id;
        for chunk in missing.chunks(32) {
            let targets = chunk.to_vec();
            self.canvas_call(ResolveEmbeds { canvas, targets: targets.clone() }, move |s, out| {
                if let Some(o) = &mut s.canvases.open {
                    o.cards.extend(targets.into_iter().zip(out.embeds));
                }
            });
        }
    }

    /// Groups edits from a single keyboard or pointer gesture and enforces read-only mode.
    pub(crate) fn edit_canvas(&mut self, edit: impl FnOnce(&mut Editor)) {
        let Some(o) = self.canvases.open.as_mut().filter(|o| o.access.can_edit()) else { return };
        edit(&mut o.editor);
        o.editor.finish();
        o.publish();
        let limited = std::mem::take(&mut o.editor.limited);
        if self.canvases.dirty() && self.is_switching() {
            self.cancel_switch();
        }
        if limited {
            self.toast_error("This edit is too large. Try fewer blocks or shorter text.");
        }
    }

    /// Reads a block thread. A late page for a different block cannot replace it.
    pub(crate) fn load_canvas_comments(&mut self, block: CanvasBlockId) {
        let Some(o) = &self.canvases.open else { return };
        if self.canvases.panel != Some(Panel::Comments(block)) {
            self.canvases.comments.clear();
            self.canvases.reply = None;
            self.canvases.comment = TextEdit::default();
        }
        self.canvases.panel = Some(Panel::Comments(block));
        self.canvas_call(Comments { canvas: o.summary.id, block: Some(block), include_resolved: true }, move |s, out| {
            if s.canvases.panel == Some(Panel::Comments(block)) {
                s.canvases.comments = out.threads;
            }
        });
    }

    /// Posts a root or a reply and refreshes the thread.
    pub(crate) fn post_canvas_comment(&mut self) {
        let Some(o) = self.canvases.open.as_ref().filter(|o| o.access.can_edit()) else { return };
        let Some(Panel::Comments(block)) = self.canvases.panel else { return };
        let text = self.canvases.comment.text.trim().to_owned();
        if check_comment_text(&text).is_err() {
            self.toast_error("Enter a comment of up to 4,000 characters.");
            return;
        }
        self.canvas_call(CommentAdd { canvas: o.summary.id, block, parent: self.canvases.reply, text: text.clone() }, move |s, _| {
            if s.canvases.panel == Some(Panel::Comments(block)) {
                if s.canvases.comment.text.trim() == text {
                    s.canvases.comment = TextEdit::default();
                    s.canvases.reply = None;
                }
                s.load_canvas_comments(block);
            }
        });
    }

    /// Resolves or reopens the root of a discussion.
    pub(crate) fn resolve_canvas_comment(&mut self, comment: CanvasCommentId, resolved: bool) {
        let Some(o) = self.canvases.open.as_ref().filter(|o| o.access.can_edit()) else { return };
        self.canvas_call(CommentResolve { canvas: o.summary.id, comment, resolved }, |s, root| {
            if s.canvases.panel == Some(Panel::Comments(root.block)) {
                s.load_canvas_comments(root.block);
            }
        });
    }

    /// Opens the next history page or refreshes the newest versions.
    pub(crate) fn canvas_history(&mut self, after: Option<CanvasVersionId>) {
        let Some(o) = &self.canvases.open else { return };
        self.canvases.panel = Some(Panel::History);
        self.canvases.preview = None;
        if after.is_none() {
            self.canvases.versions.clear();
        }
        self.canvas_call(Versions { canvas: o.summary.id, after, limit: None }, |s, out| {
            s.canvases.versions.extend(out.versions);
            s.canvases.older = out.next;
        });
    }

    /// Loads a historical preview without replacing the live document.
    pub(crate) fn preview_canvas(&mut self, version: CanvasVersionId) {
        let Some(o) = &self.canvases.open else { return };
        self.canvas_call(GetVersion { canvas: o.summary.id, version }, |s, out| {
            if s.canvases.panel == Some(Panel::History) {
                s.canvases.preview = Some(out);
            }
        });
    }

    /// Confirms replacement of the document with a previous version.
    pub(crate) fn restore_canvas(&mut self, version: CanvasVersionId) {
        let Some(o) = self.canvases.open.as_ref().filter(|o| o.access.can_edit()) else { return };
        let canvas = o.summary.id;
        self.confirm = Some(Confirm::new(
            "Restore this version?",
            "Everyone will see this version in place of the current document.",
            "Restore",
            move |s| {
                if s.canvases.dirty() {
                    s.toast("Wait for changes to save before restoring.");
                    return;
                }
                if s.canvases.open.as_ref().is_some_and(|o| o.summary.id == canvas) {
                    s.canvas_call(RestoreVersion { canvas, version }, |s, out| {
                        if let Some(o) = &mut s.canvases.open {
                            let seq = out.view.canvas.seq;
                            o.summary = out.view.canvas;
                            s.canvas_update(Update::Frame(CanvasServerFrame::Reload { seq, snapshot: out.view.snapshot }));
                        }
                        s.canvases.panel = None;
                    });
                }
            },
        ));
    }

    /// Changes one grant on a standalone canvas.
    pub(crate) fn share_canvas(&mut self, target: ShareTarget, access: Option<ShareAccess>) {
        let Some(o) = self.canvases.open.as_ref().filter(|o| o.access.can_manage() && o.summary.channel.is_none()) else { return };
        self.canvas_call(Share { canvas: o.summary.id, target, access }, |s, out| {
            if let Some(o) = &mut s.canvases.open {
                o.shares = out.shares;
            }
        });
    }

    /// Lists accessible attachments for the current file name filter.
    pub(crate) fn canvas_files(&mut self) {
        if self.canvases.dialog != Some(Dialog::Files) {
            self.canvases.ask(Dialog::Files);
        }
        let query = self.canvases.input.text.clone();
        let request = rivet_core::file::List {
            query: (!query.is_empty()).then_some(query.clone()),
            channel: None,
            from: None,
            kind: None,
            after: None,
        };
        self.canvas_call(request, move |s, out| {
            if s.canvases.dialog == Some(Dialog::Files) && s.canvases.input.text == query {
                s.canvases.files = out.files;
            }
        });
    }

    /// Submits a title, a version label, or a link.
    pub(crate) fn canvas_submit(&mut self) {
        let title = self.canvases.input.text.trim().to_owned();
        let Some(dialog) = self.canvases.dialog else { return };
        if dialog == Dialog::Create {
            if self.canvases.busy {
                return;
            }
            self.canvases.busy = true;
            self.canvas_call(Create { channel: self.canvases.channel, title, blocks: vec![NewBlock::default()] }, Self::install_canvas);
            return;
        }
        let Some(o) = self.canvases.open.as_ref().filter(|o| o.access.can_edit()) else { return };
        let canvas = o.summary.id;
        match dialog {
            Dialog::Rename => self.canvas_call(Rename { canvas, title }, |s, out| {
                if let Some(o) = &mut s.canvases.open {
                    o.summary = out;
                }
                s.canvases.dialog = None;
            }),
            Dialog::Save if !self.canvases.dirty() => self.canvas_call(SaveVersion { canvas, label: title }, |s, _| {
                s.canvases.dialog = None;
                s.canvas_history(None);
            }),
            Dialog::Save => self.toast("Wait for changes to save before making a version."),
            Dialog::Files => self.canvas_files(),
            Dialog::Link | Dialog::Insert => {
                if dialog == Dialog::Insert
                    && let Some(link) = crate::link::RivetLink::parse(&title)
                    && self.home.as_ref().is_some_and(|h| h.store.workspace().id == link.workspace())
                {
                    use crate::link::RivetLink;
                    let target = match link {
                        RivetLink::Message(link) => EmbedTarget::Message { message: link.message },
                        RivetLink::Thread { root, .. } => EmbedTarget::Message { message: root },
                        RivetLink::Channel { channel, .. } => EmbedTarget::Channel { channel },
                        _ => {
                            self.toast_error("Choose a message or channel link.");
                            return;
                        }
                    };
                    self.edit_canvas(|e| {
                        e.insert(BlockKind::Embed, Some(target));
                    });
                    self.canvases.dialog = None;
                    return;
                }
                let target = EmbedTarget::Link { url: title.clone(), title: None };
                if check_embed_target(&target).is_err() || title.contains(['<', '>', '|']) {
                    self.toast_error("Enter a valid web address.");
                    return;
                }
                self.edit_canvas(|e| {
                    if dialog == Dialog::Insert {
                        e.insert(BlockKind::Embed, Some(target));
                    } else if let Some(id) = e.active
                        && let Some(field) = e.fields.get_mut(&id)
                    {
                        let (a, b) = field.range();
                        let label = &field.text[a..b];
                        let value = if label.is_empty() { format!("<{title}>") } else { format!("<{title}|{label}>") };
                        field.insert(&value);
                        e.changed(id);
                    }
                });
                self.canvases.dialog = None;
            }
            _ => {}
        }
    }

    /// Opens a copy only after the current document has reached the server.
    pub(crate) fn duplicate_canvas(&mut self) {
        let Some(o) = &self.canvases.open else { return };
        if self.canvases.dirty() {
            self.toast("Wait for changes to save before duplicating.");
            return;
        }
        self.canvas_call(Duplicate { canvas: o.summary.id, title: None }, |s, view| {
            if s.canvases.dirty() {
                s.toast("Find the new copy in Canvases.");
                return;
            }
            s.canvases.channel = None;
            s.canvases.beside = false;
            s.install_canvas(view);
        });
    }

    /// Asks for explicit confirmation before permanent deletion.
    pub(crate) fn delete_canvas(&mut self) {
        let Some(o) = self.canvases.open.as_ref().filter(|o| o.access.can_manage()) else { return };
        let canvas = o.summary.id;
        self.canvases.dialog = None;
        self.confirm =
            Some(Confirm::new("Delete this canvas?", "Everyone will lose access to the document and its history.", "Delete", move |s| {
                if s.canvases.open.as_ref().is_some_and(|o| o.summary.id == canvas) {
                    s.canvas_call(Delete { canvas }, |s, _| {
                        s.canvases = Canvases::default();
                        s.changed();
                    });
                }
            }));
    }
}

impl App {
    /// Falls back to a full page if the conversation would be narrower than its minimum.
    pub(crate) fn canvas_full(&self, width: f32) -> bool {
        self.canvases.visible
            && (!self.canvases.beside || width - self.sidebar.shown_width() - self.pane.width() < crate::ui::MIN_CONVERSATION)
    }
}
