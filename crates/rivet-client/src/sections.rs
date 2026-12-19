//! In-memory state for a member's custom sidebar sections and built-in group preferences.
//!
//! [`SectionStore`] is pure: it performs no IO and never reads a clock. [`Store`](crate::Store)
//! owns one instance, initializes it from [`BootOutput`](rivet_core::workspace::BootOutput), and
//! routes section gateway events and optimistic UI updates through it.

use std::collections::HashSet;

use rivet_core::sections::{BuiltInGroup, BuiltInSection, Section, SectionMeta, SectionSort, SidebarSections};
use rivet_core::{ChannelId, SectionId};

/// Maps a [`BuiltInGroup`] to its fixed slot in [`SectionStore::built_in`].
const fn built_in_index(group: BuiltInGroup) -> usize {
    match group {
        BuiltInGroup::Starred => 0,
        BuiltInGroup::Channels => 1,
        BuiltInGroup::DirectMessages => 2,
    }
}

/// Pure in-memory copy of the current member's sidebar sections and built-in group settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionStore {
    /// Custom sections kept in ascending display order with dense zero-based positions.
    custom: Vec<Section>,
    /// Synced settings for Starred, Channels, and Direct messages in [`BuiltInGroup::ALL`] order.
    built_in: [BuiltInSection; 3],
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
        }
    }
}

impl SectionStore {
    /// Builds a [`SectionStore`] from a `workspaces.boot` snapshot, dropping any channel ID not in
    /// `joined` and deduplicating channel assignments so every conversation sits in at most one
    /// custom section.
    #[must_use]
    pub fn from_boot(boot: SidebarSections, joined: &HashSet<ChannelId>) -> Self {
        let mut store = Self::default();
        for entry in boot.built_in {
            store.built_in[built_in_index(entry.group)] = entry;
        }
        let mut custom = boot.custom;
        custom.sort_by_key(|section| (section.position, section.id));
        let mut seen_channels = HashSet::new();
        for (idx, section) in custom.iter_mut().enumerate() {
            section.position = u32::try_from(idx).unwrap_or(u32::MAX);
            section.channels.retain(|id| joined.contains(id) && seen_channels.insert(*id));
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

    /// Applies [`Event::SectionUpdated`](rivet_core::Event::SectionUpdated), inserting a new custom
    /// section or updating an existing one's metadata while keeping its channels.
    pub fn apply_updated(&mut self, meta: SectionMeta) {
        if let Some(existing) = self.custom.iter_mut().find(|section| section.id == meta.id) {
            existing.name = meta.name;
            existing.emoji = meta.emoji;
            existing.position = meta.position;
            existing.collapsed = meta.collapsed;
            existing.sort = meta.sort;
        } else {
            let insert_at = usize::try_from(meta.position).unwrap_or(self.custom.len()).min(self.custom.len());
            self.custom.insert(insert_at, Section::from_meta(meta));
        }
        self.renumber();
    }

    /// Applies [`Event::SectionDeleted`](rivet_core::Event::SectionDeleted), removing the section
    /// and compacting positions of later sections.
    pub fn apply_deleted(&mut self, id: SectionId) -> Option<Section> {
        let pos = self.custom.iter().position(|section| section.id == id)?;
        let removed = self.custom.remove(pos);
        self.renumber();
        Some(removed)
    }

    /// Applies [`Event::SectionsReordered`](rivet_core::Event::SectionsReordered), arranging known
    /// sections in `order` and keeping any others at the end in their existing relative order.
    pub fn apply_reordered(&mut self, order: &[SectionId]) {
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

    /// Applies [`Event::SectionChannelMoved`](rivet_core::Event::SectionChannelMoved), removing
    /// `channel` from any previous custom section and updating the target section's manual order.
    ///
    /// `is_joined` filters channel IDs so a channel the member is no longer in never appears in a
    /// section.
    pub fn apply_channel_moved(
        &mut self,
        channel: ChannelId,
        section: Option<SectionId>,
        order: &[ChannelId],
        is_joined: impl Fn(ChannelId) -> bool,
    ) {
        self.remove_channel(channel);
        let Some(target_id) = section else { return };
        if !is_joined(channel) {
            return;
        }
        if let Some(target) = self.custom.iter_mut().find(|s| s.id == target_id) {
            let mut seen = HashSet::with_capacity(order.len());
            target.channels = order.iter().copied().filter(|&id| is_joined(id) && seen.insert(id)).collect();
            if !target.channels.contains(&channel) {
                target.channels.push(channel);
            }
        }
    }

    /// Applies [`Event::BuiltInSectionUpdated`](rivet_core::Event::BuiltInSectionUpdated).
    pub fn apply_built_in_updated(&mut self, section: BuiltInSection) {
        self.built_in[built_in_index(section.group)] = section;
    }

    /// Removes `channel` from whichever custom section currently contains it.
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

    // Optimistic local helpers for immediate UI updates and rollback on server refusal.

    /// Optimistically updates a custom section's fields in place, returning the previous metadata.
    pub fn set_local_section(
        &mut self,
        id: SectionId,
        name: Option<String>,
        emoji: Option<Option<String>>,
        collapsed: Option<bool>,
        sort: Option<SectionSort>,
    ) -> Option<SectionMeta> {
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
        Some(previous)
    }

    /// Restores a deleted section at its previous position when a delete call fails.
    pub fn restore_section(&mut self, section: Section) {
        if self.custom.iter().any(|existing| existing.id == section.id) {
            return;
        }
        let insert_at = usize::try_from(section.position).unwrap_or(self.custom.len()).min(self.custom.len());
        self.custom.insert(insert_at, section);
        self.renumber();
    }

    /// Optimistically moves `channel` to `target` (at optional `position`), returning the previous
    /// `(section, position)` so the caller can roll back if the server refuses.
    pub fn move_channel_local(
        &mut self,
        channel: ChannelId,
        target: Option<SectionId>,
        position: Option<usize>,
    ) -> Option<(Option<SectionId>, Option<usize>)> {
        if let Some(target_id) = target
            && !self.custom.iter().any(|section| section.id == target_id)
        {
            return None;
        }
        let prev_section = self.section_for(channel);
        let prev_pos = prev_section.and_then(|sid| self.section(sid)?.channels.iter().position(|&id| id == channel));

        self.remove_channel(channel);
        if let Some(target_id) = target
            && let Some(section) = self.custom.iter_mut().find(|s| s.id == target_id)
        {
            let idx = position.map_or(section.channels.len(), |p| p.min(section.channels.len()));
            section.channels.insert(idx, channel);
        }
        Some((prev_section, prev_pos))
    }

    /// Optimistically sets a built-in group's collapsed state or sort order, returning the previous
    /// settings for rollback.
    pub fn set_local_built_in(&mut self, group: BuiltInGroup, collapsed: Option<bool>, sort: Option<SectionSort>) -> BuiltInSection {
        let slot = &mut self.built_in[built_in_index(group)];
        let previous = *slot;
        if let Some(collapsed) = collapsed {
            slot.collapsed = collapsed;
        }
        if let Some(sort) = sort {
            slot.sort = sort;
        }
        previous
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
    //! Unit tests for [`SectionStore`] boot loading, event replay, channel removal, and rollback.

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

    /// Checks optimistic local moves, edits, deletes, and clean rollback.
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
        let prev = store.sections_mut().move_channel_local(c2.channel.id, Some(s1), Some(0)).expect("valid move");
        assert_eq!(store.sections().section(s1).expect("s1").channels, vec![c2.channel.id, c1.channel.id]);
        store.sections_mut().move_channel_local(c2.channel.id, prev.0, prev.1);
        assert_eq!(store.sections().section(s1).expect("s1").channels, vec![c1.channel.id, c2.channel.id]);

        // Optimistic delete and restore.
        let removed = store.sections_mut().apply_deleted(s1).expect("removed");
        assert!(store.sections().custom().is_empty());
        store.sections_mut().restore_section(removed);
        assert_eq!(store.sections().section(s1).expect("restored").channels, vec![c1.channel.id, c2.channel.id]);
    }
}
