//! Pure in-memory state for the member's personal activity feed and unread activity badge.
//!
//! Performs no IO and never reads a clock. Reconciles `workspaces.boot`, live gateway events,
//! `activity.list` pages, and `activity.markRead` answers without letting stale responses undo
//! newer events or revive items from channels the member can no longer read.

use std::collections::{HashMap, HashSet};

use rivet_core::activity::{ActivityItem, ActivityItemRef, ActivityKind, ListOutput, MAX_EXCERPT_CHARS, MAX_UNREAD_COUNT, MarkReadOutput};
use rivet_core::channel::{Channel, ChannelEntry};
use rivet_core::event::Mentions;
use rivet_core::message::{Message, MessageKind};
use rivet_core::{ChannelId, EventSeq, MemberId, MessageId};

/// Pure in-memory state for a member's activity feed, read position, and unread count.
#[derive(Clone, Debug)]
pub(crate) struct ActivityStore {
    /// Highest workspace event sequence up to which all activity is marked read.
    last_read: EventSeq,
    /// Total unread activity items across readable channels.
    unread_activity: i64,
    /// Highest event sequence at which an authoritative server total set `unread_activity`.
    unread_at: EventSeq,
    /// Highest event sequence at which any event mutated `unread_activity` or revoked channel access.
    last_unread_change: EventSeq,
    /// Individual items marked read ahead of `last_read`, keyed by item ref with the seq at which
    /// they were read (pruned as `last_read` catches up).
    read_items: HashMap<ActivityItemRef, EventSeq>,
    /// Unread messages counted locally from live `Event::MessagePosted` (mentions and followed
    /// thread replies) since the last authoritative server total, so deletes and channel losses
    /// can adjust `unread_activity` accurately without server fan-out.
    live_unread: HashMap<MessageId, (ChannelId, EventSeq)>,
    /// Event sequences at which channels became unreadable, blocking stale `activity.list` pages
    /// from reviving their items.
    lost_channels: HashMap<ChannelId, EventSeq>,
    /// Cached activity items hydrated from `activity.list`, keyed by `(kind, message)`.
    items: HashMap<ActivityItemRef, ActivityItem>,
}

impl ActivityStore {
    /// Initializes activity state from `workspaces.boot`.
    #[must_use]
    pub(crate) fn new(last_read: EventSeq, unread_activity: i64, seq: EventSeq) -> Self {
        Self {
            last_read,
            unread_activity: unread_activity.max(0),
            unread_at: seq,
            last_unread_change: seq,
            read_items: HashMap::new(),
            live_unread: HashMap::new(),
            lost_channels: HashMap::new(),
            items: HashMap::new(),
        }
    }

    /// Position up to which all activity is marked read.
    #[must_use]
    pub(crate) fn last_read(&self) -> EventSeq {
        self.last_read
    }

    /// Total unread activity items across readable channels.
    #[must_use]
    pub(crate) fn unread_activity(&self) -> i64 {
        self.unread_activity
    }

    /// Returns whether the item identified by `(item_ref, item_seq)` is currently unread.
    #[must_use]
    pub(crate) fn is_item_unread(&self, item_ref: ActivityItemRef, item_seq: EventSeq) -> bool {
        if item_seq <= self.last_read {
            return false;
        }
        // An individual read recorded at or after `item_seq` marks this item read; a reaction item
        // bumped to a newer `item_seq` becomes unread again.
        self.read_items.get(&item_ref).is_none_or(|&read_seq| read_seq < item_seq)
    }

    /// Returns all cached activity items ordered newest first by `(seq, kind, message)`.
    #[must_use]
    pub(crate) fn items(&self) -> Vec<&ActivityItem> {
        let mut list: Vec<&ActivityItem> = self.items.values().collect();
        list.sort_by(|a, b| b.seq.cmp(&a.seq).then_with(|| b.kind.as_str().cmp(a.kind.as_str())).then_with(|| b.message.cmp(&a.message)));
        list
    }

    /// Applies an authoritative `Event::ActivityUpdated` for the current member.
    ///
    /// Returns `(changed, needs_reload)`. `needs_reload` is `true` when the event reflects an
    /// activity content change (such as a reaction, invite, edit, delete, or unjoined mention)
    /// rather than only advancing the read state.
    pub(crate) fn on_activity_updated(
        &mut self,
        seq: EventSeq,
        last_read: EventSeq,
        unread_activity: i64,
        read_item: Option<ActivityItemRef>,
    ) -> (bool, bool) {
        let prev_last_read = self.last_read;
        let prev_unread = self.unread_activity;
        let mut changed = false;

        if last_read > self.last_read {
            self.last_read = last_read;
            self.prune_covered();
            changed = true;
        }

        if let Some(item_ref) = read_item {
            if seq > self.last_read {
                let prev = self.read_items.get(&item_ref).copied();
                let next = prev.map_or(seq, |s| s.max(seq));
                if prev != Some(next) {
                    self.read_items.insert(item_ref, next);
                    changed = true;
                }
            }
            if self.live_unread.get(&item_ref.message).is_some_and(|&(_, msg_seq)| msg_seq <= seq) {
                self.live_unread.remove(&item_ref.message);
            }
        }

        if seq > self.unread_at {
            let next_unread = unread_activity.max(0);
            if next_unread != self.unread_activity {
                self.unread_activity = next_unread;
                changed = true;
            }
            self.unread_at = seq;
            self.last_unread_change = self.last_unread_change.max(seq);
            // The server total supersedes any earlier optimistic live counts at or before `seq`.
            self.live_unread.retain(|_, &mut (_, msg_seq)| msg_seq > seq);
        }

        self.sync_cached_unread();
        // Only ask an open Activity page to reload when the event was not a pure read-state update.
        let read_only = read_item.is_some() || (last_read > prev_last_read && unread_activity <= prev_unread);
        (changed || !read_only, !read_only)
    }

    /// Updates the unread count when a live `Event::MessagePosted` arrives in a joined channel.
    ///
    /// Returns `(changed, needs_reload)`.
    pub(crate) fn on_message_posted(
        &mut self,
        seq: EventSeq,
        me: MemberId,
        message: &Message,
        mentions: &Mentions,
        following_thread: bool,
    ) -> (bool, bool) {
        if message.author == me || message.kind != MessageKind::Text {
            return (false, false);
        }
        let is_mention = mentions.includes(me);
        let is_thread_reply = message.thread.is_some() && following_thread;
        if !is_mention && !is_thread_reply {
            return (false, false);
        }

        if seq > self.last_read && seq > self.unread_at && !self.live_unread.contains_key(&message.id) {
            self.live_unread.insert(message.id, (message.channel, seq));
            self.unread_activity = self.unread_activity.saturating_add(1).min(MAX_UNREAD_COUNT);
            self.last_unread_change = self.last_unread_change.max(seq);
            return (true, true);
        }
        (false, true)
    }

    /// Forgets messages that were deleted or that a retention policy purged, so that none of their
    /// text stays in the feed. Returns `true` when something changed.
    pub(crate) fn on_messages_removed(&mut self, seq: EventSeq, messages: &[MessageId]) -> bool {
        let removed: HashSet<MessageId> = messages.iter().copied().collect();
        let before = self.items.len();
        self.items.retain(|key, _| !removed.contains(&key.message));
        self.read_items.retain(|key, _| !removed.contains(&key.message));
        let mut changed = self.items.len() != before;
        for id in &removed {
            if self.live_unread.remove(id).is_some() && seq > self.unread_at {
                self.unread_activity = (self.unread_activity - 1).max(0);
                self.last_unread_change = self.last_unread_change.max(seq);
                changed = true;
            }
        }
        changed
    }

    /// Updates or removes cached items when a message is edited or soft-deleted.
    pub(crate) fn on_message_updated(&mut self, seq: EventSeq, message: &Message) -> bool {
        if message.deleted {
            return self.on_messages_removed(seq, &[message.id]);
        }

        let mut changed = false;
        let excerpt = truncate_excerpt(&message.text, MAX_EXCERPT_CHARS);
        let file_count = u16::try_from(message.files.len()).unwrap_or(u16::MAX);
        for item in self.items.values_mut() {
            if item.message == message.id
                && item.kind != ActivityKind::ChannelInvite
                && (item.excerpt != excerpt || item.file_count != file_count)
            {
                item.excerpt.clone_from(&excerpt);
                item.file_count = file_count;
                changed = true;
            }
        }
        changed
    }

    /// Refreshes channel metadata inside any cached activity items belonging to `channel`.
    pub(crate) fn on_channel_updated(&mut self, channel: &Channel) -> bool {
        let mut changed = false;
        for item in self.items.values_mut() {
            if item.channel.id == channel.id && item.channel != *channel {
                item.channel = channel.clone();
                changed = true;
            }
        }
        changed
    }

    /// Drops cached items and live unread counts from a channel the member can no longer read.
    pub(crate) fn on_channel_lost(&mut self, seq: EventSeq, channel: ChannelId) -> bool {
        self.lost_channels.insert(channel, seq);
        self.last_unread_change = self.last_unread_change.max(seq);

        let before = self.items.len();
        let mut removed_unread = 0_i64;
        self.items.retain(|_, item| {
            if item.channel.id == channel {
                if item.unread {
                    removed_unread += 1;
                }
                false
            } else {
                true
            }
        });
        let mut removed_live = 0_i64;
        self.live_unread.retain(|_, &mut (ch, _)| {
            if ch == channel {
                removed_live += 1;
                false
            } else {
                true
            }
        });
        if seq > self.unread_at {
            let delta = removed_live.max(removed_unread);
            if delta > 0 {
                self.unread_activity = (self.unread_activity - delta).max(0);
            }
        }
        self.items.len() != before || removed_live > 0
    }

    /// Drops cached activity items in channels the member is not joined to after a downgrade to guest.
    pub(crate) fn on_became_guest(&mut self, seq: EventSeq, joined: &HashMap<ChannelId, ChannelEntry>) -> bool {
        let mut unjoined: Vec<ChannelId> = self
            .items
            .values()
            .map(|item| item.channel.id)
            .chain(self.live_unread.values().map(|&(ch, _)| ch))
            .filter(|ch| !joined.contains_key(ch))
            .collect();
        unjoined.sort_unstable();
        unjoined.dedup();
        let mut changed = false;
        for ch in unjoined {
            if self.on_channel_lost(seq, ch) {
                changed = true;
            }
        }
        changed
    }

    /// Merges an `activity.list` page into the store, reconciling unread state against newer local
    /// read cursors and skipping channels lost at or after `output.seq`.
    pub(crate) fn add_page(
        &mut self,
        is_guest: bool,
        joined: &HashMap<ChannelId, ChannelEntry>,
        output: &ListOutput,
        replace: bool,
    ) -> bool {
        if output.last_read > self.last_read {
            self.last_read = output.last_read;
            self.prune_covered();
        }
        if output.seq >= self.last_unread_change && output.seq > self.unread_at {
            self.unread_activity = output.unread_activity.max(0);
            self.unread_at = output.seq;
            self.last_unread_change = self.last_unread_change.max(output.seq);
            self.live_unread.retain(|_, &mut (_, msg_seq)| msg_seq > output.seq);
        }
        if replace && output.seq >= self.unread_at {
            self.items.clear();
        }
        for incoming in &output.items {
            if is_guest && !joined.contains_key(&incoming.channel.id) {
                continue;
            }
            if self.lost_channels.get(&incoming.channel.id).is_some_and(|&lost_at| output.seq <= lost_at) {
                continue;
            }
            let item_ref = incoming.item_ref();
            let mut item = incoming.clone();
            if !item.unread && item.seq > self.last_read {
                self.read_items.insert(item_ref, item.seq);
            }
            item.unread = self.is_item_unread(item_ref, item.seq);
            self.items.insert(item_ref, item);
        }
        true
    }

    /// Applies an immediate `activity.markRead` RPC answer before its matching gateway event arrives.
    ///
    /// Ignores `output.unread_activity` when the store already knows a newer event position, never
    /// rolls back `last_read`, and records per-item reads at `output.seq` so a late answer cannot
    /// mark a newer reaction read or overwrite a newer read position.
    pub(crate) fn apply_mark_read(&mut self, item: Option<ActivityItemRef>, output: MarkReadOutput) {
        if output.last_read > self.last_read {
            self.last_read = output.last_read;
            self.prune_covered();
        }
        if let Some(item_ref) = item {
            if output.seq > self.last_read {
                self.read_items.entry(item_ref).and_modify(|s| *s = (*s).max(output.seq)).or_insert(output.seq);
            }
            if self.live_unread.get(&item_ref.message).is_some_and(|&(_, msg_seq)| msg_seq <= output.seq) {
                self.live_unread.remove(&item_ref.message);
            }
        }
        if output.seq >= self.last_unread_change && output.seq >= self.unread_at {
            self.unread_activity = output.unread_activity.clamp(0, MAX_UNREAD_COUNT);
            self.unread_at = output.seq;
            self.last_unread_change = self.last_unread_change.max(output.seq);
            self.live_unread.retain(|_, &mut (_, msg_seq)| msg_seq > output.seq);
        }
        self.sync_cached_unread();
    }

    /// Removes per-item read markers and live unread entries now covered by `self.last_read`.
    fn prune_covered(&mut self) {
        let cutoff = self.last_read;
        self.read_items.retain(|_, seq| *seq > cutoff);
        self.live_unread.retain(|_, &mut (_, seq)| seq > cutoff);
    }

    /// Recomputes each cached item's `unread` flag from `self.last_read` and `self.read_items`.
    fn sync_cached_unread(&mut self) {
        let last_read = self.last_read;
        for (item_ref, item) in &mut self.items {
            let read_individually = self.read_items.get(item_ref).is_some_and(|&read_seq| read_seq >= item.seq);
            item.unread = item.seq > last_read && !read_individually;
        }
    }
}

/// Truncates `text` to at most `max_chars` Unicode scalar values, appending `"…"` when trimmed.
fn truncate_excerpt(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let mut chars = trimmed.chars();
    let mut out = String::new();
    for _ in 0..max_chars {
        let Some(c) = chars.next() else {
            return trimmed.to_owned();
        };
        out.push(c);
    }
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    //! Unit tests for pure [`ActivityStore`] boot, live-event, mark-read, channel-loss, and
    //! reconnect semantics.

    use rivet_core::activity::{ActivityItem, ActivityItemRef, ActivityKind, ListOutput, MarkReadOutput, MentionKind};
    use rivet_core::channel::{Channel, ChannelKind};
    use rivet_core::event::Mentions;
    use rivet_core::{ChannelId, EventSeq, MemberId, MessageId, samples};

    use super::*;

    /// Builds a sample mention [`ActivityItem`] at `seq` in `channel`.
    fn sample_item(channel: Channel, message: MessageId, seq: EventSeq, unread: bool) -> ActivityItem {
        ActivityItem {
            kind: ActivityKind::Mention,
            seq,
            channel,
            message,
            thread: None,
            actor: MemberId::new(),
            created_at: jiff::Timestamp::UNIX_EPOCH,
            excerpt: "check this out".into(),
            unread,
            mention: Some(MentionKind::Direct),
            reactions: Vec::new(),
            file_count: 0,
        }
    }

    /// Verifies boot counts, live mention increments, deletion decrements, and read syncing.
    #[test]
    fn boot_live_events_mark_read_and_deletes_stay_exact() {
        let me = MemberId::new();
        let other = MemberId::new();
        let ch = samples::channel();
        let joined = HashMap::from([(ch.id, samples::channel_entry(ch.clone()))]);

        let mut store = ActivityStore::new(EventSeq(5), 2, EventSeq(10));
        assert_eq!(store.unread_activity(), 2);
        assert_eq!(store.last_read(), EventSeq(5));

        // Live mention from `other` increments unread count.
        let mut msg = samples::message("hey");
        msg.id = MessageId::new();
        msg.channel = ch.id;
        msg.author = other;
        msg.seq = EventSeq(11);
        let mentions = Mentions { members: vec![me], groups: Vec::new(), everyone: false };
        let (changed, reload) = store.on_message_posted(EventSeq(11), me, &msg, &mentions, false);
        assert!(changed && reload);
        assert_eq!(store.unread_activity(), 3);

        // Deleting that message decrements unread count back to 2.
        msg.deleted = true;
        msg.text.clear();
        assert!(store.on_message_updated(EventSeq(12), &msg));
        assert_eq!(store.unread_activity(), 2);

        // Loading a page hydrates items and keeps read state consistent.
        let m1 = MessageId::new();
        let m2 = MessageId::new();
        let page = ListOutput {
            items: vec![sample_item(ch.clone(), m2, EventSeq(9), true), sample_item(ch.clone(), m1, EventSeq(7), true)],
            next: None,
            last_read: EventSeq(5),
            unread_activity: 2,
            seq: EventSeq(12),
        };
        assert!(store.add_page(false, &joined, &page, true));
        assert_eq!(store.items().len(), 2);

        // Marking one item read clears only that item and updates count.
        let m1_ref = ActivityItemRef { kind: ActivityKind::Mention, message: m1 };
        store.apply_mark_read(Some(m1_ref), MarkReadOutput { last_read: EventSeq(5), unread_activity: 1, seq: EventSeq(13) });
        assert_eq!(store.unread_activity(), 1);
        assert!(!store.is_item_unread(m1_ref, EventSeq(7)));
        assert!(store.is_item_unread(ActivityItemRef { kind: ActivityKind::Mention, message: m2 }, EventSeq(9)));

        // Global read event from another device clears remaining unread items.
        let (changed, reload) = store.on_activity_updated(EventSeq(15), EventSeq(14), 0, None);
        assert!(changed);
        assert!(!reload);
        assert_eq!(store.unread_activity(), 0);
        assert_eq!(store.last_read(), EventSeq(14));
        assert!(store.items().iter().all(|item| !item.unread));
    }

    /// Verifies that purged messages leave the feed with their excerpts and their unread counts.
    #[test]
    fn purged_messages_leave_the_feed_and_the_unread_count() {
        let me = MemberId::new();
        let ch = samples::channel();
        let joined = HashMap::from([(ch.id, samples::channel_entry(ch.clone()))]);
        let mut store = ActivityStore::new(EventSeq(0), 0, EventSeq(10));

        let mut live = samples::message("hey");
        live.id = MessageId::new();
        live.channel = ch.id;
        live.author = MemberId::new();
        live.seq = EventSeq(11);
        let mentions = Mentions { members: vec![me], groups: Vec::new(), everyone: false };
        store.on_message_posted(EventSeq(11), me, &live, &mentions, false);
        let kept = MessageId::new();
        let page = ListOutput {
            items: vec![sample_item(ch.clone(), live.id, EventSeq(11), true), sample_item(ch, kept, EventSeq(7), false)],
            next: None,
            last_read: EventSeq(0),
            unread_activity: 1,
            seq: EventSeq(10),
        };
        store.add_page(false, &joined, &page, true);

        assert!(store.on_messages_removed(EventSeq(12), &[live.id]));
        assert_eq!(store.unread_activity(), 0);
        assert_eq!(store.items().iter().map(|item| item.message).collect::<Vec<_>>(), [kept]);
        assert!(!store.on_messages_removed(EventSeq(13), &[live.id]));
    }

    /// Verifies leaving a private channel drops its cached items and blocks stale pages from
    /// reviving them.
    #[test]
    fn lost_channel_drops_items_and_blocks_stale_page_revival() {
        let mut private = samples::channel();
        private.id = ChannelId::new();
        private.kind = ChannelKind::Private;
        private.name = "secret".into();
        let joined = HashMap::from([(private.id, samples::channel_entry(private.clone()))]);

        let mut store = ActivityStore::new(EventSeq::ZERO, 1, EventSeq(10));
        let item = sample_item(private.clone(), MessageId::new(), EventSeq(8), true);
        let stale_page = ListOutput { items: vec![item], next: None, last_read: EventSeq::ZERO, unread_activity: 1, seq: EventSeq(10) };
        assert!(store.add_page(false, &joined, &stale_page, true));
        assert_eq!(store.items().len(), 1);

        // Leaving the private channel at seq 11 clears its items and unread count.
        assert!(store.on_channel_lost(EventSeq(11), private.id));
        assert!(store.items().is_empty());
        assert_eq!(store.unread_activity(), 0);

        // A late page snapshotted at seq 10 must not revive the lost channel's item.
        assert!(store.add_page(false, &HashMap::new(), &stale_page, false));
        assert!(store.items().is_empty());
        assert_eq!(store.unread_activity(), 0);
    }

    /// Verifies late `activity.markRead` HTTP answers never undo a newer `ActivityUpdated`,
    /// a live mention, a higher `last_read`, or a newer reaction on the same message.
    #[test]
    fn late_mark_read_answer_never_undoes_newer_events_or_reactions() {
        let me = MemberId::new();
        let other = MemberId::new();
        let ch = samples::channel();
        let joined = HashMap::from([(ch.id, samples::channel_entry(ch.clone()))]);

        let reacted_msg = MessageId::new();
        let reaction_ref = ActivityItemRef { kind: ActivityKind::Reaction, message: reacted_msg };
        let mut store = ActivityStore::new(EventSeq(5), 1, EventSeq(10));

        // Load a reaction item bumped to seq 15 after a fresh reaction arrived, and apply an
        // authoritative `ActivityUpdated` at seq 15 with unread = 2 and last_read = 12.
        let mut fresh_reaction = sample_item(ch.clone(), reacted_msg, EventSeq(15), true);
        fresh_reaction.kind = ActivityKind::Reaction;
        let page = ListOutput { items: vec![fresh_reaction], next: None, last_read: EventSeq(12), unread_activity: 2, seq: EventSeq(15) };
        store.add_page(false, &joined, &page, true);
        store.on_activity_updated(EventSeq(15), EventSeq(12), 2, None);

        // A late HTTP answer from seq 11 (before the fresh reaction and before last_read = 12)
        // arrives out of order: it must not lower unread_activity, roll back last_read, or mark
        // the seq-15 reaction read.
        store.apply_mark_read(Some(reaction_ref), MarkReadOutput { last_read: EventSeq(5), unread_activity: 0, seq: EventSeq(11) });
        assert_eq!(store.unread_activity(), 2);
        assert_eq!(store.last_read(), EventSeq(12));
        assert!(store.is_item_unread(reaction_ref, EventSeq(15)));

        // A live mention arrives at seq 16, raising unread_activity to 3.
        let mut msg = samples::message("ping");
        msg.id = MessageId::new();
        msg.channel = ch.id;
        msg.author = other;
        msg.seq = EventSeq(16);
        let mentions = Mentions { members: vec![me], groups: Vec::new(), everyone: false };
        let (changed, _) = store.on_message_posted(EventSeq(16), me, &msg, &mentions, false);
        assert!(changed);
        assert_eq!(store.unread_activity(), 3);

        // A late markRead HTTP answer from seq 15 (older than live mention seq 16) must NOT wipe
        // out the live mention's unread count.
        store.apply_mark_read(None, MarkReadOutput { last_read: EventSeq(14), unread_activity: 0, seq: EventSeq(15) });
        assert_eq!(store.unread_activity(), 3);
        assert_eq!(store.last_read(), EventSeq(14));
    }
}
