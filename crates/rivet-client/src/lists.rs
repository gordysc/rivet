//! In-memory, strictly bounded cache of work-tracking lists, fields, views, items and comments.
//!
//! The cache is owned by [`Store`](crate::Store) and is completely pure: it performs no IO and
//! reads no clock. Every map is bounded by explicit LRU caps so browsing many lists or receiving
//! high event traffic never grows memory without limit.

use std::collections::{HashMap, HashSet};

use rivet_core::lists::{Field, FieldValue, ListAccess, ListComment, ListDetail, ListItem, ListSummary, ListView, WorkList};
use rivet_core::{ChannelId, EventSeq, FieldId, ListCommentId, ListId, ListItemId, OptionId};

/// Maximum list metadata records retained in memory; older untouched entries are evicted LRU.
pub const MAX_CACHED_LISTS: usize = 200;
/// Maximum full list bodies (fields, views, items, comments) kept open in memory at once.
pub const MAX_OPEN_LIST_BODIES: usize = 8;
/// Maximum items cached inside one open list body; excess items are evicted LRU.
pub const MAX_CACHED_ITEMS_PER_LIST: usize = 500;
/// Maximum item comment threads cached inside one open list body.
pub const MAX_COMMENT_THREADS_PER_LIST: usize = 16;
/// Maximum comments retained per cached item thread, keeping the newest tail.
pub const MAX_CACHED_COMMENTS_PER_ITEM: usize = 100;
/// Maximum list-removal tombstones retained to block stale HTTP snapshots from reviving deleted lists.
pub const MAX_REMOVED_LIST_TOMBSTONES: usize = 256;

/// One cached list metadata entry with its last-known sequence and LRU stamp.
#[derive(Clone, Debug)]
struct CachedList {
    /// Latest known list metadata.
    list: WorkList,
    /// Caller's effective access level when learned from `lists.list` or `lists.get`.
    access: Option<ListAccess>,
    /// Highest event sequence reflected by `list`.
    seq: EventSeq,
    /// Monotonic touch counter for LRU eviction.
    touched: u64,
}

/// One cached list item with its last-known sequence and LRU stamp.
#[derive(Clone, Debug)]
struct CachedItem {
    /// Latest known item state.
    item: ListItem,
    /// Highest event sequence reflected by `item`.
    seq: EventSeq,
    /// Monotonic touch counter for LRU eviction.
    touched: u64,
}

/// Cached comment thread for one list item, bounded to [`MAX_CACHED_COMMENTS_PER_ITEM`].
#[derive(Clone, Debug)]
struct CachedComments {
    /// Comments ordered by `(seq, id)` ascending.
    comments: Vec<ListComment>,
    /// Deleted comment tombstones keyed by ID so older pages cannot revive deleted comments.
    removed_at: HashMap<ListCommentId, EventSeq>,
    /// Monotonic touch counter for LRU eviction across item threads in one list.
    touched: u64,
}

/// Full cached body (schema, views, items and comments) for one open list.
#[derive(Clone, Debug)]
struct ListBody {
    /// Fields in display order.
    fields: Vec<Field>,
    /// Saved views in display order.
    views: Vec<ListView>,
    /// Highest sequence reflected by `fields`.
    fields_seq: EventSeq,
    /// Highest sequence reflected by `views`.
    views_seq: EventSeq,
    /// Cached items keyed by ID, bounded by [`MAX_CACHED_ITEMS_PER_LIST`].
    items: HashMap<ListItemId, CachedItem>,
    /// Deleted item tombstones keyed by ID, bounded by [`MAX_CACHED_ITEMS_PER_LIST`].
    item_removed_at: HashMap<ListItemId, (EventSeq, u64)>,
    /// Cached item comment threads, bounded by [`MAX_COMMENT_THREADS_PER_LIST`].
    comments: HashMap<ListItemId, CachedComments>,
    /// Monotonic touch counter for LRU eviction across open list bodies.
    touched: u64,
}

/// Bounded in-memory cache of work-tracking lists managed by [`Store`](crate::Store).
#[derive(Clone, Debug, Default)]
pub(crate) struct ListStore {
    /// Cached list metadata keyed by ID, bounded by [`MAX_CACHED_LISTS`].
    lists: HashMap<ListId, CachedList>,
    /// Open list detail/item/comment caches keyed by ID, bounded by [`MAX_OPEN_LIST_BODIES`].
    bodies: HashMap<ListId, ListBody>,
    /// Removal tombstones (`seq`, `touched`) blocking stale snapshots from reviving removed lists.
    removed_at: HashMap<ListId, (EventSeq, u64)>,
    /// Monotonic counter used instead of a clock for deterministic LRU eviction.
    tick: u64,
}

impl ListStore {
    /// Advances and returns the monotonic LRU counter.
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.saturating_add(1);
        self.tick
    }

    /// Returns whether `list_id` was removed at or after `seq`.
    fn is_removed_since(&self, list_id: ListId, seq: EventSeq) -> bool {
        self.removed_at.get(&list_id).is_some_and(|&(at, _)| at >= seq)
    }

    /// Records a removal tombstone for `list_id` at `seq` while respecting [`MAX_REMOVED_LIST_TOMBSTONES`].
    fn record_removed(&mut self, list_id: ListId, seq: EventSeq) {
        let touched = self.next_tick();
        self.removed_at.insert(list_id, (seq, touched));
        while self.removed_at.len() > MAX_REMOVED_LIST_TOMBSTONES {
            let oldest = self.removed_at.iter().min_by_key(|(_, (_, t))| *t).map(|(&id, _)| id);
            if let Some(evict) = oldest {
                self.removed_at.remove(&evict);
            } else {
                break;
            }
        }
    }

    /// Evicts least-recently-touched metadata entries while over [`MAX_CACHED_LISTS`].
    fn enforce_list_cap(&mut self) {
        while self.lists.len() > MAX_CACHED_LISTS {
            let oldest = self.lists.iter().min_by_key(|(_, entry)| entry.touched).map(|(&id, _)| id);
            if let Some(evict) = oldest {
                self.lists.remove(&evict);
                self.bodies.remove(&evict);
            } else {
                break;
            }
        }
    }

    /// Evicts least-recently-touched open list bodies while over [`MAX_OPEN_LIST_BODIES`].
    fn enforce_body_cap(&mut self) {
        while self.bodies.len() > MAX_OPEN_LIST_BODIES {
            let oldest = self.bodies.iter().min_by_key(|(_, body)| body.touched).map(|(&id, _)| id);
            if let Some(evict) = oldest {
                self.bodies.remove(&evict);
            } else {
                break;
            }
        }
    }

    /// Applies [`Event::ListUpdated`](rivet_core::Event::ListUpdated) at `seq`.
    pub(crate) fn on_list_updated(&mut self, seq: EventSeq, list: WorkList) {
        if self.removed_at.get(&list.id).is_some_and(|&(at, _)| at > seq) {
            return;
        }
        self.removed_at.remove(&list.id);
        let touched = self.next_tick();
        if let Some(existing) = self.lists.get_mut(&list.id) {
            if seq >= existing.seq {
                existing.list = list;
                existing.seq = seq;
                existing.touched = touched;
            }
            return;
        }
        self.lists.insert(list.id, CachedList { list, access: None, seq, touched });
        self.enforce_list_cap();
    }

    /// Applies [`Event::ListRemoved`](rivet_core::Event::ListRemoved) at `seq`, dropping metadata,
    /// schema, views, items and comments immediately.
    pub(crate) fn on_list_removed(&mut self, seq: EventSeq, list: ListId) {
        self.lists.remove(&list);
        self.bodies.remove(&list);
        self.record_removed(list, seq);
    }

    /// Applies [`Event::ListFieldsUpdated`](rivet_core::Event::ListFieldsUpdated) at `seq`,
    /// pruning deleted fields and deleted choice options from any cached items in memory.
    pub(crate) fn on_fields_updated(&mut self, seq: EventSeq, list: ListId, fields: Vec<Field>) {
        if self.is_removed_since(list, seq) {
            return;
        }
        let touched = self.next_tick();
        let Some(body) = self.bodies.get_mut(&list) else {
            return;
        };
        if seq < body.fields_seq {
            return;
        }
        // Build valid field and option lookup sets to reconcile cached item values cleanly.
        let valid_fields: HashSet<FieldId> = fields.iter().map(|f| f.id).collect();
        let valid_options: HashMap<FieldId, HashSet<OptionId>> =
            fields.iter().map(|f| (f.id, f.options.iter().map(|o| o.id).collect())).collect();
        for cached in body.items.values_mut() {
            cached.item.values.retain(|field_id, value| {
                if !valid_fields.contains(field_id) {
                    return false;
                }
                match value {
                    FieldValue::SingleChoice(opt) => valid_options.get(field_id).is_some_and(|set| set.contains(opt)),
                    FieldValue::MultiChoice(opts) => {
                        if let Some(set) = valid_options.get(field_id) {
                            opts.retain(|opt| set.contains(opt));
                            !opts.is_empty()
                        } else {
                            false
                        }
                    }
                    _ => true,
                }
            });
        }
        body.fields = fields;
        body.fields_seq = seq;
        body.touched = touched;
    }

    /// Applies [`Event::ListViewsUpdated`](rivet_core::Event::ListViewsUpdated) at `seq`.
    pub(crate) fn on_views_updated(&mut self, seq: EventSeq, list: ListId, views: Vec<ListView>) {
        if self.is_removed_since(list, seq) {
            return;
        }
        let touched = self.next_tick();
        let Some(body) = self.bodies.get_mut(&list) else {
            return;
        };
        if seq < body.views_seq {
            return;
        }
        body.views = views;
        body.views_seq = seq;
        body.touched = touched;
    }

    /// Applies [`Event::ListItemUpdated`](rivet_core::Event::ListItemUpdated) at `seq`.
    pub(crate) fn on_item_updated(&mut self, seq: EventSeq, item: ListItem) {
        if self.is_removed_since(item.list, seq) {
            return;
        }
        let touched = self.next_tick();
        let Some(body) = self.bodies.get_mut(&item.list) else {
            return;
        };
        if body.item_removed_at.get(&item.id).is_some_and(|&(at, _)| at >= seq) {
            return;
        }
        if body.items.get(&item.id).is_some_and(|existing| existing.seq > seq) {
            return;
        }
        body.touched = touched;
        body.items.insert(item.id, CachedItem { item, seq, touched });
        enforce_item_cap(body);
    }

    /// Applies [`Event::ListItemDeleted`](rivet_core::Event::ListItemDeleted) at `seq`, dropping
    /// the item, its cached subitems and its cached comments.
    pub(crate) fn on_item_deleted(&mut self, seq: EventSeq, list: ListId, item: ListItemId) {
        let touched = self.next_tick();
        let Some(body) = self.bodies.get_mut(&list) else {
            return;
        };
        body.touched = touched;
        body.items.remove(&item);
        body.comments.remove(&item);
        let subitems: Vec<ListItemId> =
            body.items.iter().filter(|(_, cached)| cached.item.parent == Some(item)).map(|(&id, _)| id).collect();
        for sub in subitems {
            body.items.remove(&sub);
            body.comments.remove(&sub);
        }
        body.item_removed_at.insert(item, (seq, touched));
        while body.item_removed_at.len() > MAX_CACHED_ITEMS_PER_LIST {
            let oldest = body.item_removed_at.iter().min_by_key(|(_, (_, t))| *t).map(|(&id, _)| id);
            if let Some(evict) = oldest {
                body.item_removed_at.remove(&evict);
            } else {
                break;
            }
        }
    }

    /// Applies [`Event::ListCommentAdded`](rivet_core::Event::ListCommentAdded) at `seq`.
    pub(crate) fn on_comment_added(&mut self, seq: EventSeq, comment: ListComment) {
        if self.is_removed_since(comment.list, seq) {
            return;
        }
        let touched = self.next_tick();
        let Some(body) = self.bodies.get_mut(&comment.list) else {
            return;
        };
        if body.item_removed_at.get(&comment.item).is_some_and(|&(at, _)| at >= seq) {
            return;
        }
        body.touched = touched;
        let mut inserted_new = true;
        if let Some(thread) = body.comments.get_mut(&comment.item) {
            if thread.removed_at.get(&comment.id).is_some_and(|&at| at >= seq) {
                return;
            }
            thread.touched = touched;
            if let Some(existing) = thread.comments.iter_mut().find(|c| c.id == comment.id) {
                *existing = comment.clone();
                inserted_new = false;
            } else {
                thread.comments.push(comment.clone());
                thread.comments.sort_by_key(|c| (c.seq, c.id));
                trim_comments(&mut thread.comments);
            }
        }
        if inserted_new
            && let Some(cached) = body.items.get_mut(&comment.item)
            && seq > cached.seq
        {
            cached.item.comment_count = cached.item.comment_count.saturating_add(1);
            cached.seq = seq;
            cached.touched = touched;
        }
    }

    /// Applies [`Event::ListCommentUpdated`](rivet_core::Event::ListCommentUpdated) at `seq`.
    pub(crate) fn on_comment_updated(&mut self, seq: EventSeq, comment: ListComment) {
        if self.is_removed_since(comment.list, seq) {
            return;
        }
        let touched = self.next_tick();
        let Some(body) = self.bodies.get_mut(&comment.list) else {
            return;
        };
        if let Some(thread) = body.comments.get_mut(&comment.item)
            && let Some(existing) = thread.comments.iter_mut().find(|c| c.id == comment.id)
        {
            *existing = comment;
            thread.touched = touched;
            body.touched = touched;
        }
    }

    /// Applies [`Event::ListCommentDeleted`](rivet_core::Event::ListCommentDeleted) at `seq`.
    pub(crate) fn on_comment_deleted(&mut self, seq: EventSeq, list: ListId, item: ListItemId, comment: ListCommentId) {
        let touched = self.next_tick();
        let Some(body) = self.bodies.get_mut(&list) else {
            return;
        };
        body.touched = touched;
        if let Some(thread) = body.comments.get_mut(&item) {
            thread.comments.retain(|c| c.id != comment);
            thread.removed_at.insert(comment, seq);
            while thread.removed_at.len() > MAX_CACHED_COMMENTS_PER_ITEM {
                if let Some(&oldest_id) = thread.removed_at.iter().min_by_key(|(_, s)| *s).map(|(id, _)| id) {
                    thread.removed_at.remove(&oldest_id);
                } else {
                    break;
                }
            }
            thread.touched = touched;
        }
        if let Some(cached) = body.items.get_mut(&item)
            && seq > cached.seq
        {
            cached.item.comment_count = cached.item.comment_count.saturating_sub(1);
            cached.seq = seq;
            cached.touched = touched;
        }
    }

    /// Drops every cached list owned by `channel` when the reader loses access to `channel`.
    pub(crate) fn on_channel_lost(&mut self, seq: EventSeq, channel: ChannelId) -> bool {
        let dropped: Vec<ListId> = self.lists.iter().filter(|(_, entry)| entry.list.channel == Some(channel)).map(|(&id, _)| id).collect();
        for id in &dropped {
            self.on_list_removed(seq, *id);
        }
        !dropped.is_empty()
    }

    /// Drops cached channel-owned lists whose channel is not in `joined_channels` when downgraded
    /// to a guest.
    pub(crate) fn on_became_guest(&mut self, seq: EventSeq, joined_channels: &HashSet<ChannelId>) -> bool {
        let dropped: Vec<ListId> = self
            .lists
            .iter()
            .filter(|(_, entry)| entry.list.channel.is_some_and(|ch| !joined_channels.contains(&ch)))
            .map(|(&id, _)| id)
            .collect();
        for id in &dropped {
            self.on_list_removed(seq, *id);
        }
        !dropped.is_empty()
    }

    /// Merges one `lists.list` page taken at `seq`, skipping entries superseded by newer events or
    /// removal tombstones.
    pub(crate) fn apply_lists_snapshot(&mut self, summaries: Vec<ListSummary>, seq: EventSeq) {
        for summary in summaries {
            let id = summary.list.id;
            if self.is_removed_since(id, seq) {
                continue;
            }
            let touched = self.next_tick();
            match self.lists.get_mut(&id) {
                Some(existing) if existing.seq > seq => {
                    existing.access = Some(summary.access);
                    existing.touched = touched;
                }
                Some(existing) => {
                    existing.list = summary.list;
                    existing.access = Some(summary.access);
                    existing.seq = seq;
                    existing.touched = touched;
                }
                None => {
                    self.lists.insert(id, CachedList { list: summary.list, access: Some(summary.access), seq, touched });
                }
            }
        }
        self.enforce_list_cap();
    }

    /// Loads or refreshes one list's metadata, fields and saved views from `lists.get`,
    /// `lists.create` or `lists.duplicate`.
    pub(crate) fn apply_list_detail(&mut self, detail: ListDetail) {
        let id = detail.list.id;
        let seq = detail.seq;
        if self.is_removed_since(id, seq) {
            return;
        }
        let touched = self.next_tick();
        match self.lists.get_mut(&id) {
            Some(existing) if existing.seq > seq => {
                existing.access = Some(detail.access);
                existing.touched = touched;
            }
            Some(existing) => {
                existing.list = detail.list;
                existing.access = Some(detail.access);
                existing.seq = seq;
                existing.touched = touched;
            }
            None => {
                self.lists.insert(id, CachedList { list: detail.list, access: Some(detail.access), seq, touched });
            }
        }
        self.enforce_list_cap();

        match self.bodies.get_mut(&id) {
            Some(body) => {
                if seq >= body.fields_seq {
                    body.fields = detail.fields;
                    body.fields_seq = seq;
                }
                if seq >= body.views_seq {
                    body.views = detail.views;
                    body.views_seq = seq;
                }
                body.touched = touched;
            }
            None => {
                self.bodies.insert(
                    id,
                    ListBody {
                        fields: detail.fields,
                        views: detail.views,
                        fields_seq: seq,
                        views_seq: seq,
                        items: HashMap::new(),
                        item_removed_at: HashMap::new(),
                        comments: HashMap::new(),
                        touched,
                    },
                );
                self.enforce_body_cap();
            }
        }
    }

    /// Merges one page of items from `lists.listItems` taken at `seq` into `list`'s bounded body.
    pub(crate) fn apply_list_items_page(&mut self, list: ListId, items: Vec<ListItem>, seq: EventSeq) {
        if self.is_removed_since(list, seq) {
            return;
        }
        let touched = self.next_tick();
        let body = self.bodies.entry(list).or_insert_with(|| ListBody {
            fields: Vec::new(),
            views: Vec::new(),
            fields_seq: EventSeq::ZERO,
            views_seq: EventSeq::ZERO,
            items: HashMap::new(),
            item_removed_at: HashMap::new(),
            comments: HashMap::new(),
            touched,
        });
        body.touched = touched;
        for item in items {
            if body.item_removed_at.get(&item.id).is_some_and(|&(at, _)| at >= seq) {
                continue;
            }
            if body.items.get(&item.id).is_some_and(|existing| existing.seq > seq) {
                continue;
            }
            body.items.insert(item.id, CachedItem { item, seq, touched });
        }
        enforce_item_cap(body);
        self.enforce_body_cap();
    }

    /// Merges one page of comments from `lists.listComments` taken at `seq` into `(list, item)`'s
    /// bounded comment cache.
    pub(crate) fn apply_list_comments_page(&mut self, list: ListId, item: ListItemId, comments: Vec<ListComment>, seq: EventSeq) {
        if self.is_removed_since(list, seq) {
            return;
        }
        let touched = self.next_tick();
        let body = self.bodies.entry(list).or_insert_with(|| ListBody {
            fields: Vec::new(),
            views: Vec::new(),
            fields_seq: EventSeq::ZERO,
            views_seq: EventSeq::ZERO,
            items: HashMap::new(),
            item_removed_at: HashMap::new(),
            comments: HashMap::new(),
            touched,
        });
        if body.item_removed_at.get(&item).is_some_and(|&(at, _)| at >= seq) {
            return;
        }
        body.touched = touched;
        let thread =
            body.comments.entry(item).or_insert_with(|| CachedComments { comments: Vec::new(), removed_at: HashMap::new(), touched });
        thread.touched = touched;
        for comment in comments {
            if thread.removed_at.get(&comment.id).is_some_and(|&at| at >= seq) {
                continue;
            }
            if let Some(existing) = thread.comments.iter_mut().find(|c| c.id == comment.id) {
                if comment.edited_at >= existing.edited_at {
                    *existing = comment;
                }
            } else {
                thread.comments.push(comment);
            }
        }
        thread.comments.sort_by_key(|c| (c.seq, c.id));
        trim_comments(&mut thread.comments);

        while body.comments.len() > MAX_COMMENT_THREADS_PER_LIST {
            let oldest = body.comments.iter().min_by_key(|(_, c)| c.touched).map(|(&id, _)| id);
            if let Some(evict) = oldest {
                body.comments.remove(&evict);
            } else {
                break;
            }
        }
        self.enforce_body_cap();
    }

    /// Returns every cached [`WorkList`] sorted newest first (`created_at desc, id desc`).
    pub(crate) fn lists(&self) -> Vec<&WorkList> {
        let mut out: Vec<&WorkList> = self.lists.values().map(|c| &c.list).collect();
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| b.id.cmp(&a.id)));
        out
    }

    /// Looks up one cached [`WorkList`] by ID.
    pub(crate) fn list(&self, id: ListId) -> Option<&WorkList> {
        self.lists.get(&id).map(|c| &c.list)
    }

    /// Looks up the caller's last-known [`ListAccess`] for `id`, if loaded.
    pub(crate) fn access(&self, id: ListId) -> Option<ListAccess> {
        self.lists.get(&id).and_then(|c| c.access)
    }

    /// Returns the cached fields for `id` when its body is loaded.
    pub(crate) fn fields(&self, id: ListId) -> Option<&[Field]> {
        self.bodies.get(&id).map(|b| b.fields.as_slice())
    }

    /// Returns the cached views for `id` when its body is loaded.
    pub(crate) fn views(&self, id: ListId) -> Option<&[ListView]> {
        self.bodies.get(&id).map(|b| b.views.as_slice())
    }

    /// Returns cached items for `id` sorted in manual ASCII rank order (`position asc, id asc`).
    pub(crate) fn items(&self, id: ListId) -> Vec<&ListItem> {
        let Some(body) = self.bodies.get(&id) else {
            return Vec::new();
        };
        let mut out: Vec<&ListItem> = body.items.values().map(|c| &c.item).collect();
        out.sort_by(|a, b| a.position.cmp(&b.position).then_with(|| a.id.cmp(&b.id)));
        out
    }

    /// Looks up one cached [`ListItem`] in `list`.
    pub(crate) fn item(&self, list: ListId, item: ListItemId) -> Option<&ListItem> {
        self.bodies.get(&list)?.items.get(&item).map(|c| &c.item)
    }

    /// Returns cached comments for `(list, item)` oldest first when loaded.
    pub(crate) fn comments(&self, list: ListId, item: ListItemId) -> Option<&[ListComment]> {
        self.bodies.get(&list)?.comments.get(&item).map(|t| t.comments.as_slice())
    }

    /// Number of cached list metadata records currently in memory.
    pub(crate) fn cached_list_count(&self) -> usize {
        self.lists.len()
    }

    /// Number of open list bodies currently in memory.
    pub(crate) fn loaded_body_count(&self) -> usize {
        self.bodies.len()
    }
}

/// Evicts least-recently-touched items inside `body` while over [`MAX_CACHED_ITEMS_PER_LIST`].
fn enforce_item_cap(body: &mut ListBody) {
    while body.items.len() > MAX_CACHED_ITEMS_PER_LIST {
        let oldest = body.items.iter().min_by_key(|(_, c)| c.touched).map(|(&id, _)| id);
        if let Some(evict) = oldest {
            body.items.remove(&evict);
            body.comments.remove(&evict);
        } else {
            break;
        }
    }
}

/// Trims `comments` from the front when it exceeds [`MAX_CACHED_COMMENTS_PER_ITEM`], keeping the newest tail.
fn trim_comments(comments: &mut Vec<ListComment>) {
    if comments.len() > MAX_CACHED_COMMENTS_PER_ITEM {
        let excess = comments.len() - MAX_CACHED_COMMENTS_PER_ITEM;
        comments.drain(..excess);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use jiff::Timestamp;
    use rivet_core::lists::{
        ChoiceOption, Field, FieldKind, FieldValue, ListAccess, ListComment, ListDetail, ListItem, ListSummary, ListView, OptionColor,
        ViewKind, WorkList,
    };
    use rivet_core::{ChannelId, Event, EventSeq, FieldId, ListCommentId, ListId, ListItemId, ListViewId, MemberId, OptionId, samples};

    use super::*;
    use crate::Store;

    /// Builds a sample [`WorkList`] at `epoch_secs` optionally attached to `channel`.
    fn sample_list(id: ListId, owner: MemberId, channel: Option<ChannelId>, epoch_secs: i64) -> WorkList {
        let ts = Timestamp::from_second(epoch_secs).unwrap();
        WorkList {
            id,
            name: "Tracker".into(),
            emoji: Some("clipboard".into()),
            description: String::new(),
            owner,
            channel,
            archived: false,
            created_at: ts,
            updated_at: ts,
        }
    }

    /// Builds a sample [`ListItem`] with the given `position` and `values`.
    fn sample_item(list: ListId, id: ListItemId, parent: Option<ListItemId>, owner: MemberId, position: &str) -> ListItem {
        ListItem {
            id,
            list,
            parent,
            title: "Task".into(),
            position: position.into(),
            completed: false,
            completed_at: None,
            completed_by: None,
            values: BTreeMap::new(),
            subitem_count: 0,
            comment_count: 0,
            created_by: owner,
            created_at: Timestamp::UNIX_EPOCH,
            updated_at: Timestamp::UNIX_EPOCH,
        }
    }

    /// Confirms list events apply cleanly in [`Store`] and deleting fields or options strips
    /// orphaned values from cached items.
    #[test]
    fn list_events_update_store_and_prune_deleted_schema_values() {
        let boot = samples::boot();
        let me = boot.me;
        let general = samples::channel().id;
        let mut store = Store::new(boot).unwrap();

        let list_id = ListId::new();
        let list = sample_list(list_id, me, Some(general), 100);
        let applied = store.apply(EventSeq(2), Event::ListUpdated { list: list.clone() });
        assert!(applied.applied);
        assert_eq!(applied.list, Some(list_id));
        assert_eq!(store.list(list_id), Some(&list));

        let opt_a = OptionId::new();
        let opt_b = OptionId::new();
        let field_status = Field {
            id: FieldId::new(),
            list: list_id,
            name: "Status".into(),
            kind: FieldKind::SingleChoice,
            allow_multiple: false,
            position: 0,
            options: vec![
                ChoiceOption { id: opt_a, name: "Open".into(), color: OptionColor::Blue, position: 0 },
                ChoiceOption { id: opt_b, name: "Done".into(), color: OptionColor::Green, position: 1 },
            ],
        };
        let field_notes = Field {
            id: FieldId::new(),
            list: list_id,
            name: "Notes".into(),
            kind: FieldKind::Text,
            allow_multiple: false,
            position: 1,
            options: Vec::new(),
        };
        let view = ListView {
            id: ListViewId::new(),
            list: list_id,
            name: "Board".into(),
            kind: ViewKind::Board,
            group_by: Some(field_status.id),
            filters: Vec::new(),
            sort: None,
            visible_fields: vec![field_status.id, field_notes.id],
            position: 0,
            created_by: me,
            created_at: Timestamp::UNIX_EPOCH,
            updated_at: Timestamp::UNIX_EPOCH,
        };
        store.apply_list_detail(ListDetail {
            list: list.clone(),
            access: ListAccess::Manage,
            fields: vec![field_status.clone(), field_notes.clone()],
            views: vec![view.clone()],
            seq: EventSeq(2),
        });

        let item_id = ListItemId::new();
        let mut item = sample_item(list_id, item_id, None, me, "V");
        item.values.insert(field_status.id, FieldValue::SingleChoice(opt_a));
        item.values.insert(field_notes.id, FieldValue::Text("hello".into()));
        assert_eq!(store.apply(EventSeq(3), Event::ListItemUpdated { item }).list, Some(list_id));
        assert_eq!(store.list_items(list_id).len(), 1);

        // Removing option `opt_a` and `field_notes` clears both from the cached item in memory.
        let mut status_without_a = field_status.clone();
        status_without_a.options.retain(|o| o.id != opt_a);
        store.apply(EventSeq(4), Event::ListFieldsUpdated { list: list_id, fields: vec![status_without_a] });
        let cached = store.list_item(list_id, item_id).unwrap();
        assert!(cached.values.is_empty());

        // Comment events update cached comments and item comment count.
        let comment = ListComment {
            id: ListCommentId::new(),
            list: list_id,
            item: item_id,
            author: me,
            seq: EventSeq(5),
            text: "First!".into(),
            created_at: Timestamp::UNIX_EPOCH,
            edited_at: None,
        };
        store.apply_list_comments_page(list_id, item_id, Vec::new(), EventSeq(4));
        store.apply(EventSeq(5), Event::ListCommentAdded { comment: comment.clone() });
        assert_eq!(store.list_comments(list_id, item_id).unwrap().len(), 1);
        assert_eq!(store.list_item(list_id, item_id).unwrap().comment_count, 1);

        let mut edited = comment.clone();
        edited.text = "Edited".into();
        edited.edited_at = Some(Timestamp::from_second(10).unwrap());
        store.apply(EventSeq(6), Event::ListCommentUpdated { comment: edited });
        assert_eq!(store.list_comments(list_id, item_id).unwrap()[0].text, "Edited");

        store.apply(EventSeq(7), Event::ListCommentDeleted { list: list_id, item: item_id, comment: comment.id });
        assert!(store.list_comments(list_id, item_id).unwrap().is_empty());
        assert_eq!(store.list_item(list_id, item_id).unwrap().comment_count, 0);

        // Removing the list drops all state and blocks stale snapshots from reviving it.
        store.apply(EventSeq(8), Event::ListRemoved { list: list_id });
        assert!(store.list(list_id).is_none());
        assert!(store.list_fields(list_id).is_none());
        assert!(store.list_items(list_id).is_empty());

        store.apply_lists_snapshot(vec![ListSummary { list: list.clone(), access: ListAccess::Manage }], EventSeq(7));
        assert!(store.list(list_id).is_none(), "stale snapshot must not revive removed list");

        // Re-granting access at a newer seq restores the list.
        store.apply(EventSeq(9), Event::ListUpdated { list });
        assert!(store.list(list_id).is_some());
    }

    /// Confirms [`ListStore`] bounds cached list metadata, open bodies, items and comments.
    #[test]
    fn list_store_enforces_memory_bounds() {
        let boot = samples::boot();
        let me = boot.me;
        let mut store = Store::new(boot).unwrap();

        // Exceed `MAX_CACHED_LISTS`.
        let mut seq = 10_i64;
        for i in 0..(MAX_CACHED_LISTS + 40) {
            seq += 1;
            let list = sample_list(ListId::new(), me, None, i as i64);
            store.apply(EventSeq(seq), Event::ListUpdated { list });
        }
        assert_eq!(store.cached_list_count(), MAX_CACHED_LISTS);

        // Exceed `MAX_OPEN_LIST_BODIES`.
        let mut body_ids = Vec::new();
        for i in 0..(MAX_OPEN_LIST_BODIES + 5) {
            seq += 1;
            let id = ListId::new();
            body_ids.push(id);
            let list = sample_list(id, me, None, 10_000 + i as i64);
            store.apply_list_detail(ListDetail {
                list,
                access: ListAccess::Manage,
                fields: Vec::new(),
                views: Vec::new(),
                seq: EventSeq(seq),
            });
        }
        assert_eq!(store.loaded_list_body_count(), MAX_OPEN_LIST_BODIES);
        // The oldest opened body was evicted, while the newest stays loaded.
        assert!(store.list_fields(body_ids[0]).is_none());
        assert!(store.list_fields(*body_ids.last().unwrap()).is_some());

        // Exceed `MAX_CACHED_ITEMS_PER_LIST` inside the newest open list.
        let active_list = *body_ids.last().unwrap();
        for i in 0..(MAX_CACHED_ITEMS_PER_LIST + 30) {
            seq += 1;
            let item = sample_item(active_list, ListItemId::new(), None, me, &format!("V{i:04}"));
            store.apply(EventSeq(seq), Event::ListItemUpdated { item });
        }
        assert_eq!(store.list_items(active_list).len(), MAX_CACHED_ITEMS_PER_LIST);

        // Exceed `MAX_CACHED_COMMENTS_PER_ITEM` on one item.
        let item_id = store.list_items(active_list)[0].id;
        store.apply_list_comments_page(active_list, item_id, Vec::new(), EventSeq(seq));
        for _ in 0..(MAX_CACHED_COMMENTS_PER_ITEM + 25) {
            seq += 1;
            let comment = ListComment {
                id: ListCommentId::new(),
                list: active_list,
                item: item_id,
                author: me,
                seq: EventSeq(seq),
                text: "Note".into(),
                created_at: Timestamp::UNIX_EPOCH,
                edited_at: None,
            };
            store.apply(EventSeq(seq), Event::ListCommentAdded { comment });
        }
        assert_eq!(store.list_comments(active_list, item_id).unwrap().len(), MAX_CACHED_COMMENTS_PER_ITEM);
    }

    /// Confirms losing a channel drops channel-owned lists while keeping standalone lists intact.
    #[test]
    fn losing_channel_drops_only_that_channels_lists() {
        let boot = samples::boot();
        let me = boot.me;
        let general = samples::channel().id;
        let mut store = Store::new(boot).unwrap();

        let channel_list = ListId::new();
        let standalone_list = ListId::new();
        store.apply(EventSeq(2), Event::ListUpdated { list: sample_list(channel_list, me, Some(general), 1) });
        store.apply(EventSeq(3), Event::ListUpdated { list: sample_list(standalone_list, me, None, 2) });

        store.apply(EventSeq(4), Event::ChannelDeleted { channel: general });
        assert!(store.list(channel_list).is_none());
        assert!(store.list(standalone_list).is_some());
    }
}
