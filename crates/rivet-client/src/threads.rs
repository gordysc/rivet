//! Pure in-memory state for followed threads and the workspace unread-threads badge.

use std::collections::{HashMap, HashSet, VecDeque};

use rivet_core::channel::{Channel, ChannelEntry};
use rivet_core::event::Mentions;
use rivet_core::links::LinkPreview;
use rivet_core::message::{Message, ThreadSummary};
use rivet_core::thread::{FollowedThread, GetOutput, List, ListOutput, PREVIEW_REPLIES, ThreadEntry, ThreadState};
use rivet_core::{ChannelId, EventSeq, MemberId, MessageId};

use crate::store::apply_reaction;

/// How many recent thread-relevant events to buffer for replaying onto in-flight `threads.list`
/// and `threads.get` answers.
const RECENT_EVENT_LIMIT: usize = 512;

/// One thread tracked by [`ThreadStore`].
#[derive(Clone, Debug)]
struct TrackedThread {
    /// Channel holding this thread.
    channel: ChannelId,
    /// Member's subscription and read state for this thread.
    state: ThreadState,
    /// Loaded list entry (channel, root, latest replies), if fetched from `threads.list` or `threads.get`.
    entry: Option<ThreadEntry>,
    /// Highest event position at which `state` was observed.
    state_at: EventSeq,
    /// Highest event position at which `entry`'s messages were observed.
    entry_at: EventSeq,
    /// Highest event position at which `entry.channel` was observed.
    channel_at: EventSeq,
}

/// A thread-relevant gateway event buffered so [`ThreadStore::add_page`] and
/// [`ThreadStore::add_thread`] can replay events that arrived while a request was in flight.
#[derive(Clone, Debug)]
enum RecentThreadEvent {
    /// A member's thread subscription or read position changed.
    StateUpdated {
        /// Thread root message ID.
        thread: MessageId,
        /// Updated subscription and read state.
        state: ThreadState,
        /// Whether the member was joined to the thread's channel when this event arrived.
        in_channel: bool,
    },
    /// Someone posted a text or action reply in a thread.
    ReplyPosted {
        /// Confirmed reply message.
        message: Message,
        /// Mentions parsed from the reply.
        mentions: Mentions,
    },
    /// A root message or thread reply was edited, deleted, or had its summary updated.
    MessageUpdated {
        /// Updated message snapshot.
        message: Message,
    },
    /// A reaction was added to or removed from a message.
    Reaction {
        /// Channel holding the message.
        channel: ChannelId,
        /// Message reacted to.
        message: MessageId,
        /// Short emoji name.
        emoji: String,
        /// Member who reacted.
        member: MemberId,
        /// Whether the reaction is now present.
        on: bool,
    },
    /// A message's external link previews changed.
    LinkPreviewsUpdated {
        /// Channel holding the message.
        channel: ChannelId,
        /// Message whose previews changed.
        message: MessageId,
        /// New previews list.
        previews: Vec<LinkPreview>,
    },
    /// Messages were permanently removed from `channel` by retention.
    MessagesPurged {
        /// Channel holding the removed messages.
        channel: ChannelId,
        /// Removed message IDs.
        messages: Vec<MessageId>,
    },
}

/// Pure in-memory state for followed threads and the unread-threads count.
#[derive(Clone, Debug)]
pub(crate) struct ThreadStore {
    /// Total followed threads with unread replies across readable channels.
    unread_threads: i64,
    /// Highest event position at which `unread_threads` was set from an authoritative server total.
    unread_at: EventSeq,
    /// Highest event position at which any event mutated `unread_threads` or revoked channel access.
    last_unread_change: EventSeq,
    /// Known threads keyed by root message ID.
    threads: HashMap<MessageId, TrackedThread>,
    /// Latest known channel metadata and its event position, preventing late pages from rolling
    /// back channel renames, topics, purposes, or archive state.
    channels: HashMap<ChannelId, (EventSeq, Channel)>,
    /// Threads whose preview text needs an access-checked reload via `threads.get`, keyed by root
    /// message ID and storing `(channel, stale_at)`.
    stale_threads: HashMap<MessageId, (ChannelId, EventSeq)>,
    /// Cursor for the next `threads.list` page, if known.
    next_cursor: Option<String>,
    /// `true` once a subsequent page (`cursor.is_some()`) has been loaded, so a silent first-page
    /// refresh does not regress `next_cursor` back to page 1's boundary.
    paged_past_first: bool,
    /// Event position of the newest first page (or subsequent page) that set `next_cursor`.
    list_seq: EventSeq,
    /// Event positions at which channels became unreadable, blocking stale list or get answers
    /// from reviving their threads.
    lost_channels: HashMap<ChannelId, EventSeq>,
    /// Recent thread-relevant events in ascending `seq` order, for replaying onto in-flight answers.
    recent: VecDeque<(EventSeq, RecentThreadEvent)>,
    /// Highest event position at or before which `recent` may be incomplete.
    recent_floor: EventSeq,
}

impl ThreadStore {
    /// Builds thread state from `workspaces.boot`'s unread count, followed threads, and channels.
    #[must_use]
    pub(crate) fn new(unread_threads: i64, followed: &[FollowedThread], boot_channels: &[ChannelEntry], seq: EventSeq) -> Self {
        let mut threads = HashMap::with_capacity(followed.len());
        for item in followed {
            let state = ThreadState { following: true, last_read: item.last_read, unread: item.unread, has_mention: item.has_mention };
            threads.insert(
                item.thread,
                TrackedThread {
                    channel: item.channel,
                    state,
                    entry: None,
                    state_at: seq,
                    entry_at: EventSeq::ZERO,
                    channel_at: EventSeq::ZERO,
                },
            );
        }
        let channels = boot_channels.iter().map(|entry| (entry.channel.id, (seq, entry.channel.clone()))).collect();
        let mut store = Self {
            unread_threads: unread_threads.max(0),
            unread_at: seq,
            last_unread_change: seq,
            threads,
            channels,
            stale_threads: HashMap::new(),
            next_cursor: None,
            paged_past_first: false,
            list_seq: EventSeq::ZERO,
            lost_channels: HashMap::new(),
            recent: VecDeque::new(),
            recent_floor: seq,
        };
        store.unread_threads = store.unread_threads.max(store.loaded_unread_count());
        store
    }

    /// Total followed threads with unread replies across readable channels.
    #[must_use]
    pub(crate) fn unread_threads(&self) -> i64 {
        self.unread_threads
    }

    /// Exports lightweight followed-thread states for saving a workspace boot snapshot.
    #[must_use]
    pub(crate) fn snapshot(&self) -> Vec<FollowedThread> {
        let mut out: Vec<FollowedThread> = self
            .threads
            .iter()
            .filter(|(_, tracked)| tracked.state.following)
            .map(|(&thread, tracked)| FollowedThread {
                channel: tracked.channel,
                thread,
                last_read: tracked.state.last_read,
                unread: tracked.state.unread,
                has_mention: tracked.state.has_mention,
            })
            .collect();
        out.sort_by_key(|item| (item.channel, item.thread));
        out
    }

    /// Known subscription and read state for `thread`, if tracked.
    #[must_use]
    pub(crate) fn thread_state(&self, thread: MessageId) -> Option<ThreadState> {
        self.threads.get(&thread).map(|t| t.state)
    }

    /// Loaded list entry for `thread` if currently followed and still holding replies.
    #[must_use]
    pub(crate) fn followed_thread(&self, thread: MessageId) -> Option<&ThreadEntry> {
        let tracked = self.threads.get(&thread)?;
        if !tracked.state.following {
            return None;
        }
        tracked.entry.as_ref().filter(|e| e.root.replies.as_ref().is_some_and(|r| r.count > 0))
    }

    /// All loaded followed threads that still have replies, newest reply first.
    #[must_use]
    pub(crate) fn followed_threads(&self) -> Vec<&ThreadEntry> {
        let mut entries: Vec<&ThreadEntry> = self
            .threads
            .values()
            .filter(|t| t.state.following)
            .filter_map(|t| t.entry.as_ref())
            .filter(|e| e.root.replies.as_ref().is_some_and(|r| r.count > 0))
            .collect();
        entries.sort_by(|a, b| {
            let a_seq = a.root.replies.as_ref().map_or(EventSeq(i64::MIN), |r| r.last_seq);
            let b_seq = b.root.replies.as_ref().map_or(EventSeq(i64::MIN), |r| r.last_seq);
            b_seq.cmp(&a_seq).then_with(|| b.root.id.cmp(&a.root.id))
        });
        entries
    }

    /// Threads whose preview text is out of date or missing and should be reloaded with `threads.get`.
    #[must_use]
    pub(crate) fn stale_threads(&self) -> Vec<(ChannelId, MessageId)> {
        let mut list: Vec<(EventSeq, ChannelId, MessageId)> =
            self.stale_threads.iter().map(|(&thread, &(channel, seq))| (seq, channel, thread)).collect();
        list.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.2.cmp(&a.2)));
        list.into_iter().map(|(_, channel, thread)| (channel, thread)).collect()
    }

    /// Cursor for the next `threads.list` page, if more pages remain.
    #[must_use]
    pub(crate) fn next_cursor(&self) -> Option<&str> {
        self.next_cursor.as_deref()
    }

    /// Applies an authoritative `Event::ThreadUpdated` for the current member.
    ///
    /// Returns `(changed, needs_reload)`. `needs_reload` is `true` when the thread is followed in
    /// a channel the member is not joined to (so no `MessagePosted`/`MessageUpdated` arrived for
    /// it), or when the threads list is already loaded and this thread has no preview entry yet.
    pub(crate) fn on_thread_updated(
        &mut self,
        seq: EventSeq,
        channel: ChannelId,
        thread: MessageId,
        state: ThreadState,
        unread_threads: i64,
        in_channel: bool,
    ) -> (bool, bool) {
        self.record(seq, RecentThreadEvent::StateUpdated { thread, state, in_channel });
        if seq > self.unread_at {
            self.unread_threads = unread_threads.max(0);
            self.unread_at = seq;
            self.last_unread_change = self.last_unread_change.max(seq);
        }
        let has_entry = match self.threads.get_mut(&thread) {
            Some(tracked) => {
                if seq <= tracked.state_at {
                    return (false, false);
                }
                tracked.state = state;
                tracked.state_at = seq;
                if !state.following || !in_channel {
                    // Unjoined public followers do not receive channel `MessageUpdated` or
                    // `MessagesPurged` events. Drop any cached preview immediately so expired or
                    // deleted text disappears before `threads.get` finishes reloading.
                    tracked.entry = None;
                    tracked.entry_at = tracked.entry_at.max(seq);
                } else if let Some(entry) = tracked.entry.as_mut() {
                    sync_entry_state(entry, state);
                }
                tracked.entry.is_some()
            }
            None => {
                let entry_at = if in_channel { EventSeq::ZERO } else { seq };
                self.threads
                    .insert(thread, TrackedThread { channel, state, entry: None, state_at: seq, entry_at, channel_at: EventSeq::ZERO });
                false
            }
        };

        let mut needs_reload = false;
        if !state.following {
            self.stale_threads.remove(&thread);
        } else if !in_channel || (self.list_seq > EventSeq::ZERO && !has_entry) {
            let entry = self.stale_threads.entry(thread).or_insert((channel, seq));
            if seq >= entry.1 {
                *entry = (channel, seq);
            }
            needs_reload = true;
        }

        self.unread_threads = self.unread_threads.max(self.loaded_unread_count());
        (true, needs_reload)
    }

    /// Updates tracked thread state and preview replies when a new reply is posted.
    pub(crate) fn on_message_posted(&mut self, seq: EventSeq, me: MemberId, message: &Message, mentions: &Mentions) -> bool {
        let Some(root) = message.thread else {
            return false;
        };
        if !message.kind.is_user() {
            return false;
        }
        self.record(seq, RecentThreadEvent::ReplyPosted { message: message.clone(), mentions: mentions.clone() });

        let Some(tracked) = self.threads.get_mut(&root) else {
            // Our own reply always subscribes us with nothing unread. Direct mentions of a thread
            // not yet tracked are followed by an authoritative `ThreadUpdated`.
            if message.author == me {
                let state = ThreadState { following: true, last_read: message.seq, unread: 0, has_mention: false };
                self.threads.insert(
                    root,
                    TrackedThread {
                        channel: message.channel,
                        state,
                        entry: None,
                        state_at: seq,
                        entry_at: EventSeq::ZERO,
                        channel_at: EventSeq::ZERO,
                    },
                );
                return true;
            }
            return false;
        };

        let delta = apply_reply_to_tracked(tracked, seq, me, message, mentions);
        if delta != 0 {
            self.unread_threads = (self.unread_threads + delta).max(0);
            self.last_unread_change = self.last_unread_change.max(seq);
        }
        self.unread_threads = self.unread_threads.max(self.loaded_unread_count());
        true
    }

    /// Updates tracked thread state and previews when a root or reply is edited, deleted, or summarized.
    pub(crate) fn on_message_updated(&mut self, seq: EventSeq, me: MemberId, message: &Message) -> bool {
        self.record(seq, RecentThreadEvent::MessageUpdated { message: message.clone() });
        let target = message.thread.unwrap_or(message.id);
        let Some(tracked) = self.threads.get_mut(&target) else {
            return false;
        };
        let (changed, delta) = apply_update_to_tracked(tracked, seq, me, message);
        if delta != 0 {
            self.unread_threads = (self.unread_threads + delta).max(0);
            self.last_unread_change = self.last_unread_change.max(seq);
        }
        self.unread_threads = self.unread_threads.max(self.loaded_unread_count());
        changed
    }

    /// Drops any tracked thread roots and preview replies purged by retention.
    pub(crate) fn on_messages_purged(&mut self, seq: EventSeq, channel: ChannelId, messages: &[MessageId]) -> bool {
        if messages.is_empty() {
            return false;
        }
        self.record(seq, RecentThreadEvent::MessagesPurged { channel, messages: messages.to_vec() });
        let purged: HashSet<MessageId> = messages.iter().copied().collect();
        let mut changed = false;
        let mut removed_unread = 0_i64;
        self.threads.retain(|root, tracked| {
            if purged.contains(root) {
                changed = true;
                if tracked.state.following && tracked.state.unread > 0 {
                    removed_unread += 1;
                }
                return false;
            }
            if tracked.channel == channel
                && let Some(entry) = tracked.entry.as_mut()
            {
                let before = entry.replies.len();
                entry.replies.retain(|reply| !purged.contains(&reply.id));
                if entry.replies.len() != before {
                    tracked.entry_at = tracked.entry_at.max(seq);
                    changed = true;
                }
            }
            true
        });
        for &id in messages {
            self.stale_threads.remove(&id);
        }
        if removed_unread > 0 {
            self.unread_threads = (self.unread_threads - removed_unread).max(0);
            self.last_unread_change = self.last_unread_change.max(seq);
        }
        changed
    }

    /// Updates reactions on a loaded thread's root or preview replies.
    pub(crate) fn on_reaction_updated(
        &mut self,
        seq: EventSeq,
        channel: ChannelId,
        message: MessageId,
        emoji: &str,
        member: MemberId,
        on: bool,
    ) -> bool {
        self.record(seq, RecentThreadEvent::Reaction { channel, message, emoji: emoji.to_owned(), member, on });
        let mut changed = false;
        for tracked in self.threads.values_mut() {
            if tracked.channel != channel || seq <= tracked.entry_at {
                continue;
            }
            let Some(entry) = tracked.entry.as_mut() else {
                continue;
            };
            if apply_reaction_to_entry(entry, message, emoji, member, on) {
                tracked.entry_at = seq;
                changed = true;
            }
        }
        changed
    }

    /// Updates link previews on a loaded thread's root or preview replies.
    pub(crate) fn on_link_previews_updated(
        &mut self,
        seq: EventSeq,
        channel: ChannelId,
        message: MessageId,
        previews: &[LinkPreview],
    ) -> bool {
        self.record(seq, RecentThreadEvent::LinkPreviewsUpdated { channel, message, previews: previews.to_vec() });
        let mut changed = false;
        for tracked in self.threads.values_mut() {
            if tracked.channel != channel || seq <= tracked.entry_at {
                continue;
            }
            let Some(entry) = tracked.entry.as_mut() else {
                continue;
            };
            if apply_previews_to_entry(entry, message, previews) {
                tracked.entry_at = seq;
                changed = true;
            }
        }
        changed
    }

    /// Records channel metadata at `seq` and refreshes any loaded thread entries in that channel.
    ///
    /// Ignores updates older than or equal to the latest position already recorded for `channel`.
    pub(crate) fn on_channel_updated(&mut self, seq: EventSeq, channel: &Channel) -> bool {
        if self.channels.get(&channel.id).is_some_and(|&(known_at, _)| seq <= known_at) {
            return false;
        }
        self.channels.insert(channel.id, (seq, channel.clone()));
        let mut changed = false;
        for tracked in self.threads.values_mut() {
            if tracked.channel == channel.id
                && seq > tracked.channel_at
                && let Some(entry) = tracked.entry.as_mut()
            {
                entry.channel = channel.clone();
                tracked.channel_at = seq;
                changed = true;
            }
        }
        changed
    }

    /// Drops tracked threads in a channel the member can no longer read and records `seq` so late
    /// list or get answers from before the loss cannot revive them.
    pub(crate) fn on_channel_lost(&mut self, seq: EventSeq, channel: ChannelId) -> bool {
        self.lost_channels.insert(channel, seq);
        self.last_unread_change = self.last_unread_change.max(seq);
        if self.channels.get(&channel).is_some_and(|&(known_at, _)| known_at <= seq) {
            self.channels.remove(&channel);
        }
        self.stale_threads.retain(|_, &mut (ch, _)| ch != channel);

        let mut removed_any = false;
        let mut removed_unread = 0_i64;
        self.threads.retain(|_, tracked| {
            if tracked.channel == channel {
                removed_any = true;
                if tracked.state.following && tracked.state.unread > 0 {
                    removed_unread += 1;
                }
                false
            } else {
                true
            }
        });
        if removed_unread > 0 {
            self.unread_threads = (self.unread_threads - removed_unread).max(0);
        }
        removed_any
    }

    /// Drops tracked threads, stale reload markers, and cached channel metadata in channels the
    /// member is not joined to when downgraded to guest.
    pub(crate) fn on_became_guest(&mut self, seq: EventSeq, joined: &HashMap<ChannelId, ChannelEntry>) -> bool {
        self.last_unread_change = self.last_unread_change.max(seq);
        let mut unjoined_channels: Vec<ChannelId> = self
            .threads
            .values()
            .map(|t| t.channel)
            .chain(self.stale_threads.values().map(|&(ch, _)| ch))
            .chain(self.channels.keys().copied())
            .filter(|ch| !joined.contains_key(ch))
            .collect();
        unjoined_channels.sort_unstable();
        unjoined_channels.dedup();
        let mut changed = false;
        for ch in unjoined_channels {
            if self.on_channel_lost(seq, ch) {
                changed = true;
            }
        }
        changed
    }

    /// Advances the replay floor when an unknown event arrives, so stale list or get answers are rejected.
    pub(crate) fn on_unknown(&mut self, seq: EventSeq) {
        self.recent_floor = self.recent_floor.max(seq);
    }

    /// Merges one `threads.list` page into the store, replaying newer buffered events and rejecting
    /// stale or superseded answers.
    ///
    /// When `is_guest` is `true`, entries from channels not in `joined` are skipped so an
    /// in-flight page from before a downgrade to guest cannot revive unreadable public threads.
    ///
    /// Returns `false` and leaves state unchanged when `output.seq` is older than the replay
    /// buffer's floor or when a newer first page is already loaded.
    pub(crate) fn add_page(
        &mut self,
        current_seq: EventSeq,
        me: MemberId,
        is_guest: bool,
        joined: &HashMap<ChannelId, ChannelEntry>,
        request: List,
        output: ListOutput,
    ) -> bool {
        if output.seq < current_seq && output.seq < self.recent_floor {
            return false;
        }
        if request.cursor.is_none() && output.seq < self.list_seq {
            return false;
        }

        if request.cursor.is_none() {
            self.list_seq = output.seq;
            if output.next.is_none() {
                self.next_cursor = None;
                self.paged_past_first = false;
            } else if !self.paged_past_first {
                self.next_cursor = output.next;
            }
        } else if output.seq >= self.list_seq || self.next_cursor.as_deref() == request.cursor.as_deref() {
            self.next_cursor = output.next;
            self.paged_past_first = true;
        }

        // Adopt the server's total (allowing it to clear hidden/stale badges) only when this
        // snapshot is at least as new as every local unread mutation and newer than the last
        // authoritative total.
        if output.seq >= self.last_unread_change && output.seq > self.unread_at {
            self.unread_threads = output.unread_threads.max(0);
            self.unread_at = output.seq;
            self.last_unread_change = self.last_unread_change.max(output.seq);
        }

        for incoming in output.threads {
            if is_guest && !joined.contains_key(&incoming.channel.id) {
                continue;
            }
            self.merge_entry(current_seq, me, output.seq, incoming);
        }

        self.unread_threads = self.unread_threads.max(self.loaded_unread_count());
        true
    }

    /// Merges one access-checked `threads.get` answer into the store and clears its reload flag.
    ///
    /// Returns `false` when `output.seq` is older than the replay buffer's floor, when the
    /// channel was lost at or after `output.seq`, or when the caller is a guest not in `channel`.
    #[expect(clippy::too_many_arguments, reason = "pure store transition taking caller state without borrowing Store")]
    pub(crate) fn add_thread(
        &mut self,
        current_seq: EventSeq,
        me: MemberId,
        is_guest: bool,
        joined: &HashMap<ChannelId, ChannelEntry>,
        channel: ChannelId,
        thread: MessageId,
        output: GetOutput,
    ) -> bool {
        if output.seq < current_seq && output.seq < self.recent_floor {
            return false;
        }
        if is_guest && !joined.contains_key(&channel) {
            return false;
        }
        if self.lost_channels.get(&channel).is_some_and(|&lost_at| output.seq <= lost_at) {
            return false;
        }

        if output.seq >= self.last_unread_change && output.seq > self.unread_at {
            self.unread_threads = output.unread_threads.max(0);
            self.unread_at = output.seq;
            self.last_unread_change = self.last_unread_change.max(output.seq);
        }

        if self.stale_threads.get(&thread).is_some_and(|&(_, stale_at)| output.seq >= stale_at) {
            self.stale_threads.remove(&thread);
        }

        match output.thread {
            Some(incoming) => {
                self.merge_entry(current_seq, me, output.seq, incoming);
            }
            None => {
                if let Some(tracked) = self.threads.get_mut(&thread) {
                    if output.seq >= tracked.entry_at {
                        tracked.entry = None;
                        tracked.entry_at = output.seq;
                    }
                    if output.seq > tracked.state_at && tracked.state.unread > 0 {
                        tracked.state.unread = 0;
                        tracked.state.has_mention = false;
                        tracked.state_at = output.seq;
                    }
                }
            }
        }

        self.unread_threads = self.unread_threads.max(self.loaded_unread_count());
        true
    }

    /// Merges one [`ThreadEntry`] snapshotted at `page_seq`, preserving newer per-thread state,
    /// newer channel metadata, and replaying buffered events newer than `page_seq`.
    fn merge_entry(&mut self, current_seq: EventSeq, me: MemberId, page_seq: EventSeq, mut incoming: ThreadEntry) {
        if self.lost_channels.get(&incoming.channel.id).is_some_and(|&lost_at| page_seq <= lost_at) {
            return;
        }

        let root_id = incoming.root.id;
        let channel_id = incoming.channel.id;

        if self.stale_threads.get(&root_id).is_some_and(|&(_, stale_at)| page_seq >= stale_at) {
            self.stale_threads.remove(&root_id);
        }

        // Never let an older page roll back channel metadata updated at a higher `EventSeq`.
        let incoming_channel_at = match self.channels.get(&channel_id) {
            Some(&(ch_seq, ref newer)) if ch_seq > page_seq => {
                incoming.channel = newer.clone();
                ch_seq
            }
            Some(&(ch_seq, _)) if ch_seq == page_seq => page_seq,
            _ => {
                self.channels.insert(channel_id, (page_seq, incoming.channel.clone()));
                for tracked in self.threads.values_mut() {
                    if tracked.channel == channel_id
                        && page_seq > tracked.channel_at
                        && let Some(entry) = tracked.entry.as_mut()
                    {
                        entry.channel = incoming.channel.clone();
                        tracked.channel_at = page_seq;
                    }
                }
                page_seq
            }
        };

        let incoming_state =
            ThreadState { following: true, last_read: incoming.last_read, unread: incoming.unread, has_mention: incoming.has_mention };

        let was_tracked = self.threads.contains_key(&root_id);
        let mut state_delta = 0_i64;

        if let Some(tracked) = self.threads.get_mut(&root_id) {
            if page_seq > tracked.state_at {
                let prev_unread = tracked.state.following && tracked.state.unread > 0;
                let next_unread = incoming_state.unread > 0;
                if page_seq > self.unread_at {
                    state_delta += i64::from(next_unread) - i64::from(prev_unread);
                }
                tracked.state = incoming_state;
                tracked.state_at = page_seq;
            } else {
                if !tracked.state.following {
                    // The member unfollowed after `page_seq`; do not resurrect the entry.
                    return;
                }
                sync_entry_state(&mut incoming, tracked.state);
            }

            // Allow a fresh reload at `page_seq == entry_at` to repopulate an invalidated preview
            // while rejecting older in-flight pages snapshotted before the drop (`page_seq < entry_at`).
            if (tracked.entry.is_none() && page_seq >= tracked.entry_at) || page_seq > tracked.entry_at {
                tracked.entry = Some(incoming);
                tracked.entry_at = page_seq;
                tracked.channel_at = tracked.channel_at.max(incoming_channel_at);
            } else if incoming_channel_at > tracked.channel_at
                && let Some(entry) = tracked.entry.as_mut()
            {
                entry.channel = incoming.channel;
                tracked.channel_at = incoming_channel_at;
            }
        } else {
            self.threads.insert(
                root_id,
                TrackedThread {
                    channel: channel_id,
                    state: incoming_state,
                    entry: Some(incoming),
                    state_at: page_seq,
                    entry_at: page_seq,
                    channel_at: incoming_channel_at,
                },
            );
        }

        if page_seq < current_seq
            && let Some(tracked) = self.threads.get_mut(&root_id)
        {
            let replay_delta = replay_recent_for_thread(tracked, root_id, me, page_seq, self.unread_at, &self.recent);
            // Only apply replay deltas when the thread was not already tracked live; tracked
            // threads already applied those deltas when the events arrived.
            if !was_tracked {
                state_delta += replay_delta;
            }
        }

        if state_delta != 0 {
            self.unread_threads = (self.unread_threads + state_delta).max(0);
            self.last_unread_change = self.last_unread_change.max(current_seq);
        }
    }

    /// Counts tracked followed threads that currently have unread replies.
    fn loaded_unread_count(&self) -> i64 {
        let count = self
            .threads
            .values()
            .filter(|t| {
                t.state.following
                    && t.state.unread > 0
                    && t.entry.as_ref().is_none_or(|e| e.root.replies.as_ref().is_some_and(|r| r.count > 0))
            })
            .count();
        i64::try_from(count).unwrap_or(i64::MAX)
    }

    /// Buffers a thread-relevant event and advances `recent_floor` when old items evict.
    fn record(&mut self, seq: EventSeq, event: RecentThreadEvent) {
        self.recent.push_back((seq, event));
        while self.recent.len() > RECENT_EVENT_LIMIT {
            if let Some((evicted_seq, _)) = self.recent.pop_front() {
                self.recent_floor = self.recent_floor.max(evicted_seq);
            }
        }
    }
}

/// Copies `state`'s read cursor and unread flags onto `entry`.
fn sync_entry_state(entry: &mut ThreadEntry, state: ThreadState) {
    entry.last_read = state.last_read;
    entry.unread = state.unread;
    entry.has_mention = state.has_mention;
}

/// Inserts `reply` into `replies` in ascending `seq` order, keeping at most [`PREVIEW_REPLIES`].
fn push_preview_reply(replies: &mut Vec<Message>, reply: Message) {
    if let Some(existing) = replies.iter_mut().find(|m| m.id == reply.id) {
        *existing = reply;
    } else {
        replies.push(reply);
    }
    replies.sort_by_key(|m| m.seq);
    if replies.len() > PREVIEW_REPLIES {
        let drop_count = replies.len() - PREVIEW_REPLIES;
        replies.drain(..drop_count);
    }
}

/// Updates `entry.root.replies` optimistically when a reply arrives before the root summary event.
fn bump_root_summary(root: &mut Message, reply: &Message) {
    match root.replies.as_mut() {
        Some(summary) => {
            if reply.seq > summary.last_seq {
                summary.last_seq = reply.seq;
                summary.last_at = reply.created_at;
            }
        }
        None => {
            root.replies = Some(ThreadSummary { count: 1, last_seq: reply.seq, last_at: reply.created_at, members: vec![reply.author] });
        }
    }
}

/// Applies one posted reply to `tracked`, returning the delta (`-1`, `0`, or `+1`) to `unread_threads`.
fn apply_reply_to_tracked(tracked: &mut TrackedThread, seq: EventSeq, me: MemberId, message: &Message, mentions: &Mentions) -> i64 {
    let mut delta = 0_i64;
    if seq > tracked.state_at {
        let was_unread = tracked.state.following && tracked.state.unread > 0;
        if message.author == me {
            tracked.state.following = true;
            tracked.state.last_read = tracked.state.last_read.max(message.seq);
            tracked.state.unread = 0;
            tracked.state.has_mention = false;
            tracked.state_at = seq;
            if was_unread {
                delta = -1;
            }
        } else if tracked.state.following {
            if message.seq > tracked.state.last_read {
                tracked.state.unread += 1;
                if mentions.includes(me) {
                    tracked.state.has_mention = true;
                }
                if !was_unread {
                    delta = 1;
                }
                tracked.state_at = seq;
            }
        } else if mentions.members.contains(&me) {
            // Direct mention overrides an explicit unfollow.
            tracked.state.following = true;
            if message.seq > tracked.state.last_read {
                tracked.state.unread += 1;
                tracked.state.has_mention = true;
                delta = 1;
            }
            tracked.state_at = seq;
        }
    }

    if tracked.state.following
        && seq > tracked.entry_at
        && let Some(entry) = tracked.entry.as_mut()
    {
        sync_entry_state(entry, tracked.state);
        push_preview_reply(&mut entry.replies, message.clone());
        bump_root_summary(&mut entry.root, message);
        tracked.entry_at = seq;
    }
    delta
}

/// Applies one `Event::MessageUpdated` to `tracked`, returning `(changed, unread_threads_delta)`.
fn apply_update_to_tracked(tracked: &mut TrackedThread, seq: EventSeq, me: MemberId, message: &Message) -> (bool, i64) {
    let mut changed = false;
    let mut delta = 0_i64;

    if message.thread.is_none() {
        // Root message edited, deleted, or thread summary recomputed.
        let cleared_unread = match message.replies.as_ref() {
            None => true,
            Some(summary) => summary.last_seq <= tracked.state.last_read,
        };
        if cleared_unread && seq > tracked.state_at && tracked.state.following && tracked.state.unread > 0 {
            tracked.state.unread = 0;
            tracked.state.has_mention = false;
            tracked.state_at = seq;
            delta = -1;
            changed = true;
        }
        if seq > tracked.entry_at
            && let Some(entry) = tracked.entry.as_mut()
        {
            if message.replies.is_none() {
                entry.replies.clear();
            }
            entry.root = message.clone();
            sync_entry_state(entry, tracked.state);
            tracked.entry_at = seq;
            changed = true;
        }
    } else if message.deleted {
        if seq > tracked.state_at
            && tracked.state.following
            && message.seq > tracked.state.last_read
            && message.author != me
            && message.kind.is_user()
            && tracked.state.unread > 0
        {
            tracked.state.unread -= 1;
            if tracked.state.unread == 0 {
                tracked.state.has_mention = false;
                delta = -1;
            }
            tracked.state_at = seq;
            changed = true;
        }
        if seq > tracked.entry_at
            && let Some(entry) = tracked.entry.as_mut()
        {
            let before = entry.replies.len();
            entry.replies.retain(|r| r.id != message.id);
            sync_entry_state(entry, tracked.state);
            tracked.entry_at = seq;
            if entry.replies.len() != before {
                changed = true;
            }
        }
    } else if seq > tracked.entry_at
        && let Some(entry) = tracked.entry.as_mut()
        && let Some(slot) = entry.replies.iter_mut().find(|r| r.id == message.id)
    {
        *slot = message.clone();
        tracked.entry_at = seq;
        changed = true;
    }

    (changed, delta)
}

/// Applies one reaction toggle to the root or any preview reply in `entry`.
fn apply_reaction_to_entry(entry: &mut ThreadEntry, message: MessageId, emoji: &str, member: MemberId, on: bool) -> bool {
    if entry.root.id == message {
        return apply_reaction(&mut entry.root.reactions, emoji, member, on);
    }
    if let Some(reply) = entry.replies.iter_mut().find(|r| r.id == message) {
        return apply_reaction(&mut reply.reactions, emoji, member, on);
    }
    false
}

/// Replaces link previews on the root or any preview reply in `entry`, returning whether it changed.
fn apply_previews_to_entry(entry: &mut ThreadEntry, message: MessageId, previews: &[LinkPreview]) -> bool {
    if entry.root.id == message {
        if entry.root.previews != previews {
            entry.root.previews = previews.to_vec();
            return true;
        }
        return false;
    }
    if let Some(reply) = entry.replies.iter_mut().find(|r| r.id == message)
        && reply.previews != previews
    {
        reply.previews = previews.to_vec();
        return true;
    }
    false
}

/// Replays buffered thread events newer than `after` onto `tracked`, returning any unread-thread
/// count delta from events newer than `unread_at`.
fn replay_recent_for_thread(
    tracked: &mut TrackedThread,
    root: MessageId,
    me: MemberId,
    after: EventSeq,
    unread_at: EventSeq,
    recent: &VecDeque<(EventSeq, RecentThreadEvent)>,
) -> i64 {
    let mut delta = 0_i64;
    for &(seq, ref event) in recent {
        if seq <= after {
            continue;
        }
        match event {
            RecentThreadEvent::StateUpdated { thread, state, in_channel } if *thread == root => {
                if seq > tracked.state_at {
                    tracked.state = *state;
                    tracked.state_at = seq;
                    if !state.following || !*in_channel {
                        tracked.entry = None;
                        tracked.entry_at = tracked.entry_at.max(seq);
                    } else if let Some(entry) = tracked.entry.as_mut() {
                        sync_entry_state(entry, *state);
                    }
                }
            }
            RecentThreadEvent::ReplyPosted { message, mentions } if message.thread == Some(root) => {
                let d = apply_reply_to_tracked(tracked, seq, me, message, mentions);
                if seq > unread_at {
                    delta += d;
                }
            }
            RecentThreadEvent::MessageUpdated { message } if message.thread == Some(root) || message.id == root => {
                let (_, d) = apply_update_to_tracked(tracked, seq, me, message);
                if seq > unread_at {
                    delta += d;
                }
            }
            RecentThreadEvent::Reaction { channel, message, emoji, member, on }
                if *channel == tracked.channel && seq > tracked.entry_at =>
            {
                if let Some(entry) = tracked.entry.as_mut()
                    && apply_reaction_to_entry(entry, *message, emoji, *member, *on)
                {
                    tracked.entry_at = seq;
                }
            }
            RecentThreadEvent::LinkPreviewsUpdated { channel, message, previews }
                if *channel == tracked.channel && seq > tracked.entry_at =>
            {
                if let Some(entry) = tracked.entry.as_mut()
                    && apply_previews_to_entry(entry, *message, previews)
                {
                    tracked.entry_at = seq;
                }
            }
            RecentThreadEvent::MessagesPurged { channel, messages } if *channel == tracked.channel => {
                if messages.contains(&root) {
                    tracked.state.following = false;
                    tracked.state.unread = 0;
                    tracked.state.has_mention = false;
                    tracked.state_at = tracked.state_at.max(seq);
                    tracked.entry = None;
                } else if let Some(entry) = tracked.entry.as_mut() {
                    let before = entry.replies.len();
                    entry.replies.retain(|reply| !messages.contains(&reply.id));
                    if entry.replies.len() != before {
                        tracked.entry_at = tracked.entry_at.max(seq);
                    }
                }
            }
            _ => {}
        }
    }
    delta
}

#[cfg(test)]
mod tests {
    //! Unit tests for followed threads and unread counts in [`Store`](crate::Store).

    use jiff::Timestamp;
    use rivet_core::channel::{Channel, ChannelEntry, ChannelKind};
    use rivet_core::event::Mentions;
    use rivet_core::member::Member;
    use rivet_core::message::{Message, MessageKind, ThreadSummary};
    use rivet_core::thread::{FollowedThread, GetOutput, List, ListOutput, PREVIEW_REPLIES, ThreadEntry, ThreadState};
    use rivet_core::workspace::{BootOutput, Role};
    use rivet_core::{ChannelId, Event, EventSeq, MemberId, MessageId, samples};

    use crate::Store;

    /// Builds a deterministic timestamp `secs` seconds after a fixed epoch.
    fn ts(secs: i64) -> Timestamp {
        Timestamp::from_second(1_700_000_000 + secs).unwrap()
    }

    /// Builds a test workspace member with `role`.
    fn member(name: &str, role: Role) -> Member {
        Member {
            id: MemberId::new(),
            display_name: name.into(),
            full_name: format!("{name} User"),
            role,
            deactivated: false,
            guest_expires_at: None,
            joined_at: ts(0),
            ..samples::member()
        }
    }

    /// Builds a test channel and membership entry.
    fn channel_entry(kind: ChannelKind, name: &str) -> ChannelEntry {
        samples::channel_entry(Channel {
            id: ChannelId::new(),
            kind,
            name: name.into(),
            member_count: 2,
            last_seq: EventSeq(5),
            ..samples::channel()
        })
    }

    /// Builds a test root or reply message at `seq`.
    fn msg(channel: ChannelId, author: MemberId, seq: i64, text: &str, thread: Option<MessageId>) -> Message {
        Message {
            id: MessageId::new(),
            channel,
            seq: EventSeq(seq),
            author,
            kind: MessageKind::Text,
            thread,
            broadcast: false,
            files: Vec::new(),
            previews: Vec::new(),
            forwarded: None,
            created_at: ts(seq),
            deleted: false,
            ..samples::message(text)
        }
    }

    /// Builds a store with `#general` (public) and `#secret` (private) booted at `seq = 5`.
    fn fixture(role: Role, unread_threads: i64) -> (Store, Member, Member, Channel, Channel) {
        fixture_with_followed(role, unread_threads, Vec::new())
    }

    /// Builds a store with explicit `followed_threads` booted at `seq = 5`.
    fn fixture_with_followed(
        role: Role,
        unread_threads: i64,
        followed_threads: Vec<FollowedThread>,
    ) -> (Store, Member, Member, Channel, Channel) {
        let me = member("Ada", role);
        let bob = member("Bob", Role::Member);
        let general = channel_entry(ChannelKind::Public, "general");
        let secret = channel_entry(ChannelKind::Private, "secret");
        let (general_ch, secret_ch) = (general.channel.clone(), secret.channel.clone());
        let boot = BootOutput {
            me: me.id,
            members: vec![me.clone(), bob.clone()],
            channels: vec![general, secret],
            groups: Vec::new(),
            unread_threads,
            followed_threads,
            max_file_bytes: None,
            emoji: Vec::new(),
            notifications: rivet_core::notify::Preferences::default(),
            seq: EventSeq(5),
            ..samples::boot()
        };
        (Store::new(boot).unwrap(), me, bob, general_ch, secret_ch)
    }

    /// Builds a [`ThreadEntry`] from a channel, root, replies, and read state.
    fn thread_entry(
        channel: &Channel,
        mut root: Message,
        replies: Vec<Message>,
        last_read: i64,
        unread: i64,
        has_mention: bool,
    ) -> ThreadEntry {
        if let Some(last) = replies.last() {
            root.replies = Some(ThreadSummary {
                count: i64::try_from(replies.len()).unwrap(),
                last_seq: last.seq,
                last_at: last.created_at,
                members: vec![last.author],
            });
        }
        ThreadEntry { channel: channel.clone(), root, replies, last_read: EventSeq(last_read), unread, has_mention }
    }

    /// Checks boot unread count, live replies, preview capping, ordering, own replies, and unfollow.
    #[test]
    fn boot_replies_ordering_own_reply_and_unfollow() {
        let (mut store, me, bob, general, _) = fixture(Role::Member, 1);
        assert_eq!(store.unread_threads(), 1);

        let root1 = msg(general.id, me.id, 1, "root 1", None);
        let r1 = msg(general.id, bob.id, 2, "r1", Some(root1.id));
        let root2 = msg(general.id, bob.id, 3, "root 2", None);
        let r2 = msg(general.id, me.id, 4, "r2", Some(root2.id));

        assert!(store.add_threads_page(
            List::default(),
            ListOutput {
                threads: vec![
                    thread_entry(&general, root2.clone(), vec![r2], 4, 0, false),
                    thread_entry(&general, root1.clone(), vec![r1], 1, 1, false),
                ],
                next: Some("2:cursor".into()),
                unread_threads: 1,
                seq: EventSeq(5),
            },
        ));
        assert_eq!(store.threads_next(), Some("2:cursor"));
        assert_eq!(store.followed_threads().iter().map(|t| t.root.id).collect::<Vec<_>>(), [root2.id, root1.id]);

        // Bob replies 3 times to root1 (including a mention): root1 moves to the top, preview caps at 3,
        // and unread_threads stays 1 because root1 was already unread.
        for (s, text, mention) in [(6, "a", false), (7, "b", true), (8, "c", false)] {
            let reply = msg(general.id, bob.id, s, text, Some(root1.id));
            let mentions =
                if mention { Mentions { members: vec![me.id], groups: Vec::new(), everyone: false } } else { Mentions::default() };
            let applied = store.apply(EventSeq(s), Event::MessagePosted { message: reply, mentions, nonce: None });
            assert!(applied.threads);
        }
        assert_eq!(store.unread_threads(), 1);
        assert_eq!(store.followed_threads().iter().map(|t| t.root.id).collect::<Vec<_>>(), [root1.id, root2.id]);
        let t1 = store.followed_thread(root1.id).unwrap();
        assert_eq!((t1.unread, t1.has_mention), (4, true));
        assert_eq!(t1.replies.len(), PREVIEW_REPLIES);
        assert_eq!(t1.replies.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["a", "b", "c"]);

        // Bob replies to root2 (previously read): unread_threads rises from 1 to 2.
        let r2_bob = msg(general.id, bob.id, 9, "new on 2", Some(root2.id));
        store.apply(EventSeq(9), Event::MessagePosted { message: r2_bob, mentions: Mentions::default(), nonce: None });
        assert_eq!(store.unread_threads(), 2);
        assert_eq!(store.followed_thread(root2.id).unwrap().unread, 1);

        // Our own reply in root1 clears its unread + mention and drops unread_threads to 1.
        let own = msg(general.id, me.id, 10, "my reply", Some(root1.id));
        store.apply(EventSeq(10), Event::MessagePosted { message: own, mentions: Mentions::default(), nonce: None });
        assert_eq!(store.unread_threads(), 1);
        let t1 = store.followed_thread(root1.id).unwrap();
        assert_eq!((t1.unread, t1.has_mention, t1.last_read), (0, false, EventSeq(10)));

        // Authoritative unfollow on root2 removes it from followed_threads and updates unread_threads to 0.
        let applied = store.apply(
            EventSeq(11),
            Event::ThreadUpdated {
                channel: general.id,
                thread: root2.id,
                state: ThreadState { following: false, last_read: EventSeq(4), unread: 0, has_mention: false },
                unread_threads: 0,
            },
        );
        assert!(applied.threads);
        assert_eq!(store.unread_threads(), 0);
        assert!(store.followed_thread(root2.id).is_none());

        // Plain reply by Bob on unfollowed root2 is ignored; direct mention re-follows.
        let plain = msg(general.id, bob.id, 12, "ignored", Some(root2.id));
        store.apply(EventSeq(12), Event::MessagePosted { message: plain, mentions: Mentions::default(), nonce: None });
        assert!(!store.thread_state(root2.id).unwrap().following);
        assert_eq!(store.unread_threads(), 0);

        let ping = msg(general.id, bob.id, 13, "ping", Some(root2.id));
        store.apply(
            EventSeq(13),
            Event::MessagePosted {
                message: ping,
                mentions: Mentions { members: vec![me.id], groups: Vec::new(), everyone: false },
                nonce: None,
            },
        );
        assert!(store.thread_state(root2.id).unwrap().following);
        assert_eq!(store.unread_threads(), 1);
    }

    /// Checks deleting unread replies, deleting all replies, and keeping deleted roots with replies.
    #[test]
    fn deletes_update_unread_count_and_hide_empty_threads() {
        let (mut store, me, bob, general, _) = fixture(Role::Member, 1);
        let root = msg(general.id, me.id, 1, "root", None);
        let r1 = msg(general.id, bob.id, 4, "only reply", Some(root.id));
        store.add_threads_page(
            List::default(),
            ListOutput {
                threads: vec![thread_entry(&general, root.clone(), vec![r1.clone()], 1, 1, true)],
                next: None,
                unread_threads: 1,
                seq: EventSeq(5),
            },
        );

        // Deleting root while r1 remains keeps the thread listed.
        let mut del_root = store.followed_thread(root.id).unwrap().root.clone();
        del_root.deleted = true;
        del_root.text = String::new();
        store.apply(EventSeq(6), Event::MessageUpdated { message: del_root.clone() });
        let entry = store.followed_thread(root.id).unwrap();
        assert!(entry.root.deleted && entry.unread == 1);

        // Deleting the sole reply clears unread, drops unread_threads, and hides the thread once root summary clears.
        let mut del_r1 = r1;
        del_r1.deleted = true;
        del_r1.text = String::new();
        store.apply(EventSeq(7), Event::MessageUpdated { message: del_r1 });
        assert_eq!(store.unread_threads(), 0);

        del_root.replies = None;
        store.apply(EventSeq(8), Event::MessageUpdated { message: del_root });
        assert!(store.followed_thread(root.id).is_none());
        assert!(store.followed_threads().is_empty());
        assert_eq!(store.unread_threads(), 0);
    }

    /// Checks channel leave/delete visibility rules for regular members and guests.
    #[test]
    fn leaving_private_or_guest_channel_hides_threads_while_public_stays_readable() {
        let (mut store, me, bob, general, secret) = fixture(Role::Member, 2);
        let pub_root = msg(general.id, me.id, 1, "pub", None);
        let pub_r = msg(general.id, bob.id, 2, "r", Some(pub_root.id));
        let priv_root = msg(secret.id, me.id, 3, "priv", None);
        let priv_r = msg(secret.id, bob.id, 4, "r", Some(priv_root.id));
        store.add_threads_page(
            List::default(),
            ListOutput {
                threads: vec![
                    thread_entry(&secret, priv_root.clone(), vec![priv_r], 3, 1, false),
                    thread_entry(&general, pub_root.clone(), vec![pub_r], 1, 1, false),
                ],
                next: None,
                unread_threads: 2,
                seq: EventSeq(5),
            },
        );

        // Regular member leaving #general keeps #general's threads.
        store.apply(EventSeq(6), Event::ChannelLeft { channel: general.id });
        assert!(store.followed_thread(pub_root.id).is_some());
        assert_eq!(store.unread_threads(), 2);

        // Leaving #secret drops #secret's threads and decrements unread_threads.
        store.apply(EventSeq(7), Event::ChannelLeft { channel: secret.id });
        assert!(store.followed_thread(priv_root.id).is_none());
        assert_eq!(store.unread_threads(), 1);

        // Deleting #general drops #general's threads too.
        store.apply(EventSeq(8), Event::ChannelDeleted { channel: general.id });
        assert!(store.followed_threads().is_empty());
        assert_eq!(store.unread_threads(), 0);

        // A guest leaving a public channel loses its threads.
        let (mut guest_store, guest, bob2, pub_ch, _) = fixture(Role::Guest, 1);
        let g_root = msg(pub_ch.id, guest.id, 1, "g", None);
        let g_r = msg(pub_ch.id, bob2.id, 2, "r", Some(g_root.id));
        guest_store.add_threads_page(
            List::default(),
            ListOutput {
                threads: vec![thread_entry(&pub_ch, g_root.clone(), vec![g_r], 1, 1, false)],
                next: None,
                unread_threads: 1,
                seq: EventSeq(5),
            },
        );
        guest_store.apply(EventSeq(6), Event::ChannelLeft { channel: pub_ch.id });
        assert!(guest_store.followed_threads().is_empty());
        assert_eq!(guest_store.unread_threads(), 0);
    }

    /// Checks stale list rejection, in-flight event replay, unfollow preservation, and fast HTTP pages.
    #[test]
    fn stale_and_in_flight_thread_list_pages_never_undo_newer_state() {
        let (mut store, me, bob, general, secret) = fixture(Role::Member, 1);
        let root1 = msg(general.id, me.id, 1, "t1", None);
        let r1 = msg(general.id, bob.id, 2, "r1", Some(root1.id));
        let root2 = msg(secret.id, me.id, 3, "t2", None);
        let r2 = msg(secret.id, bob.id, 4, "r2", Some(root2.id));

        // While a `threads.list` snapshot at seq 5 is in flight:
        // - seq 6: Bob posts r3 on root1
        // - seq 7: Ada marks root1 read at seq 6 on another device
        // - seq 8: Ada leaves #secret
        let r3 = msg(general.id, bob.id, 6, "r3", Some(root1.id));
        store.apply(EventSeq(6), Event::MessagePosted { message: r3.clone(), mentions: Mentions::default(), nonce: None });
        store.apply(
            EventSeq(7),
            Event::ThreadUpdated {
                channel: general.id,
                thread: root1.id,
                state: ThreadState { following: true, last_read: EventSeq(6), unread: 0, has_mention: false },
                unread_threads: 0,
            },
        );
        store.apply(EventSeq(8), Event::ChannelLeft { channel: secret.id });

        // Late list response from seq 5 arrives: must replay r3 onto root1, keep root1 read, and skip #secret.
        assert!(store.add_threads_page(
            List::default(),
            ListOutput {
                threads: vec![
                    thread_entry(&secret, root2.clone(), vec![r2], 3, 1, false),
                    thread_entry(&general, root1.clone(), vec![r1], 1, 1, false),
                ],
                next: Some("cur1".into()),
                unread_threads: 2,
                seq: EventSeq(5),
            },
        ));
        assert!(store.followed_thread(root2.id).is_none(), "lost channel must not be revived");
        let entry1 = store.followed_thread(root1.id).unwrap();
        assert_eq!((entry1.unread, entry1.last_read), (0, EventSeq(6)));
        assert_eq!(entry1.replies.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["r1", "r3"]);
        assert_eq!(store.unread_threads(), 0);

        // Stale first page (seq 4 < list_seq 5) is rejected and keeps cursor "cur1".
        assert!(
            !store.add_threads_page(List::default(), ListOutput { threads: Vec::new(), next: None, unread_threads: 0, seq: EventSeq(4) },)
        );
        assert_eq!(store.threads_next(), Some("cur1"));

        // An Event::Unknown advances the replay floor so a stale page from before it is rejected.
        store.apply(EventSeq(9), Event::Unknown);
        assert!(!store.add_threads_page(
            List { cursor: Some("cur1".into()), limit: None },
            ListOutput { threads: Vec::new(), next: None, unread_threads: 0, seq: EventSeq(8) },
        ));

        // Fast HTTP list page arriving ahead of gateway (seq 12 > store.seq 9) updates unread_threads
        // and does not double-count when gateway catches up with seq 10.
        let (mut fast, me2, bob2, gen2, _) = fixture(Role::Member, 0);
        let root3 = msg(gen2.id, me2.id, 1, "t3", None);
        let r_old = msg(gen2.id, me2.id, 4, "old", Some(root3.id));
        let r_new = msg(gen2.id, bob2.id, 10, "new", Some(root3.id));
        assert!(fast.add_threads_page(
            List::default(),
            ListOutput {
                threads: vec![thread_entry(&gen2, root3.clone(), vec![r_old, r_new.clone()], 4, 1, false)],
                next: None,
                unread_threads: 1,
                seq: EventSeq(12),
            },
        ));
        assert_eq!(fast.unread_threads(), 1);
        fast.apply(EventSeq(10), Event::MessagePosted { message: r_new, mentions: Mentions::default(), nonce: None });
        assert_eq!(fast.unread_threads(), 1);
        assert_eq!(fast.followed_thread(root3.id).unwrap().unread, 1);
    }

    /// Checks that unjoined public `ThreadUpdated` marks a thread stale and `add_thread` reloads it.
    #[test]
    fn unjoined_public_thread_updated_marks_stale_and_add_thread_reloads() {
        let (mut store, me, bob, _, _) = fixture(Role::Member, 0);
        let design = channel_entry(ChannelKind::Public, "design").channel;
        let root = msg(design.id, bob.id, 1, "palette", None);
        let r1 = msg(design.id, bob.id, 2, "first", Some(root.id));
        assert!(store.add_threads_page(
            List::default(),
            ListOutput {
                threads: vec![thread_entry(&design, root.clone(), vec![r1.clone()], 2, 0, false)],
                next: None,
                unread_threads: 0,
                seq: EventSeq(5),
            },
        ));

        // #design is NOT in store.channels, so ThreadUpdated flags the thread for reload.
        let applied = store.apply(
            EventSeq(6),
            Event::ThreadUpdated {
                channel: design.id,
                thread: root.id,
                state: ThreadState { following: true, last_read: EventSeq(2), unread: 1, has_mention: false },
                unread_threads: 1,
            },
        );
        assert_eq!(applied.reload_thread, Some((design.id, root.id)));
        assert_eq!(store.stale_threads(), vec![(design.id, root.id)]);
        assert_eq!(store.unread_threads(), 1);

        // Reloading via add_thread updates preview replies and clears stale_threads.
        let r2 = msg(design.id, bob.id, 6, "second", Some(root.id));
        assert!(store.add_thread(
            design.id,
            root.id,
            GetOutput { thread: Some(thread_entry(&design, root.clone(), vec![r1, r2], 2, 1, false)), unread_threads: 1, seq: EventSeq(6) },
        ));
        assert!(store.stale_threads().is_empty());
        assert_eq!(
            store.followed_thread(root.id).unwrap().replies.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
            ["first", "second"]
        );

        // When all replies are deleted in #design, add_thread(None) hides the thread.
        let applied = store.apply(
            EventSeq(7),
            Event::ThreadUpdated {
                channel: design.id,
                thread: root.id,
                state: ThreadState { following: true, last_read: EventSeq(2), unread: 0, has_mention: false },
                unread_threads: 0,
            },
        );
        assert_eq!(applied.reload_thread, Some((design.id, root.id)));
        assert!(store.add_thread(design.id, root.id, GetOutput { thread: None, unread_threads: 0, seq: EventSeq(7) }));
        assert!(store.stale_threads().is_empty());
        assert!(store.followed_thread(root.id).is_none());
        assert_eq!(store.unread_threads(), 0);
        let _ = me;
    }

    /// Checks that a reply to a pre-boot followed thread raises the badge before `threads.list` runs.
    #[test]
    fn pre_boot_followed_thread_reply_updates_badge_before_list() {
        let root_id = MessageId::new();
        let general_placeholder = ChannelId::new();
        let (mut store, _, bob, general, _) = fixture_with_followed(Role::Member, 0, Vec::new());
        let _ = general_placeholder;
        // Rebuild with the actual #general ID in boot.followed_threads.
        let boot = BootOutput {
            workspace: store.workspace().clone(),
            me: store.me().id,
            members: store.members().cloned().collect(),
            channels: store.channels().cloned().collect(),
            groups: Vec::new(),
            unread_threads: 0,
            followed_threads: vec![FollowedThread {
                channel: general.id,
                thread: root_id,
                last_read: EventSeq(4),
                unread: 0,
                has_mention: false,
            }],
            max_file_bytes: None,
            emoji: Vec::new(),
            notifications: rivet_core::notify::Preferences::default(),
            seq: EventSeq(5),
            ..samples::boot()
        };
        store = Store::new(boot).unwrap();
        assert_eq!(store.unread_threads(), 0);

        let mut reply = msg(general.id, bob.id, 6, "new reply", Some(root_id));
        reply.kind = MessageKind::Action;
        store.apply(EventSeq(6), Event::MessagePosted { message: reply.clone(), mentions: Mentions::default(), nonce: None });
        assert_eq!(store.unread_threads(), 1);
        assert_eq!(store.thread_state(root_id).unwrap().unread, 1);

        let mut deleted = reply;
        deleted.deleted = true;
        deleted.text = String::new();
        store.apply(EventSeq(7), Event::MessageUpdated { message: deleted });
        assert_eq!(store.unread_threads(), 0);
        assert_eq!(store.thread_state(root_id).unwrap().unread, 0);
    }

    /// Checks that losing a private channel right after boot clears the badge immediately and via empty `threads.list`.
    #[test]
    fn losing_private_channel_right_after_boot_clears_badge() {
        // Case 1: boot.followed_threads knows the unread thread is in #secret -> ChannelLeft clears badge at once.
        let (base, me, _, general, secret) = fixture(Role::Member, 0);
        let priv_root = MessageId::new();
        let boot1 = BootOutput {
            workspace: base.workspace().clone(),
            me: me.id,
            members: base.members().cloned().collect(),
            channels: base.channels().cloned().collect(),
            groups: Vec::new(),
            unread_threads: 1,
            followed_threads: vec![FollowedThread {
                channel: secret.id,
                thread: priv_root,
                last_read: EventSeq(2),
                unread: 1,
                has_mention: false,
            }],
            max_file_bytes: None,
            emoji: Vec::new(),
            notifications: rivet_core::notify::Preferences::default(),
            seq: EventSeq(5),
            ..samples::boot()
        };
        let mut store1 = Store::new(boot1).unwrap();
        assert_eq!(store1.unread_threads(), 1);
        store1.apply(EventSeq(6), Event::ChannelLeft { channel: secret.id });
        assert_eq!(store1.unread_threads(), 0);

        // A stale in-flight threads.list from before ChannelLeft (seq 5 < 6) must NOT raise the badge back to 1.
        assert!(
            store1.add_threads_page(List::default(), ListOutput { threads: Vec::new(), next: None, unread_threads: 1, seq: EventSeq(5) },)
        );
        assert_eq!(store1.unread_threads(), 0);

        // Case 2: even without followed_threads seeded, an empty threads.list at seq >= ChannelLeft lowers the badge.
        let (mut store2, _, _, _, secret2) = fixture(Role::Member, 1);
        store2.apply(EventSeq(6), Event::ChannelLeft { channel: secret2.id });
        assert!(
            store2.add_threads_page(List::default(), ListOutput { threads: Vec::new(), next: None, unread_threads: 0, seq: EventSeq(6) },)
        );
        assert_eq!(store2.unread_threads(), 0);
        let _ = general;
    }

    /// Checks that late `threads.list` and `threads.get` answers never undo newer `ChannelUpdated` metadata.
    #[test]
    fn late_pages_never_undo_channel_updates() {
        let (mut store, me, bob, general, _) = fixture(Role::Member, 1);
        let root = msg(general.id, me.id, 1, "topic", None);
        let r1 = msg(general.id, bob.id, 2, "reply", Some(root.id));

        // Channel is renamed, given a topic, and archived at seq 7 while threads.list (at seq 5) is in flight.
        let mut updated_ch = general.clone();
        updated_ch.name = "announcements".into();
        updated_ch.topic = "company news".into();
        updated_ch.archived = true;
        store.apply(EventSeq(7), Event::ChannelUpdated { channel: updated_ch.clone() });

        // Late list page from seq 5 carries the old channel name/topic/archive state; merge must keep seq 7's channel.
        assert!(store.add_threads_page(
            List::default(),
            ListOutput {
                threads: vec![thread_entry(&general, root.clone(), vec![r1.clone()], 1, 1, false)],
                next: None,
                unread_threads: 1,
                seq: EventSeq(5),
            },
        ));
        let entry = store.followed_thread(root.id).unwrap();
        assert_eq!(
            (entry.channel.name.as_str(), entry.channel.topic.as_str(), entry.channel.archived),
            ("announcements", "company news", true)
        );

        // Reverse: a fast list page from seq 12 with newer channel metadata is not rolled back by an older seq 9 event.
        let mut v3 = updated_ch.clone();
        v3.name = "press".into();
        assert!(store.add_threads_page(
            List::default(),
            ListOutput {
                threads: vec![thread_entry(&v3, root.clone(), vec![r1], 1, 1, false)],
                next: None,
                unread_threads: 1,
                seq: EventSeq(12),
            },
        ));
        let mut v2 = updated_ch;
        v2.name = "stale-name".into();
        store.apply(EventSeq(9), Event::ChannelUpdated { channel: v2 });
        assert_eq!(store.followed_thread(root.id).unwrap().channel.name, "press");
    }

    /// Checks that downgrading `me` to Guest drops threads in unjoined public channels, decrements
    /// `unread_threads`, and blocks in-flight `threads.list` / `threads.get` answers from reviving them.
    #[test]
    fn downgrade_to_guest_drops_unjoined_threads_and_blocks_inflight_pages() {
        let (mut store, mut me, bob, general, _) = fixture(Role::Member, 2);
        let unjoined = channel_entry(ChannelKind::Public, "open").channel;
        let gen_root = msg(general.id, me.id, 1, "in general", None);
        let gen_reply = msg(general.id, bob.id, 2, "reply general", Some(gen_root.id));
        let open_root = msg(unjoined.id, me.id, 3, "in open", None);
        let open_reply = msg(unjoined.id, bob.id, 4, "reply open", Some(open_root.id));
        let extra_open_root = msg(unjoined.id, bob.id, 5, "another in open", None);
        let extra_open_reply = msg(unjoined.id, bob.id, 5, "reply another", Some(extra_open_root.id));

        assert!(store.add_threads_page(
            List::default(),
            ListOutput {
                threads: vec![
                    thread_entry(&general, gen_root.clone(), vec![gen_reply], 1, 1, false),
                    thread_entry(&unjoined, open_root.clone(), vec![open_reply.clone()], 3, 1, false),
                ],
                next: None,
                unread_threads: 2,
                seq: EventSeq(5),
            },
        ));
        assert_eq!(store.unread_threads(), 2);

        // Downgrading to Guest drops `#open`'s thread and updates `unread_threads` to 1.
        me.role = Role::Guest;
        let applied = store.apply(EventSeq(6), Event::MemberUpdated { member: me });
        assert!(applied.threads);
        assert_eq!(store.unread_threads(), 1);
        assert!(store.followed_thread(gen_root.id).is_some());
        assert!(store.followed_thread(open_root.id).is_none());

        // In-flight `threads.list` and `threads.get` answers from before the downgrade cannot
        // revive `#open`'s threads or overwrite `unread_threads`.
        assert!(store.add_threads_page(
            List::default(),
            ListOutput {
                threads: vec![thread_entry(&unjoined, extra_open_root.clone(), vec![extra_open_reply], 5, 1, false)],
                next: None,
                unread_threads: 2,
                seq: EventSeq(5),
            },
        ));
        assert!(store.followed_thread(extra_open_root.id).is_none());
        assert_eq!(store.unread_threads(), 1);
        assert!(!store.add_thread(
            unjoined.id,
            open_root.id,
            GetOutput {
                thread: Some(thread_entry(&unjoined, open_root.clone(), vec![open_reply], 3, 1, false)),
                unread_threads: 2,
                seq: EventSeq(5),
            },
        ));
        assert!(store.followed_thread(open_root.id).is_none());
        assert_eq!(store.unread_threads(), 1);

        // Subsequently leaving `#general` as a guest drops `#general`'s thread and zeros `unread_threads`.
        let left = store.apply(EventSeq(7), Event::ChannelLeft { channel: general.id });
        assert!(left.threads);
        assert!(store.followed_thread(gen_root.id).is_none());
        assert_eq!(store.unread_threads(), 0);
    }

    /// Checks that refreshing page 1 after scrolling into page 2 keeps page 2's threads and
    /// preserves the further-along pagination cursor.
    #[test]
    fn first_page_refresh_preserves_later_pages_and_cursor() {
        let (mut store, me, bob, general, _) = fixture(Role::Member, 2);
        let root1 = msg(general.id, me.id, 1, "page 2 older", None);
        let r1 = msg(general.id, bob.id, 2, "reply 1", Some(root1.id));
        let root2 = msg(general.id, me.id, 3, "page 1 newer", None);
        let r2 = msg(general.id, bob.id, 4, "reply 2", Some(root2.id));
        let root3 = msg(general.id, me.id, 6, "brand new thread", None);
        let r3 = msg(general.id, bob.id, 7, "reply 3", Some(root3.id));

        // Load page 1, then page 2 (leaving cursor at `cur2`).
        assert!(store.add_threads_page(
            List::default(),
            ListOutput {
                threads: vec![thread_entry(&general, root2.clone(), vec![r2.clone()], 3, 1, false)],
                next: Some("cur1".into()),
                unread_threads: 2,
                seq: EventSeq(5),
            },
        ));
        assert!(store.add_threads_page(
            List { cursor: Some("cur1".into()), limit: None },
            ListOutput {
                threads: vec![thread_entry(&general, root1.clone(), vec![r1], 1, 1, false)],
                next: Some("cur2".into()),
                unread_threads: 2,
                seq: EventSeq(5),
            },
        ));
        assert_eq!(store.threads_next(), Some("cur2"));
        assert_eq!(store.followed_threads().len(), 2);

        // Silent refresh of page 1 at seq 8 returns root3 + root2 with `next: Some("cur1_new")`.
        // Store must keep root1 (from page 2) and keep `cur2` instead of regressing to `cur1_new`.
        assert!(store.add_threads_page(
            List::default(),
            ListOutput {
                threads: vec![
                    thread_entry(&general, root3.clone(), vec![r3], 6, 1, false),
                    thread_entry(&general, root2, vec![r2], 3, 1, false),
                ],
                next: Some("cur1_new".into()),
                unread_threads: 3,
                seq: EventSeq(8),
            },
        ));
        assert_eq!(store.threads_next(), Some("cur2"));
        assert_eq!(store.followed_threads().len(), 3);
        assert!(store.followed_thread(root1.id).is_some());
        assert!(store.followed_thread(root3.id).is_some());
    }

    /// Checks that an unjoined public `ThreadUpdated` (even with zero unread) immediately drops
    /// cached preview text, rejects stale pre-event pages, and reloads fresh tombstoned previews.
    #[test]
    fn unjoined_public_thread_updated_drops_cached_preview_immediately() {
        let (mut store, _, bob, _, _) = fixture(Role::Member, 0);
        let design = channel_entry(ChannelKind::Public, "design").channel;
        let root = msg(design.id, bob.id, 1, "expired root secret", None);
        let old_reply = msg(design.id, bob.id, 2, "expired reply secret", Some(root.id));
        let fresh_reply = msg(design.id, bob.id, 3, "kept reply", Some(root.id));
        let old_entry = thread_entry(&design, root.clone(), vec![old_reply, fresh_reply.clone()], 3, 0, false);

        assert!(store.add_threads_page(
            List::default(),
            ListOutput { threads: vec![old_entry.clone()], next: None, unread_threads: 0, seq: EventSeq(5) },
        ));
        assert!(store.followed_thread(root.id).is_some());

        // `#design` is not in `store.channels`. Retention tombstones `root` and purges `old_reply`,
        // emitting `ThreadUpdated` with `unread: 0` because the member had already read the thread.
        let applied = store.apply(
            EventSeq(6),
            Event::ThreadUpdated {
                channel: design.id,
                thread: root.id,
                state: ThreadState { following: true, last_read: EventSeq(3), unread: 0, has_mention: false },
                unread_threads: 0,
            },
        );
        assert!(applied.threads);
        assert_eq!(applied.reload_thread, Some((design.id, root.id)));
        assert_eq!(store.stale_threads(), vec![(design.id, root.id)]);
        // Cached preview text is dropped right away, before `threads.get` completes.
        assert!(store.followed_thread(root.id).is_none());
        assert!(store.followed_threads().is_empty());

        // Late in-flight `threads.get` and `threads.list` answers snapshotted before seq 6 must
        // not put the expired root or reply text back into the store.
        assert!(store.add_thread(design.id, root.id, GetOutput { thread: Some(old_entry.clone()), unread_threads: 0, seq: EventSeq(5) },));
        assert!(store.followed_thread(root.id).is_none());
        assert!(
            store.add_threads_page(
                List::default(),
                ListOutput { threads: vec![old_entry], next: None, unread_threads: 0, seq: EventSeq(5) },
            )
        );
        assert!(store.followed_thread(root.id).is_none());

        // A fresh `threads.get` at seq 6 populates the tombstoned root and remaining reply only.
        let mut tombstoned_root = root.clone();
        tombstoned_root.text.clear();
        tombstoned_root.deleted = true;
        let fresh_entry = thread_entry(&design, tombstoned_root, vec![fresh_reply], 3, 0, false);
        assert!(store.add_thread(design.id, root.id, GetOutput { thread: Some(fresh_entry), unread_threads: 0, seq: EventSeq(6) },));
        assert!(store.stale_threads().is_empty());
        let reloaded = store.followed_thread(root.id).unwrap();
        assert!(reloaded.root.deleted);
        assert!(reloaded.root.text.is_empty());
        assert_eq!(reloaded.replies.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["kept reply"]);
    }
}
