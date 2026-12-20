//! Lists, saved layouts and item discussions in the workspace panel.

mod board;
mod editor;
pub(crate) mod scenes;
mod table;
mod view;

use std::collections::HashSet;
use std::sync::Arc;

use rivet_core::lists::{self as api, Field, GroupFilter, ListAccess, ListShare, ListView, WorkList};
use rivet_core::workspace::Role;
use rivet_core::{ApiError, ChannelId, Event, EventSeq, FieldId, ListId, ListItemId, ListViewId, Method};
use rune::{TextEdit, Tx};
use uuid::Uuid;

use crate::actions::lists::{self as list_actions, Open};
use crate::actions::{Action, ReadTarget};
use crate::app::{App, Home};
use editor::{Draft, Form};
pub(crate) use view::{dialog, page, sidebar};

/// Pending follow-up reload when item changes arrive while a row query is in flight.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DirtyRows {
    /// A gateway event at this sequence arrived; reload only if the finished page is older.
    At(EventSeq),
    /// A local write finished during the query; always reload once after the current page.
    Always,
}

impl DirtyRows {
    /// Keeps the stronger trigger so bursts of gateway events coalesce into one reload.
    fn record(slot: &mut Option<Self>, next: Self) {
        *slot = Some(match (*slot, next) {
            (Some(Self::Always), _) | (_, Self::Always) => Self::Always,
            (Some(Self::At(prev)), Self::At(seq)) => Self::At(prev.max(seq)),
            (None, other) => other,
        });
    }

    /// Whether a page snapshot taken at `seq` is missing this change.
    fn stale(self, seq: EventSeq) -> bool {
        match self {
            Self::Always => true,
            Self::At(dirty) => dirty > seq,
        }
    }
}

/// State that belongs to the window. The store owns all confirmed values.
#[derive(Default)]
pub(crate) struct Lists {
    /// Whether the page covers the conversation.
    pub(crate) open: bool,
    /// Focus before opening the directory.
    focus: Option<String>,
    /// Identity of this visit. A reply for a previous visit cannot change this page.
    visit: Uuid,
    /// Optional channel restriction, including shares with this channel.
    channel: Option<ChannelId>,
    /// List IDs returned for this channel or workspace.
    directory: HashSet<ListId>,
    /// Local directory search across all pages.
    search: TextEdit,
    /// Show archived lists instead of active lists.
    archived: bool,
    /// Selected list, or the directory.
    list: Option<ListId>,
    /// Last permission shown to the reader.
    access: Option<ListAccess>,
    /// Selected saved layout. None means the unfiltered table.
    view: Option<ListViewId>,
    /// Show board columns as sections of a table.
    grouped: bool,
    /// Ordered top-level item IDs for the current server query.
    rows: Arc<Vec<ListItemId>>,
    /// Opaque key for the next slice of the current query.
    next: Option<String>,
    /// Changes whenever a confirmed page or local write replaces the same IDs.
    version: u64,
    /// Identifies one sort and filter snapshot across all its pages.
    query: Uuid,
    /// A page request is pending.
    loading: bool,
    /// A top-level row query is currently in flight.
    rows_loading: bool,
    /// Coalesced item updates received while a row query ran.
    rows_dirty: Option<DirtyRows>,
    /// Item in the inspector.
    item: Option<ListItemId>,
    /// Number of outstanding requests for children and comments.
    inspecting: usize,
    /// Active editing surface and unsaved input.
    draft: Draft,
    /// List grants, only loaded for managers.
    shares: Vec<ListShare>,
    /// Whether a change awaits confirmation from the server.
    saving: bool,
    /// Failure or permission notice safe to present in the window.
    notice: Option<String>,
    /// Card and destination under the pointer.
    drag: Option<(ListItemId, GroupFilter)>,
    /// Temporary placement until both writes finish.
    pending: Option<board::Placement>,
}

impl Lists {
    /// Whether a modal form owns focus.
    pub(crate) fn blocking(&self) -> bool {
        self.open && self.draft.modal()
    }

    /// Metadata for the current list, absent until the first answer.
    fn current<'a>(&self, h: &'a Home) -> Option<&'a WorkList> {
        h.store.list(self.list?)
    }

    /// Effective ability to change content, including channel archive state.
    fn editable(&self, h: &Home) -> bool {
        self.current(h).is_some_and(|l| {
            !l.archived
                && h.store.list_access(l.id) >= Some(ListAccess::Edit)
                && !l.channel.and_then(|id| h.store.channel(id)).is_some_and(|c| c.channel.archived)
        })
    }

    /// A new channel list needs a writable channel.
    fn can_create(&self, h: &Home) -> bool {
        h.store.me().role != Role::Guest && self.channel.is_none_or(|id| h.store.channel(id).is_some_and(|e| !e.channel.archived))
    }

    /// Guests may edit items but cannot change the schema.
    fn structure(&self, h: &Home) -> bool {
        self.editable(h) && h.store.me().role != Role::Guest
    }

    /// Schema of the current list.
    fn fields<'a>(&self, h: &'a Home) -> &'a [Field] {
        self.list.and_then(|id| h.store.list_fields(id)).unwrap_or_default()
    }

    /// Current layout from the live cache.
    fn layout<'a>(&self, h: &'a Home) -> Option<&'a ListView> {
        h.store.list_views(self.list?)?.iter().find(|v| Some(v.id) == self.view)
    }

    /// The board field, if it still exists.
    fn group<'a>(&self, h: &'a Home) -> Option<&'a Field> {
        let id = self.layout(h)?.group_by?;
        self.fields(h).iter().find(|f| f.id == id)
    }

    /// Whether the current view uses a sort other than ascending manual order.
    pub(super) fn custom_sort(&self, h: &Home) -> bool {
        self.layout(h).and_then(|v| v.sort).is_some_and(|sort| sort != api::ItemSort::default())
    }

    /// Whether the current view relies on server-side filtering or custom sorting.
    fn server_query(&self, h: &Home) -> bool {
        self.layout(h).is_some_and(|v| !v.filters.is_empty() || self.custom_sort(h))
    }

    /// Visible columns in saved order. An empty selection means all fields.
    fn columns<'a>(&self, h: &'a Home) -> Vec<&'a Field> {
        let fields = self.fields(h);
        if let Some(v) = self.layout(h).filter(|v| !v.visible_fields.is_empty()) {
            v.visible_fields.iter().filter_map(|id| fields.iter().find(|f| f.id == *id)).collect()
        } else {
            fields.iter().collect()
        }
    }
}

impl App {
    /// Opens Lists and leaves the underlying conversation available for Escape.
    pub(crate) fn open_lists(&mut self, target: Open) {
        let again = target.clone();
        if !self.leave_canvas(move |s| s.open_lists(again.clone())) {
            return;
        }
        let Some(h) = &self.home else { return };
        let places = [h.transcript.place(), h.thread.as_ref().and_then(|t| t.place())];
        for place in places.into_iter().flatten() {
            self.flush_draft(place);
        }
        let focus = self.default_return_focus();
        self.close_workspace_pages();
        self.workspace_menu = false;
        if let Some(h) = &mut self.home {
            h.later.open = false;
            h.activity.close();
            h.threads_page.close();
            h.message_menu = None;
            h.emoji_picker = None;
        }
        self.lists = Lists {
            open: true,
            focus,
            channel: target.channel,
            list: target.list,
            view: target.view,
            item: target.item,
            ..Default::default()
        };
        self.refresh_lists();
        self.changed();
    }

    /// Invalidates late answers and releases the extra foreground cache space.
    pub(crate) fn leave_lists(&mut self) {
        if self.lists.open {
            self.lists = Lists::default();
            if let Some(h) = &mut self.home {
                h.store.focus_list(None);
            }
        }
    }

    /// Closes the editor, inspector, list and directory in that order.
    pub(crate) fn close_list_layer(&mut self, tx: &mut Tx) -> bool {
        if self.lists.draft.form.is_some() {
            self.lists.draft = Draft::default();
        } else if self.lists.item.take().is_some() {
            self.lists.inspecting = 0;
        } else if self.lists.list.is_some() {
            self.show_list(None);
        } else {
            let focus = self.lists.focus.take();
            self.leave_lists();
            self.restore_focus(focus, tx);
        }
        self.changed();
        true
    }

    /// Keeps the channel and directory search when moving between a list and the directory.
    fn show_list(&mut self, list: Option<ListId>) {
        let old = std::mem::take(&mut self.lists);
        self.lists = Lists {
            open: true,
            focus: old.focus,
            channel: old.channel,
            search: old.search,
            archived: old.archived,
            directory: old.directory,
            list,
            ..Default::default()
        };
        self.refresh_lists();
        self.changed();
    }

    /// Sends a read for this visit. A different workspace always has a different visit.
    fn list_read<M: Action + Method>(
        &mut self,
        request: M,
        item: Option<ListItemId>,
        apply: impl FnOnce(&mut App, <M as Method>::Output) + Send + 'static,
    ) {
        if self.home.is_none() {
            return;
        }
        let visit = self.lists.visit;
        list_actions::dispatch(self, request, ReadTarget::Window, move |app, result| {
            if app.lists.visit != visit || !app.lists.open || (item.is_some() && app.lists.item != item) {
                return;
            }
            match result {
                Ok(output) => apply(app, output),
                Err(error)
                    if <M as Method>::NAME == "lists.get"
                        && matches!(error.code, rivet_core::ErrorCode::NotFound | rivet_core::ErrorCode::Forbidden) =>
                {
                    app.lost_list()
                }
                Err(error) if item.is_some() => {
                    app.lists.inspecting = 0;
                    app.lists.notice = Some(error.message);
                }
                Err(error) => app.list_error(error),
            }
        });
    }

    /// Shows a retryable error without changing what the reader typed.
    fn list_error(&mut self, error: ApiError) {
        self.lists.loading = false;
        self.lists.rows_loading = false;
        self.lists.rows_dirty = None;
        self.lists.inspecting = 0;
        self.lists.notice = Some(error.message);
    }

    /// A reconnect can retry a failed read without invalidating a pending write.
    pub(crate) fn reconnect_lists(&mut self) {
        if self.lists.open && !self.lists.saving && self.lists.pending.is_none() {
            self.refresh_lists();
        }
    }

    /// Refreshes confirmed data after reconnect or retry, keeping the editor intact.
    pub(crate) fn refresh_lists(&mut self) {
        let Some(h) = &mut self.home else { return };
        h.store.focus_list(self.lists.list);
        self.lists.visit = Uuid::new_v4();
        self.lists.query = Uuid::new_v4();
        self.lists.pending = None;
        self.lists.saving = false;
        self.lists.loading = true;
        self.lists.rows_loading = false;
        self.lists.rows_dirty = None;
        self.lists.notice = None;
        if let Some(list) = self.lists.list {
            self.list_read(api::Get { list }, None, move |app, detail| {
                let Some(h) = &mut app.home else { return };
                h.store.apply_list_detail(detail);
                if h.store.list(list).is_none() {
                    app.lost_list();
                    return;
                }
                app.lists.access = h.store.list_access(list);
                if app.lists.view.is_some() && app.lists.layout(h).is_none() {
                    app.lists.view = None;
                }
                app.reload_rows();
                if let Some(item) = app.lists.item {
                    app.inspect_item(item);
                }
                if app.lists.draft.form == Some(Form::Share) {
                    app.load_shares();
                }
            });
        } else {
            self.directory_page(None, HashSet::new());
        }
    }

    /// Fetches all directory pages so search includes older lists and archived lists.
    fn directory_page(&mut self, after: Option<String>, mut ids: HashSet<ListId>) {
        let request = api::List { channel: self.lists.channel, include_archived: true, after, limit: api::MAX_LIST_PAGE };
        self.list_read(request, None, move |app, page| {
            let Some(h) = &mut app.home else { return };
            ids.extend(page.lists.iter().map(|s| s.list.id));
            h.store.apply_lists_snapshot(page.lists, page.seq);
            if let Some(next) = page.next {
                app.directory_page(Some(next), ids);
            } else {
                app.lists.directory = ids;
                app.lists.loading = false;
            }
        });
    }

    /// Switches query and invalidates any older cursor.
    fn select_view(&mut self, view: Option<ListViewId>) {
        self.lists.view = view;
        self.lists.grouped = false;
        self.lists.rows = Arc::default();
        self.lists.next = None;
        self.reload_rows();
    }

    /// Rebuilds the loaded prefix in the background when membership or sort keys change.
    fn reload_rows(&mut self) {
        self.lists.query = Uuid::new_v4();
        self.lists.rows_dirty = None;
        self.row_page(None, Vec::new(), self.lists.rows.len());
    }

    /// Fetches the next hundred rows at the end of a table or board.
    fn more_rows(&mut self) {
        if !self.lists.loading
            && !self.lists.rows_loading
            && let Some(next) = self.lists.next.clone()
        {
            self.row_page(Some(next), self.lists.rows.as_ref().clone(), 0);
        }
    }

    /// Uses the server's filter and sort rules. Only IDs determine order, so live edits stay visible.
    fn row_page(&mut self, after: Option<String>, mut rows: Vec<ListItemId>, goal: usize) {
        if self.home.is_none() {
            return;
        }
        let Some(list) = self.lists.list else { return };
        self.lists.loading = true;
        self.lists.rows_loading = true;
        let query = self.lists.query;
        let req = api::ListItems {
            list,
            parent: None,
            view: self.lists.view,
            filters: None,
            sort: None,
            group: None,
            after,
            limit: api::MAX_ITEM_PAGE,
        };
        list_actions::dispatch(self, req, ReadTarget::Window, move |app, result| {
            if app.lists.query != query {
                return;
            }
            let page = match result {
                Ok(page) => page,
                Err(e) => return app.list_error(e),
            };
            let Some(h) = &mut app.home else { return };
            rows.extend(page.items.iter().map(|i| i.id));
            h.store.apply_list_items_page(list, page.items, page.seq);
            let stale = app.lists.rows_dirty.is_some_and(|dirty| dirty.stale(page.seq));
            if !stale
                && rows.len() < goal
                && let Some(next) = page.next
            {
                app.row_page(Some(next), rows, goal);
                return;
            }
            let final_rows = if app.lists.server_query(h) {
                let mut seen = HashSet::new();
                rows.retain(|id| seen.insert(*id) && h.store.list_item(list, *id).is_some());
                rows
            } else {
                // Unfiltered manual views draw from the live store so items created, updated or
                // deleted by gateway events during this request are not hidden by an older page.
                top_level_ids(h, list)
            };
            let target_goal = goal.max(final_rows.len());
            app.lists.version = app.lists.version.wrapping_add(1);
            // If another person's edit filters out the row or hides the column,
            // keep the same text available in the larger cell editor.
            if app.lists.draft.inline
                && let Some(Form::Cell(item, field)) = app.lists.draft.form
                && (!final_rows.contains(&item)
                    || !app.lists.columns(h).iter().any(|f| f.id == field)
                    || (app.lists.group(h).is_some() && !app.lists.grouped))
            {
                app.lists.draft.inline = false;
            }
            app.lists.rows = Arc::new(final_rows);
            app.lists.next = page.next;
            app.lists.rows_dirty = None;
            if stale {
                // Restart once to pick up coalesced changes newer than `page.seq`.
                app.lists.query = Uuid::new_v4();
                app.row_page(None, Vec::new(), target_goal);
            } else {
                app.lists.rows_loading = false;
                app.lists.loading = false;
            }
        });
    }

    /// Fetches a single row when opening a deep link, plus children and discussion.
    fn inspect_item(&mut self, item: ListItemId) {
        let Some(list) = self.lists.list else { return };
        self.lists.item = Some(item);
        self.lists.inspecting = 2;
        if let Some(h) = &self.home
            && h.store.list_item(list, item).is_none()
        {
            let seq = h.store.seq();
            self.list_read(api::GetItem { list, item }, Some(item), move |app, row| {
                if let Some(h) = &mut app.home {
                    h.store.apply_list_items_page(list, vec![row], seq);
                }
            });
        }
        self.list_read(
            api::ListItems {
                list,
                parent: Some(item),
                view: None,
                sort: None,
                filters: None,
                group: None,
                after: None,
                limit: api::MAX_ITEM_PAGE,
            },
            Some(item),
            move |app, page| {
                if let Some(h) = &mut app.home {
                    h.store.apply_list_items_page(list, page.items, page.seq);
                }
                app.lists.inspecting = app.lists.inspecting.saturating_sub(1);
            },
        );
        self.comment_page(list, item, None);
    }

    /// Merges discussion pages oldest first without replacing the comment draft.
    fn comment_page(&mut self, list: ListId, item: ListItemId, after: Option<String>) {
        self.list_read(api::ListComments { list, item, after, limit: api::MAX_COMMENT_PAGE }, Some(item), move |app, page| {
            if let Some(h) = &mut app.home {
                h.store.apply_list_comments_page(list, item, page.comments, page.seq);
            }
            if page.next.is_some() {
                app.comment_page(list, item, page.next);
            } else {
                app.lists.inspecting = app.lists.inspecting.saturating_sub(1);
            }
        });
    }

    /// Reads grants only while a manager has the sharing dialog open.
    fn load_shares(&mut self) {
        let Some(list) = self.lists.list else { return };
        self.lists.loading = true;
        self.list_read(api::ListShares { list }, None, |app, out| {
            app.lists.shares = out.shares;
            app.lists.loading = false;
        });
    }

    /// Returns to the directory after the server removes a list or revokes access.
    fn lost_list(&mut self) {
        if let Some(id) = self.lists.list {
            self.lists.directory.remove(&id);
        }
        self.show_list(None);
        self.lists.notice = Some("This list was removed or you lost access.".into());
    }

    /// Reconciles navigation after the client has applied a gateway event.
    pub(crate) fn lists_event(&mut self, event: &Event) {
        if !self.lists.open {
            return;
        }
        let Some(h) = &self.home else { return };
        let Some(id) = self.lists.list else {
            // A creation can reach the gateway before its HTTP answer opens the new list.
            if !self.lists.saving && matches!(event, Event::ListUpdated { .. } | Event::ListRemoved { .. }) {
                self.refresh_lists();
            }
            return;
        };
        if (self.lists.access.is_some() && h.store.list(id).is_none()) || matches!(event, Event::ListRemoved { list } if *list == id) {
            self.lost_list();
            return;
        }
        let access = h.store.list_access(id);
        if self.lists.access.is_some() && self.lists.access != access {
            self.lists.notice = Some("Your access to this list changed.".into());
            self.lists.shares.clear();
        }
        self.lists.access = access;
        match event {
            Event::ListViewsUpdated { list, .. } if *list == id => {
                if self.lists.layout(h).is_none() {
                    self.lists.view = None;
                }
                self.reload_rows();
            }
            Event::ListFieldsUpdated { list, .. } if *list == id => {
                if let Some(Form::Cell(_, field)) = self.lists.draft.form
                    && !self.lists.fields(h).iter().any(|f| f.id == field)
                {
                    self.lists.draft.inline = false;
                }
            }
            Event::ListItemUpdated { item } if item.list == id => {
                if item.parent.is_none() || self.lists.rows.contains(&item.id) {
                    let seq = h.store.seq();
                    self.live_rows_from_event(id, seq, false);
                }
            }
            Event::ListPositionsUpdated { list, .. } if *list == id => {
                let seq = h.store.seq();
                self.live_rows_from_event(id, seq, true);
            }
            Event::ListItemDeleted { list, item } if *list == id => {
                let seq = h.store.seq();
                let removed = *item;
                if let Some(Form::Cell(item, _)) = self.lists.draft.form
                    && h.store.list_item(id, item).is_none()
                {
                    self.lists.draft.inline = false;
                    self.lists.notice = Some("Someone removed this item.".into());
                }
                if self.lists.item.is_some_and(|item| h.store.list_item(id, item).is_none()) {
                    self.lists.item = None;
                    self.lists.notice = Some("Someone removed this item.".into());
                }
                if self.lists.server_query(h) && self.lists.rows.contains(&removed) {
                    // Drop the deleted row locally before the background query catches up.
                    let mut rows = self.lists.rows.as_ref().clone();
                    rows.retain(|row| *row != removed);
                    self.lists.version = self.lists.version.wrapping_add(1);
                    self.lists.rows = Arc::new(rows);
                }
                self.live_rows_from_event(id, seq, false);
            }
            _ => {}
        }
    }

    /// Manual order needs no round trip. A saved query reloads once, coalescing while busy.
    fn live_rows(&mut self, list: ListId) {
        self.sync_live_rows(list, DirtyRows::Always, false);
    }

    /// Applies a gateway item change immediately or schedules at most one follow-up reload.
    fn live_rows_from_event(&mut self, list: ListId, seq: EventSeq, positions_changed: bool) {
        self.sync_live_rows(list, DirtyRows::At(seq), positions_changed);
    }

    /// Reconciles `rows` after a gateway event or local write without starting concurrent queries.
    fn sync_live_rows(&mut self, list: ListId, trigger: DirtyRows, positions_changed: bool) {
        let Some(h) = &self.home else { return };
        if self.lists.server_query(h) {
            if self.lists.rows_loading {
                DirtyRows::record(&mut self.lists.rows_dirty, trigger);
            } else {
                self.reload_rows();
            }
        } else {
            self.lists.version = self.lists.version.wrapping_add(1);
            self.lists.rows = Arc::new(top_level_ids(h, list));
            if positions_changed && self.lists.rows_loading {
                // A rank rebalance causes `Store::apply_list_items_page` to drop older pages, so
                // schedule one reload if the in-flight page predates the rebalance.
                DirtyRows::record(&mut self.lists.rows_dirty, trigger);
            }
        }
    }
}

/// Top-level item IDs in manual ASCII rank order from the live store.
fn top_level_ids(h: &Home, list: ListId) -> Vec<ListItemId> {
    h.store.list_items(list).into_iter().filter(|i| i.parent.is_none()).map(|i| i.id).collect()
}

/// A change to a single cell leaves simultaneous edits to other cells intact.
fn cell_change(list: ListId, item: ListItemId, field: FieldId, value: Option<api::FieldValue>) -> api::UpdateItem {
    api::UpdateItem { list, item, title: None, completed: None, values: [(field, value)].into() }
}
