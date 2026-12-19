//! In-memory state for a member's custom sidebar sections and built-in group preferences.
//!
//! [`SectionStore`] is pure: it performs no IO and never reads a clock. [`Store`](crate::Store)
//! owns one instance, initializes it from [`BootOutput`](rivet_core::workspace::BootOutput), and
//! routes section gateway events, RPC replies, and optimistic UI updates through it.
//!
//! Every object tracks the highest workspace [`EventSeq`] observed from the server (per custom
//! section, per section's channel list, per conversation assignment, for custom section order, and
//! per built-in group). Out-of-order HTTP replies and failed optimistic rollbacks never overwrite
//! newer server events.

use std::collections::{HashMap, HashSet};

use rivet_core::sections::{BuiltInGroup, BuiltInSection, Section, SectionMeta, SectionSort, SidebarSections};
use rivet_core::{ChannelId, EventSeq, SectionId};

/// Maps a [`BuiltInGroup`] to its fixed slot in [`SectionStore::built_in`].
const fn built_in_index(group: BuiltInGroup) -> usize {
    match group {
        BuiltInGroup::Starred => 0,
        BuiltInGroup::Channels => 1,
        BuiltInGroup::DirectMessages => 2,
    }
}

/// Snapshot captured before an optimistic conversation move so a failed `sections.moveChannel`
/// request can undo it only if no newer server event touched the conversation or sections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChannelMoveUndo {
    /// The conversation that moved.
    channel: ChannelId,
    /// Destination custom section (`None` for built-in groups).
    target: Option<SectionId>,
    /// Previous custom section (`None` if previously in built-in groups).
    prev_section: Option<SectionId>,
    /// Previous zero-based index inside `prev_section`, if any.
    prev_pos: Option<usize>,
    /// Server position for `channel` when the optimistic move started.
    started_channel_seq: EventSeq,
    /// Server position for `target`'s channel list when the optimistic move started.
    started_target_seq: EventSeq,
    /// Server position for `prev_section`'s channel list when the optimistic move started.
    started_prev_seq: EventSeq,
}

/// Pure in-memory copy of the current member's sidebar sections and built-in group settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionStore {
    /// Custom sections kept in ascending display order with dense zero-based positions.
    custom: Vec<Section>,
    /// Synced settings for Starred, Channels, and Direct messages in [`BuiltInGroup::ALL`] order.
    built_in: [BuiltInSection; 3],
    /// Event position of the `workspaces.boot` snapshot that initialized this store.
    boot_seq: EventSeq,
    /// Highest event position that changed the display order of [`Self::custom`].
    order_seq: EventSeq,
    /// Highest event position seen for each built-in group.
    built_in_seq: [EventSeq; 3],
    /// Highest event position that created or updated each custom section's metadata.
    section_seq: HashMap<SectionId, EventSeq>,
    /// Event position at which a custom section was deleted, blocking stale replies from reviving it.
    deleted_at: HashMap<SectionId, EventSeq>,
    /// Highest event position that moved or detached a conversation from a custom section.
    channel_seq: HashMap<ChannelId, EventSeq>,
    /// Highest event position that changed a custom section's channel membership or order.
    section_channels_seq: HashMap<SectionId, EventSeq>,
}

impl Default for SectionStore {
    fn default() -> Self {
        Self {
            custom: Vec::new(),
            built_in: [
                BuiltInSection::default_for(BuiltInGroup::Starred),
                BuiltInSection::default_for(BuiltInGroup::Channels),
                BuiltInSection::default_for(BuiltInGroup::DirectMessages),
            ],
            boot_seq: EventSeq(0),
            order_seq: EventSeq(0),
            built_in_seq: [EventSeq(0); 3],
            section_seq: HashMap::new(),
            deleted_at: HashMap::new(),
            channel_seq: HashMap::new(),
            section_channels_seq: HashMap::new(),
        }
    }
}

impl SectionStore {
    /// Builds a [`SectionStore`] from a `workspaces.boot` snapshot at `seq`, dropping any channel
    /// ID not in `joined` and deduplicating channel assignments so every conversation sits in at
    /// most one custom section.
    #[must_use]
    pub fn from_boot(boot: SidebarSections, joined: &HashSet<ChannelId>, seq: EventSeq) -> Self {
        let mut store = Self { boot_seq: seq, order_seq: seq, built_in_seq: [seq; 3], ..Self::default() };
        for entry in boot.built_in {
            store.built_in[built_in_index(entry.group)] = entry;
        }
        let mut custom = boot.custom;
        custom.sort_by_key(|section| (section.position, section.id));
        let mut seen_channels = HashSet::new();
        for (idx, section) in custom.iter_mut().enumerate() {
            section.position = u32::try_from(idx).unwrap_or(u32::MAX);
            section.channels.retain(|id| joined.contains(id) && seen_channels.insert(*id));
            store.section_seq.insert(section.id, seq);
            store.section_channels_seq.insert(section.id, seq);
        }
        store.custom = custom;
        store
    }

    /// Custom sections in display order.
    #[must_use]
    pub fn custom(&self) -> &[Section] {
        &self.custom
    }

    /// Looks up one custom section by ID.
    #[must_use]
    pub fn section(&self, id: SectionId) -> Option<&Section> {
        self.custom.iter().find(|section| section.id == id)
    }

    /// Returns the custom section that currently holds `channel`, if any.
    #[must_use]
    pub fn section_for(&self, channel: ChannelId) -> Option<SectionId> {
        self.custom.iter().find(|section| section.channels.contains(&channel)).map(|section| section.id)
    }

    /// Synced collapsed and sort state for one built-in group.
    #[must_use]
    pub fn built_in(&self, group: BuiltInGroup) -> BuiltInSection {
        self.built_in[built_in_index(group)]
    }

    /// Exports a [`SidebarSections`] snapshot of the current state.
    #[must_use]
    pub fn snapshot(&self) -> SidebarSections {
        SidebarSections { custom: self.custom.clone(), built_in: self.built_in.to_vec() }
    }

    /// Highest server event position known for custom section `id` (including deletion).
    #[must_use]
    pub fn section_seq(&self, id: SectionId) -> EventSeq {
        let updated = self.section_seq.get(&id).copied().unwrap_or(self.boot_seq);
        let deleted = self.deleted_at.get(&id).copied().unwrap_or(self.boot_seq);
        updated.max(deleted)
    }

    /// Highest server event position known for custom section display order.
    #[must_use]
    pub fn order_seq(&self) -> EventSeq {
        self.order_seq
    }

    /// Highest server event position known for built-in `group`.
    #[must_use]
    pub fn built_in_seq(&self, group: BuiltInGroup) -> EventSeq {
        self.built_in_seq[built_in_index(group)]
    }

    /// Highest server event position known for `channel`'s section assignment.
    #[must_use]
    pub fn channel_seq(&self, channel: ChannelId) -> EventSeq {
        self.channel_seq.get(&channel).copied().unwrap_or(self.boot_seq)
    }

    /// Highest server event position known for custom section `id`'s channel list.
    #[must_use]
    pub fn section_channels_seq(&self, id: SectionId) -> EventSeq {
        let channels = self.section_channels_seq.get(&id).copied().unwrap_or(self.boot_seq);
        let deleted = self.deleted_at.get(&id).copied().unwrap_or(self.boot_seq);
        channels.max(deleted)
    }

    /// Applies [`Event::SectionUpdated`](rivet_core::Event::SectionUpdated) or a `sections.create`
    /// / `sections.update` reply observed at `seq`.
    ///
    /// Ignored when a newer update or deletion for `meta.id` has already been seen at `>= seq`, so
    /// out-of-order HTTP replies never resurrect deleted sections or revert newer edits.
    pub fn apply_updated_at(&mut self, seq: EventSeq, meta: SectionMeta) -> bool {
        if seq <= self.section_seq(meta.id) {
            return false;
        }
        self.section_seq.insert(meta.id, seq);
        if let Some(existing) = self.custom.iter_mut().find(|section| section.id == meta.id) {
            existing.name = meta.name;
            existing.emoji = meta.emoji;
            existing.collapsed = meta.collapsed;
            existing.sort = meta.sort;
            // Preserve `self.custom`'s order so an older metadata reply cannot clobber a newer reorder.
        } else {
            let insert_at = usize::try_from(meta.position).unwrap_or(self.custom.len()).min(self.custom.len());
            self.custom.insert(insert_at, Section::from_meta(meta));
            self.renumber();
        }
        true
    }

    /// Applies [`Event::SectionDeleted`](rivet_core::Event::SectionDeleted) observed at `seq`,
    /// recording the deletion position so older replies cannot resurrect the section.
    pub fn apply_deleted_at(&mut self, seq: EventSeq, id: SectionId) -> bool {
        if seq <= self.section_seq(id) {
            return false;
        }
        self.deleted_at.insert(id, seq);
        self.order_seq = self.order_seq.max(seq);
        self.section_channels_seq.insert(id, self.section_channels_seq(id).max(seq));
        let Some(pos) = self.custom.iter().position(|section| section.id == id) else {
            return false;
        };
        let removed = self.custom.remove(pos);
        for channel in removed.channels {
            self.channel_seq.insert(channel, self.channel_seq(channel).max(seq));
        }
        self.renumber();
        true
    }

    /// Applies [`Event::SectionsReordered`](rivet_core::Event::SectionsReordered) or a
    /// `sections.reorder` reply observed at `seq`.
    ///
    /// Ignored when a newer reorder or section deletion has already been seen at `>= seq`.
    pub fn apply_reordered_at(&mut self, seq: EventSeq, order: &[SectionId]) -> bool {
        if seq <= self.order_seq {
            return false;
        }
        self.order_seq = seq;
        self.reorder_custom(order);
        true
    }

    /// Applies [`Event::SectionChannelMoved`](rivet_core::Event::SectionChannelMoved) or a
    /// `sections.moveChannel` reply observed at `seq`.
    ///
    /// Ignored when a newer move, channel removal, section reorder, or section deletion has already
    /// been seen at `>= seq`. `is_joined` filters channel IDs so a channel the member is no longer
    /// in never appears in a section.
    pub fn apply_channel_moved_at(
        &mut self,
        seq: EventSeq,
        channel: ChannelId,
        section: Option<SectionId>,
        order: &[ChannelId],
        is_joined: impl Fn(ChannelId) -> bool,
    ) -> bool {
        if seq <= self.channel_seq(channel) {
            return false;
        }
        if let Some(target_id) = section {
            if seq <= self.section_channels_seq(target_id) {
                return false;
            }
            if !is_joined(channel) {
                return false;
            }
        }

        let old_section = self.section_for(channel);
        self.channel_seq.insert(channel, seq);
        if let Some(old_id) = old_section
            && Some(old_id) != section
        {
            self.section_channels_seq.insert(old_id, self.section_channels_seq(old_id).max(seq));
            self.remove_channel(channel);
        }

        let Some(target_id) = section else {
            return old_section.is_some();
        };

        let Some(target_idx) = self.custom.iter().position(|s| s.id == target_id) else {
            return old_section.is_some();
        };
        self.section_channels_seq.insert(target_id, seq);
        let mut seen = HashSet::with_capacity(order.len() + 1);
        let mut next_channels = Vec::with_capacity(order.len());
        for &id in order {
            if !is_joined(id) || !seen.insert(id) {
                continue;
            }
            // Never pull another conversation out of a different section or over a newer move.
            if id != channel && (self.channel_seq(id) > seq || self.section_for(id).is_some_and(|owner| owner != target_id)) {
                continue;
            }
            next_channels.push(id);
        }
        if !next_channels.contains(&channel) {
            next_channels.push(channel);
        }
        for &id in &next_channels {
            self.channel_seq.insert(id, self.channel_seq(id).max(seq));
        }
        self.custom[target_idx].channels = next_channels;
        true
    }

    /// Applies [`Event::BuiltInSectionUpdated`](rivet_core::Event::BuiltInSectionUpdated) or a
    /// `sections.updateBuiltIn` reply observed at `seq`.
    ///
    /// Ignored when a newer update for `section.group` has already been seen at `>= seq`.
    pub fn apply_built_in_updated_at(&mut self, seq: EventSeq, section: BuiltInSection) -> bool {
        let idx = built_in_index(section.group);
        if seq <= self.built_in_seq[idx] {
            return false;
        }
        self.built_in_seq[idx] = seq;
        self.built_in[idx] = section;
        true
    }

    /// Removes `channel` from whichever custom section currently contains it and records `seq` so
    /// older replies cannot add it back.
    pub fn remove_channel_at(&mut self, seq: EventSeq, channel: ChannelId) -> bool {
        self.channel_seq.insert(channel, self.channel_seq(channel).max(seq));
        if let Some(old_id) = self.section_for(channel) {
            self.section_channels_seq.insert(old_id, self.section_channels_seq(old_id).max(seq));
        }
        self.remove_channel(channel)
    }

    /// Removes `channel` from whichever custom section currently contains it without advancing
    /// sequence numbers.
    pub fn remove_channel(&mut self, channel: ChannelId) -> bool {
        let mut removed = false;
        for section in &mut self.custom {
            let before = section.channels.len();
            section.channels.retain(|&id| id != channel);
            if section.channels.len() != before {
                removed = true;
            }
        }
        removed
    }

    // Optimistic local helpers for immediate UI updates and sequence-guarded rollback on refusal.

    /// Optimistically updates a custom section's fields in place without advancing its server
    /// sequence number, returning the previous metadata and starting sequence position for rollback.
    pub fn set_local_section(
        &mut self,
        id: SectionId,
        name: Option<String>,
        emoji: Option<Option<String>>,
        collapsed: Option<bool>,
        sort: Option<SectionSort>,
    ) -> Option<(SectionMeta, EventSeq)> {
        let started_at = self.section_seq(id);
        let section = self.custom.iter_mut().find(|section| section.id == id)?;
        let previous = section.meta();
        if let Some(name) = name {
            section.name = name;
        }
        if let Some(emoji) = emoji {
            section.emoji = emoji;
        }
        if let Some(collapsed) = collapsed {
            section.collapsed = collapsed;
        }
        if let Some(sort) = sort {
            section.sort = sort;
        }
        Some((previous, started_at))
    }

    /// Undoes a failed optimistic custom-section edit only if no newer server event has updated or
    /// deleted `id` since `started_at`.
    pub fn rollback_section(
        &mut self,
        id: SectionId,
        started_at: EventSeq,
        name: Option<(&str, String)>,
        emoji: Option<(Option<&str>, Option<String>)>,
        collapsed: Option<(bool, bool)>,
        sort: Option<(SectionSort, SectionSort)>,
    ) -> bool {
        if self.section_seq(id) > started_at {
            return false;
        }
        let Some(section) = self.custom.iter_mut().find(|section| section.id == id) else {
            return false;
        };
        let mut changed = false;
        if let Some((expected, previous)) = name
            && section.name == expected
        {
            section.name = previous;
            changed = true;
        }
        if let Some((expected, previous)) = emoji
            && section.emoji.as_deref() == expected
        {
            section.emoji = previous;
            changed = true;
        }
        if let Some((expected, previous)) = collapsed
            && section.collapsed == expected
        {
            section.collapsed = previous;
            changed = true;
        }
        if let Some((expected, previous)) = sort
            && section.sort == expected
        {
            section.sort = previous;
            changed = true;
        }
        changed
    }

    /// Optimistically removes custom section `id` without recording a server deletion position,
    /// returning the removed section and its starting sequence position for rollback.
    pub fn delete_section_local(&mut self, id: SectionId) -> Option<(Section, EventSeq)> {
        let started_at = self.section_seq(id);
        let pos = self.custom.iter().position(|section| section.id == id)?;
        let removed = self.custom.remove(pos);
        self.renumber();
        Some((removed, started_at))
    }

    /// Restores a section after a failed delete only if no newer server event has deleted or
    /// updated it since `started_at`, filtering out channels that left or moved elsewhere.
    pub fn rollback_deleted(&mut self, mut removed: Section, started_at: EventSeq, is_joined: impl Fn(ChannelId) -> bool) -> bool {
        if self.section_seq(removed.id) > started_at || self.custom.iter().any(|existing| existing.id == removed.id) {
            return false;
        }
        removed.channels.retain(|&ch| is_joined(ch) && self.section_for(ch).is_none() && self.channel_seq(ch) <= started_at);
        let insert_at = usize::try_from(removed.position).unwrap_or(self.custom.len()).min(self.custom.len());
        self.custom.insert(insert_at, removed);
        self.renumber();
        true
    }

    /// Optimistically reorders custom sections locally without advancing `order_seq`, returning the
    /// previous order and starting sequence position for rollback.
    pub fn reorder_local(&mut self, order: &[SectionId]) -> (Vec<SectionId>, EventSeq) {
        let started_at = self.order_seq;
        let previous: Vec<SectionId> = self.custom.iter().map(|s| s.id).collect();
        self.reorder_custom(order);
        (previous, started_at)
    }

    /// Undoes a failed optimistic custom-section reorder only if no newer server reorder or delete
    /// arrived since `started_at` and no newer local reorder replaced `sent_order`.
    pub fn rollback_reordered(&mut self, sent_order: &[SectionId], previous_order: &[SectionId], started_at: EventSeq) -> bool {
        if self.order_seq > started_at {
            return false;
        }
        let current: Vec<SectionId> = self.custom.iter().map(|s| s.id).collect();
        if current != sent_order {
            return false;
        }
        self.reorder_custom(previous_order);
        true
    }

    /// Optimistically moves `channel` to `target` (at optional `position`), returning a
    /// [`ChannelMoveUndo`] token for sequence-guarded rollback, or `None` when the target section
    /// does not exist or `channel` is already in that exact place.
    pub fn move_channel_local(
        &mut self,
        channel: ChannelId,
        target: Option<SectionId>,
        position: Option<usize>,
    ) -> Option<ChannelMoveUndo> {
        if let Some(target_id) = target
            && !self.custom.iter().any(|section| section.id == target_id)
        {
            return None;
        }
        let prev_section = self.section_for(channel);
        let prev_pos = prev_section.and_then(|sid| self.section(sid)?.channels.iter().position(|&id| id == channel));

        // Choosing the section a conversation is already in without an explicit new slot is a no-op.
        if prev_section == target {
            let pos = position?;
            if let (Some(target_id), Some(cur_pos)) = (target, prev_pos) {
                let max_idx = self.section(target_id).map_or(0, |s| s.channels.len().saturating_sub(1));
                if pos.min(max_idx) == cur_pos {
                    return None;
                }
            }
        }

        let undo = ChannelMoveUndo {
            channel,
            target,
            prev_section,
            prev_pos,
            started_channel_seq: self.channel_seq(channel),
            started_target_seq: target.map_or(self.boot_seq, |sid| self.section_channels_seq(sid)),
            started_prev_seq: prev_section.map_or(self.boot_seq, |sid| self.section_channels_seq(sid)),
        };

        self.place_channel_local(channel, target, position);
        Some(undo)
    }

    /// Undoes a failed optimistic conversation move only if no newer server event touched the
    /// conversation or either section since the move started.
    pub fn rollback_channel_move(&mut self, undo: ChannelMoveUndo) -> bool {
        if self.channel_seq(undo.channel) > undo.started_channel_seq {
            return false;
        }
        if undo.target.is_some_and(|sid| self.section_channels_seq(sid) > undo.started_target_seq) {
            return false;
        }
        if undo.prev_section.is_some_and(|sid| self.section_channels_seq(sid) > undo.started_prev_seq || self.section(sid).is_none()) {
            return false;
        }
        if self.section_for(undo.channel) != undo.target {
            return false;
        }
        self.place_channel_local(undo.channel, undo.prev_section, undo.prev_pos);
        true
    }

    /// Optimistically sets a built-in group's collapsed state or sort order without advancing its
    /// server sequence position, returning the previous state and starting sequence position.
    pub fn set_local_built_in(
        &mut self,
        group: BuiltInGroup,
        collapsed: Option<bool>,
        sort: Option<SectionSort>,
    ) -> (BuiltInSection, EventSeq) {
        let idx = built_in_index(group);
        let started_at = self.built_in_seq[idx];
        let slot = &mut self.built_in[idx];
        let previous = *slot;
        if let Some(collapsed) = collapsed {
            slot.collapsed = collapsed;
        }
        if let Some(sort) = sort {
            slot.sort = sort;
        }
        (previous, started_at)
    }

    /// Undoes a failed optimistic built-in group edit only if no newer server event updated `group`
    /// since `started_at`.
    pub fn rollback_built_in(
        &mut self,
        group: BuiltInGroup,
        started_at: EventSeq,
        collapsed: Option<(bool, bool)>,
        sort: Option<(SectionSort, SectionSort)>,
    ) -> bool {
        let idx = built_in_index(group);
        if self.built_in_seq[idx] > started_at {
            return false;
        }
        let slot = &mut self.built_in[idx];
        let mut changed = false;
        if let Some((expected, previous)) = collapsed
            && slot.collapsed == expected
        {
            slot.collapsed = previous;
            changed = true;
        }
        if let Some((expected, previous)) = sort
            && slot.sort == expected
        {
            slot.sort = previous;
            changed = true;
        }
        changed
    }

    /// Places `channel` into `target` at optional `position` without modifying sequence numbers.
    fn place_channel_local(&mut self, channel: ChannelId, target: Option<SectionId>, position: Option<usize>) {
        self.remove_channel(channel);
        if let Some(target_id) = target
            && let Some(section) = self.custom.iter_mut().find(|s| s.id == target_id)
        {
            let idx = position.map_or(section.channels.len(), |p| p.min(section.channels.len()));
            section.channels.insert(idx, channel);
        }
    }

    /// Arranges [`Self::custom`] according to `order`, keeping any unlisted sections at the end in
    /// their existing relative order.
    fn reorder_custom(&mut self, order: &[SectionId]) {
        let mut remaining = std::mem::take(&mut self.custom);
        let mut next = Vec::with_capacity(remaining.len());
        for &id in order {
            if let Some(idx) = remaining.iter().position(|section| section.id == id) {
                next.push(remaining.remove(idx));
            }
        }
        next.extend(remaining);
        self.custom = next;
        self.renumber();
    }

    /// Updates each custom section's `position` field to match its index in [`Self::custom`].
    fn renumber(&mut self) {
        for (idx, section) in self.custom.iter_mut().enumerate() {
            section.position = u32::try_from(idx).unwrap_or(u32::MAX);
        }
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for [`SectionStore`] boot loading, event replay, channel removal, out-of-order
    //! reply protection, and sequence-guarded rollback.

    use jiff::Timestamp;
    use rivet_core::channel::{Channel, ChannelEntry, ChannelKind, Membership};
    use rivet_core::member::Member;
    use rivet_core::sections::{BuiltInGroup, BuiltInSection, Section, SectionMeta, SectionSort, SidebarSections};
    use rivet_core::workspace::{BootOutput, Role, Workspace};
    use rivet_core::{ChannelId, Event, EventSeq, MemberId, OrgId, SectionId, WorkspaceId};

    use crate::Store;

    /// Builds a test [`Store`] containing `channels` and initial `sections` at sequence 10.
    fn make_store(channels: Vec<ChannelEntry>, sections: SidebarSections) -> Store {
        let now = Timestamp::from_second(1_700_000_000).expect("valid timestamp");
        let me = Member {
            guest_expires_at: None,
            id: MemberId::new(),
            display_name: "Ada".into(),
            full_name: "Ada Lovelace".into(),
            title: String::new(),
            pronouns: String::new(),
            phone: String::new(),
            time_zone: None,
            status: None,
            paused_until: None,
            dnd_schedule: None,
            role: Role::Member,
            deactivated: false,
            joined_at: now,
        };
        let boot = BootOutput {
            unread_threads: 0,
            followed_threads: Vec::new(),
            workspace: Workspace {
                icon_file: None,
                settings: Default::default(),
                id: WorkspaceId::new(),
                org_id: OrgId::new(),
                name: "Acme".into(),
                slug: "acme".into(),
                created_at: now,
            },
            me: me.id,
            away: false,
            members: vec![me],
            channels,
            sections,
            groups: Vec::new(),
            seq: EventSeq(10),
        };
        Store::new(boot).expect("valid boot")
    }

    /// Builds a public channel entry for testing.
    fn public_channel(name: &str) -> ChannelEntry {
        ChannelEntry {
            channel: Channel {
                id: ChannelId::new(),
                kind: ChannelKind::Public,
                name: name.into(),
                topic: String::new(),
                purpose: String::new(),
                created_by: None,
                created_at: Timestamp::from_second(1_700_000_000).expect("valid timestamp"),
                archived: false,
                is_default: false,
                member_count: 2,
                dm_members: Vec::new(),
                last_seq: EventSeq(10),
            },
            membership: Membership { last_read: EventSeq(10), mentions: 0, muted: false, starred: false },
        }
    }

    /// Checks that `Store::new` drops unjoined channels from booted sections and respects built-in
    /// group settings.
    #[test]
    fn boot_filters_unjoined_channels_and_loads_built_in_groups() {
        let ch1 = public_channel("general");
        let unjoined = ChannelId::new();
        let sec = Section {
            id: SectionId::new(),
            name: "Work".into(),
            emoji: Some("rocket".into()),
            position: 0,
            collapsed: true,
            sort: SectionSort::Manual,
            channels: vec![ch1.channel.id, unjoined],
        };
        let sections = SidebarSections {
            custom: vec![sec.clone()],
            built_in: vec![BuiltInSection { group: BuiltInGroup::Channels, collapsed: true, sort: SectionSort::Recent }],
        };
        let store = make_store(vec![ch1.clone()], sections);
        let loaded = store.sections().section(sec.id).expect("section loaded");
        assert_eq!(loaded.channels, vec![ch1.channel.id]);
        assert_eq!(
            store.sections().built_in(BuiltInGroup::Channels),
            BuiltInSection { group: BuiltInGroup::Channels, collapsed: true, sort: SectionSort::Recent }
        );
        assert_eq!(store.sections().built_in(BuiltInGroup::DirectMessages), BuiltInSection::default_for(BuiltInGroup::DirectMessages));
    }

    /// Checks all five section gateway events and channel removal cleanup in [`Store::apply`].
    #[test]
    fn gateway_events_update_reorder_move_and_clean_up_on_leave() {
        let c1 = public_channel("alpha");
        let c2 = public_channel("beta");
        let c3 = public_channel("gamma");
        let (id1, id2, id3) = (c1.channel.id, c2.channel.id, c3.channel.id);
        let mut store = make_store(vec![c1, c2, c3], SidebarSections::default());

        let s1 = SectionId::new();
        let s2 = SectionId::new();

        // Create two custom sections via gateway events.
        let applied = store.apply(
            EventSeq(11),
            Event::SectionUpdated {
                section: SectionMeta {
                    id: s1,
                    name: "Launch".into(),
                    emoji: Some("rocket".into()),
                    position: 0,
                    collapsed: false,
                    sort: SectionSort::Manual,
                },
            },
        );
        assert!(applied.applied && applied.sections);

        store.apply(
            EventSeq(12),
            Event::SectionUpdated {
                section: SectionMeta {
                    id: s2,
                    name: "Design".into(),
                    emoji: None,
                    position: 1,
                    collapsed: false,
                    sort: SectionSort::Alphabetical,
                },
            },
        );

        // Move channels into s1, reorder within s1, then move one to s2.
        store.apply(EventSeq(13), Event::SectionChannelMoved { channel: id1, section: Some(s1), order: vec![id1] });
        store.apply(EventSeq(14), Event::SectionChannelMoved { channel: id2, section: Some(s1), order: vec![id2, id1] });
        assert_eq!(store.sections().section(s1).expect("s1").channels, vec![id2, id1]);

        // Unjoined channel IDs in a move event are never exposed.
        let unknown = ChannelId::new();
        store.apply(EventSeq(15), Event::SectionChannelMoved { channel: id1, section: Some(s2), order: vec![id1, unknown] });
        assert_eq!(store.sections().section(s1).expect("s1").channels, vec![id2]);
        assert_eq!(store.sections().section(s2).expect("s2").channels, vec![id1]);

        // Reorder custom sections: [s2, s1].
        store.apply(EventSeq(16), Event::SectionsReordered { order: vec![s2, s1] });
        let order: Vec<SectionId> = store.sections().custom().iter().map(|s| s.id).collect();
        assert_eq!(order, vec![s2, s1]);
        assert_eq!(store.sections().section(s2).expect("s2").position, 0);
        assert_eq!(store.sections().section(s1).expect("s1").position, 1);

        // Built-in group update.
        let built = BuiltInSection { group: BuiltInGroup::Starred, collapsed: true, sort: SectionSort::Recent };
        let applied = store.apply(EventSeq(17), Event::BuiltInSectionUpdated { section: built });
        assert!(applied.sections);
        assert_eq!(store.sections().built_in(BuiltInGroup::Starred), built);

        // Leaving a channel removes it from its section automatically.
        store.apply(EventSeq(18), Event::ChannelLeft { channel: id2 });
        assert!(store.sections().section(s1).expect("s1").channels.is_empty());

        // Deleting a section returns its remaining channels to built-in groups.
        store.apply(EventSeq(19), Event::SectionDeleted { section: s2 });
        assert!(store.sections().section(s2).is_none());
        assert_eq!(store.sections().section_for(id1), None);
        assert_eq!(store.sections().section(s1).expect("s1").position, 0);
        assert_eq!(store.sections().section_for(id3), None);
    }

    /// Checks optimistic local moves, edits, deletes, and clean rollback when no newer event arrived.
    #[test]
    fn optimistic_updates_and_rollbacks_restore_previous_state() {
        let c1 = public_channel("alpha");
        let c2 = public_channel("beta");
        let s1 = SectionId::new();
        let initial = SidebarSections {
            custom: vec![Section {
                id: s1,
                name: "Projects".into(),
                emoji: None,
                position: 0,
                collapsed: false,
                sort: SectionSort::Manual,
                channels: vec![c1.channel.id, c2.channel.id],
            }],
            built_in: Vec::new(),
        };
        let mut store = make_store(vec![c1.clone(), c2.clone()], initial);

        // Optimistic move and rollback.
        let undo = store.sections_mut().move_channel_local(c2.channel.id, Some(s1), Some(0)).expect("valid move");
        assert_eq!(store.sections().section(s1).expect("s1").channels, vec![c2.channel.id, c1.channel.id]);
        assert!(store.sections_mut().rollback_channel_move(undo));
        assert_eq!(store.sections().section(s1).expect("s1").channels, vec![c1.channel.id, c2.channel.id]);

        // Choosing the current section without an explicit slot is a no-op and preserves manual order.
        assert!(store.sections_mut().move_channel_local(c1.channel.id, Some(s1), None).is_none());
        assert_eq!(store.sections().section(s1).expect("s1").channels, vec![c1.channel.id, c2.channel.id]);

        // Optimistic delete and restore.
        let (removed, started) = store.sections_mut().delete_section_local(s1).expect("removed");
        assert!(store.sections().custom().is_empty());
        assert!(store.sections_mut().rollback_deleted(removed, started, |_| true));
        assert_eq!(store.sections().section(s1).expect("restored").channels, vec![c1.channel.id, c2.channel.id]);
    }

    /// A delete event followed by an older update or move reply must never resurrect the deleted
    /// section or pull a conversation back into it.
    #[test]
    fn old_reply_after_delete_event_never_resurrects_section() {
        let c1 = public_channel("alpha");
        let s1 = SectionId::new();
        let initial = SidebarSections {
            custom: vec![Section {
                id: s1,
                name: "Projects".into(),
                emoji: None,
                position: 0,
                collapsed: false,
                sort: SectionSort::Manual,
                channels: vec![c1.channel.id],
            }],
            built_in: Vec::new(),
        };
        let mut store = make_store(vec![c1.clone()], initial);

        // Another device deletes s1 at seq 12.
        store.apply(EventSeq(12), Event::SectionDeleted { section: s1 });
        assert!(store.sections().section(s1).is_none());
        assert_eq!(store.sections().section_for(c1.channel.id), None);

        // A late reply to an earlier `sections.update` (seq 11) arrives after the delete event.
        let stale_meta = SectionMeta {
            id: s1,
            name: "Renamed before delete".into(),
            emoji: Some("rocket".into()),
            position: 0,
            collapsed: true,
            sort: SectionSort::Manual,
        };
        assert!(!store.sections_mut().apply_updated_at(EventSeq(11), stale_meta));
        assert!(store.sections().section(s1).is_none(), "late update reply must not resurrect deleted section");

        // A late `sections.moveChannel` reply from seq 11 targeting the deleted section is also ignored.
        assert!(!store.sections_mut().apply_channel_moved_at(EventSeq(11), c1.channel.id, Some(s1), &[c1.channel.id], |_| true));
        assert_eq!(store.sections().section_for(c1.channel.id), None);
    }

    /// Newer reorder, channel-move, and built-in group events must never be overwritten by older
    /// HTTP replies.
    #[test]
    fn old_replies_cannot_overwrite_newer_order_move_or_built_in_events() {
        let c1 = public_channel("alpha");
        let c2 = public_channel("beta");
        let (id1, id2) = (c1.channel.id, c2.channel.id);
        let s1 = SectionId::new();
        let s2 = SectionId::new();
        let initial = SidebarSections {
            custom: vec![
                Section {
                    id: s1,
                    name: "One".into(),
                    emoji: None,
                    position: 0,
                    collapsed: false,
                    sort: SectionSort::Manual,
                    channels: vec![id1, id2],
                },
                Section {
                    id: s2,
                    name: "Two".into(),
                    emoji: None,
                    position: 1,
                    collapsed: false,
                    sort: SectionSort::Manual,
                    channels: Vec::new(),
                },
            ],
            built_in: Vec::new(),
        };
        let mut store = make_store(vec![c1, c2], initial);

        // Newer reorder event at seq 15 puts [s2, s1]; late reply from seq 12 with [s1, s2] is ignored.
        store.apply(EventSeq(15), Event::SectionsReordered { order: vec![s2, s1] });
        assert!(!store.sections_mut().apply_reordered_at(EventSeq(12), &[s1, s2]));
        let order: Vec<SectionId> = store.sections().custom().iter().map(|s| s.id).collect();
        assert_eq!(order, vec![s2, s1]);

        // Newer move event at seq 16 moves id1 to s2; late reply from seq 13 with [id2, id1] in s1 is ignored.
        store.apply(EventSeq(16), Event::SectionChannelMoved { channel: id1, section: Some(s2), order: vec![id1] });
        assert!(!store.sections_mut().apply_channel_moved_at(EventSeq(13), id2, Some(s1), &[id2, id1], |_| true));
        assert_eq!(store.sections().section_for(id1), Some(s2));
        assert_eq!(store.sections().section(s1).expect("s1").channels, vec![id2]);

        // Newer built-in event at seq 17 collapses Channels with Recent sort; late reply from seq 14 is ignored.
        let newer_built = BuiltInSection { group: BuiltInGroup::Channels, collapsed: true, sort: SectionSort::Recent };
        store.apply(EventSeq(17), Event::BuiltInSectionUpdated { section: newer_built });
        let stale_built = BuiltInSection { group: BuiltInGroup::Channels, collapsed: false, sort: SectionSort::Alphabetical };
        assert!(!store.sections_mut().apply_built_in_updated_at(EventSeq(14), stale_built));
        assert_eq!(store.sections().built_in(BuiltInGroup::Channels), newer_built);
    }

    /// Rolling back a failed optimistic edit, delete, reorder, move, or built-in update must never
    /// undo a newer server event that arrived while the failed request was in flight.
    #[test]
    fn failed_change_after_newer_event_does_not_overwrite_newer_state() {
        let c1 = public_channel("alpha");
        let c2 = public_channel("beta");
        let (id1, id2) = (c1.channel.id, c2.channel.id);
        let s1 = SectionId::new();
        let s2 = SectionId::new();
        let initial = SidebarSections {
            custom: vec![
                Section {
                    id: s1,
                    name: "Hardware".into(),
                    emoji: None,
                    position: 0,
                    collapsed: false,
                    sort: SectionSort::Manual,
                    channels: vec![id1, id2],
                },
                Section {
                    id: s2,
                    name: "Ops".into(),
                    emoji: None,
                    position: 1,
                    collapsed: false,
                    sort: SectionSort::Alphabetical,
                    channels: Vec::new(),
                },
            ],
            built_in: Vec::new(),
        };
        let mut store = make_store(vec![c1, c2], initial);

        // 1. Optimistic collapse on s1 starts at seq 10; another device updates s1 at seq 11
        // (including collapsing it and renaming it); local call then fails -> must NOT uncollapse!
        let (prev_meta, started_s1) = store.sections_mut().set_local_section(s1, None, None, Some(true), None).expect("s1");
        store.apply(
            EventSeq(11),
            Event::SectionUpdated {
                section: SectionMeta {
                    id: s1,
                    name: "Firmware".into(),
                    emoji: None,
                    position: 0,
                    collapsed: true,
                    sort: SectionSort::Manual,
                },
            },
        );
        assert!(!store.sections_mut().rollback_section(s1, started_s1, None, None, Some((true, prev_meta.collapsed)), None));
        assert!(store.sections().section(s1).expect("s1").collapsed);
        assert_eq!(store.sections().section(s1).expect("s1").name, "Firmware");

        // 2. Optimistic reorder starts at seq 10; another device reorders to [s2, s1] at seq 12;
        // local call fails -> must NOT revert to [s1, s2].
        let (prev_order, started_order) = store.sections_mut().reorder_local(&[s2, s1]);
        store.apply(EventSeq(12), Event::SectionsReordered { order: vec![s2, s1] });
        assert!(!store.sections_mut().rollback_reordered(&[s2, s1], &prev_order, started_order));
        let order: Vec<SectionId> = store.sections().custom().iter().map(|s| s.id).collect();
        assert_eq!(order, vec![s2, s1]);

        // 3. Optimistic channel move starts at seq 10; another device moves id1 to s2 at seq 13;
        // local call fails -> must NOT move id1 back to s1.
        let move_undo = store.sections_mut().move_channel_local(id1, Some(s2), None).expect("move");
        store.apply(EventSeq(13), Event::SectionChannelMoved { channel: id1, section: Some(s2), order: vec![id1] });
        assert!(!store.sections_mut().rollback_channel_move(move_undo));
        assert_eq!(store.sections().section_for(id1), Some(s2));

        // 4. Optimistic built-in collapse starts at seq 10; another device sets it at seq 14;
        // local call fails -> must NOT revert.
        let (prev_built, started_built) = store.sections_mut().set_local_built_in(BuiltInGroup::Channels, Some(true), None);
        store.apply(
            EventSeq(14),
            Event::BuiltInSectionUpdated {
                section: BuiltInSection { group: BuiltInGroup::Channels, collapsed: true, sort: SectionSort::Recent },
            },
        );
        assert!(!store.sections_mut().rollback_built_in(BuiltInGroup::Channels, started_built, Some((true, prev_built.collapsed)), None));
        assert!(store.sections().built_in(BuiltInGroup::Channels).collapsed);

        // 5. Optimistic delete on s2 starts at seq 10; another device deletes s2 at seq 15;
        // local delete fails (NotFound) -> must NOT resurrect s2.
        let (removed, started_del) = store.sections_mut().delete_section_local(s2).expect("s2");
        store.apply(EventSeq(15), Event::SectionDeleted { section: s2 });
        assert!(!store.sections_mut().rollback_deleted(removed, started_del, |_| true));
        assert!(store.sections().section(s2).is_none());
    }
}
