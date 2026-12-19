//! Pure state, ranking, query-filter synchronization, and helpers for Find Anything:
//! quick switcher, message search, channel browser filters, and people directory.

use std::cmp::Reverse;
use std::collections::HashSet;

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use rivet_client::session::MAX_RECENT_SEARCHES;
use rivet_client::store::Item;
use rivet_core::channel::{BrowseEntry, BrowseFilter, Channel, ChannelKind};
use rivet_core::file::File;
use rivet_core::member::Member;
use rivet_core::search::{AuthorFilter, Day, FileHit, Has, InFilter, Is, MAX_QUICK_PAGE, MessageHit, Query, QuickChannel, Sort};
use rivet_core::workspace::Role;
use rivet_core::{ChannelId, EventSeq, FileId, MemberId, MessageId};
use rune::TextEdit;

use crate::app::Home;
use crate::ui::time;

/// Pause after typing in the quick switcher before calling `search.quick` and `search.files`.
pub const QUICK_DEBOUNCE: SignedDuration = SignedDuration::from_millis(180);
/// Pause after typing in Message search before running a server search.
pub const SEARCH_DEBOUNCE: SignedDuration = SignedDuration::from_millis(250);
/// Pause after typing in the channel browser before calling `channels.browse`.
pub const BROWSE_DEBOUNCE: SignedDuration = SignedDuration::from_millis(200);
/// Maximum channels or people asked from `search.quick` in the quick switcher.
pub const QUICK_LIMIT: u16 = 10;
/// Maximum files asked from `search.files` in the quick switcher.
pub const QUICK_FILE_LIMIT: u16 = 5;
/// Maximum conversations shown when the quick switcher opens with an empty query.
pub const QUICK_DEFAULT_SHOWN: usize = 12;
/// Page size for `search.messages` and `search.files`.
pub const SEARCH_PAGE: u16 = 20;

/// Accent- and case-folds `input` so local search matches the server's `search_fold`.
#[must_use]
pub fn fold_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        for lower in c.to_lowercase() {
            if let Some(base) = strip_accent(lower) {
                out.push_str(base);
            } else {
                out.push(lower);
            }
        }
    }
    out
}

/// Maps common precomposed accented Latin and Greek lowercase characters to unaccented bases.
fn strip_accent(c: char) -> Option<&'static str> {
    Some(match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => "a",
        'æ' => "ae",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'ď' | 'đ' => "d",
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => "e",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => "g",
        'ĥ' | 'ħ' => "h",
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => "i",
        'ĵ' => "j",
        'ķ' => "k",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        'ñ' | 'ń' | 'ņ' | 'ň' => "n",
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => "o",
        'œ' => "oe",
        'ŕ' | 'ŗ' | 'ř' => "r",
        'ś' | 'ŝ' | 'ş' | 'š' => "s",
        'ß' => "ss",
        'ţ' | 'ť' | 'ŧ' => "t",
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => "u",
        'ŵ' => "w",
        'ý' | 'ÿ' | 'ŷ' => "y",
        'ź' | 'ż' | 'ž' => "z",
        'ά' => "α",
        'έ' => "ε",
        'ή' => "η",
        'ί' | 'ϊ' | 'ΐ' => "ι",
        'ό' => "ο",
        'ύ' | 'ϋ' | 'ΰ' => "υ",
        'ώ' => "ω",
        _ => return None,
    })
}

/// Scores how closely `candidate` matches an already-folded query `query_folded`.
///
/// Lower numbers rank higher: `0` exact, `1` prefix, `2` word-boundary prefix, `3` substring,
/// `4` ordered character subsequence (for queries of at least 2 characters). Returns `None` when
/// `candidate` does not match.
#[must_use]
pub fn match_rank(query_folded: &str, candidate: &str) -> Option<u8> {
    if query_folded.is_empty() {
        return Some(0);
    }
    let text = fold_text(candidate);
    if text == query_folded {
        return Some(0);
    }
    if text.starts_with(query_folded) {
        return Some(1);
    }
    // Check word-boundary prefixes after spaces, hyphens, underscores, dots, or slashes.
    for (idx, ch) in text.char_indices() {
        if matches!(ch, ' ' | '-' | '_' | '.' | '/') && text[idx + ch.len_utf8()..].starts_with(query_folded) {
            return Some(2);
        }
    }
    if text.contains(query_folded) {
        return Some(3);
    }
    if query_folded.chars().count() >= 2 && is_subsequence(query_folded, &text) {
        return Some(4);
    }
    None
}

/// Returns `true` when every character of `needle` appears in order inside `haystack`.
fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut chars = haystack.chars();
    for target in needle.chars() {
        if !chars.any(|ch| ch == target) {
            return false;
        }
    }
    true
}

/// Tracks one pending debounced lookup so `App::tick` and `Backend::delay` consume the same
/// pending slot and never fire duplicate requests for one edit.
#[derive(Clone, Copy, Debug, Default)]
pub struct Debounce {
    /// Instant when the pending lookup becomes due, or `None` once consumed or cancelled.
    at: Option<Timestamp>,
    /// Monotonic generation identifying the active scheduled lookup.
    generation: u64,
}

impl Debounce {
    /// Schedules a new pending lookup due at `due`, invalidating any earlier timer, and returns
    /// its generation token for [`take`](Self::take).
    pub fn schedule(&mut self, due: Timestamp) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.at = Some(due);
        self.generation
    }

    /// Cancels any pending lookup so neither `tick` nor an in-flight timer callback can fire it.
    pub fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.at = None;
    }

    /// Consumes the pending lookup when `generation` still matches and it has not already fired.
    ///
    /// Returns `true` at most once per [`schedule`](Self::schedule) call.
    pub fn take(&mut self, generation: u64) -> bool {
        if self.at.is_none() || self.generation != generation {
            return false;
        }
        self.at = None;
        self.generation = self.generation.wrapping_add(1);
        true
    }

    /// Consumes the pending lookup when it is due at `now`.
    ///
    /// Bumps the generation so any delayed callback scheduled for the same edit becomes a no-op.
    pub fn take_due(&mut self, now: Timestamp) -> bool {
        if !self.at.is_some_and(|due| now >= due) {
            return false;
        }
        self.at = None;
        self.generation = self.generation.wrapping_add(1);
        true
    }
}

/// Formats a member's local clock time at `now` when they have a valid IANA [`Member::time_zone`].
#[must_use]
pub fn format_member_local_time(member: &Member, now: Timestamp) -> Option<String> {
    let zone_name = member.time_zone.as_deref().map(str::trim).filter(|z| !z.is_empty())?;
    let tz = TimeZone::get(zone_name).ok()?;
    Some(format!("{} local", time::clock(now, &tz)))
}

/// Formats a tab count badge: exact count when complete, or `"{count}+"` when more pages exist.
#[must_use]
pub fn format_tab_count(count: usize, has_more: bool) -> String {
    if has_more { format!("{count}+") } else { count.to_string() }
}

// -----------------------------------------------------------------------------
// Quick switcher
// -----------------------------------------------------------------------------

/// Stable identity of one row in the quick switcher so arriving server results never move what
/// the reader already selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QuickItemId {
    /// A public, private, or direct-message channel.
    Channel(ChannelId),
    /// A workspace member (opens or starts their direct message).
    Member(MemberId),
    /// A shared file (opens the message where it was shared).
    File(FileId),
    /// The trailing row that runs message search for the typed text.
    SearchMessages,
}

impl QuickItemId {
    /// Stable DOM element key for this quick-switcher option.
    #[must_use]
    pub fn dom_key(self) -> String {
        match self {
            Self::Channel(id) => format!("quick-channel-{id}"),
            Self::Member(id) => format!("quick-member-{id}"),
            Self::File(id) => format!("quick-file-{id}"),
            Self::SearchMessages => "quick-search-messages".to_owned(),
        }
    }
}

/// Data rendered for one row in the quick switcher.
#[derive(Clone, Debug)]
pub enum QuickKind {
    /// A public or private channel.
    Channel {
        /// Channel metadata.
        channel: Channel,
        /// Whether the signed-in reader is a member.
        joined: bool,
        /// Whether the channel has unread messages.
        unread: bool,
        /// Unread mention count.
        mentions: i64,
        /// Whether notifications are muted.
        muted: bool,
    },
    /// A direct message or group direct message.
    Direct {
        /// Direct-message channel metadata.
        channel: Channel,
        /// The other person in a 1:1 DM, or `None` for a group DM.
        member: Option<Member>,
        /// Whether the other person is currently active.
        active: bool,
        /// Whether the DM has unread messages.
        unread: bool,
        /// Unread mention count.
        mentions: i64,
        /// Whether notifications are muted.
        muted: bool,
    },
    /// A person who does not already have a listed 1:1 DM row.
    Member {
        /// Member profile.
        member: Member,
        /// Whether the member is currently active.
        active: bool,
    },
    /// A shared file matched from the local store or `search.files`.
    File {
        /// File metadata.
        file: File,
        /// Channel where the file was shared.
        channel: Channel,
        /// Message carrying the file.
        message: MessageId,
        /// Thread root when the carrying message is a thread reply.
        thread: Option<MessageId>,
        /// Workspace event sequence of the carrying message, when known.
        seq: Option<EventSeq>,
    },
    /// Final row that runs message search for the typed query.
    SearchMessages {
        /// Trimmed text to search for.
        query: String,
    },
}

/// One row displayed in the quick switcher.
#[derive(Clone, Debug)]
pub struct QuickItem {
    /// Stable identity kept across updates.
    pub id: QuickItemId,
    /// Kind-specific payload.
    pub kind: QuickKind,
    /// `true` when supplied only by the server after local store matches rendered.
    pub from_server: bool,
}

/// State of the quick switcher modal (`Ctrl+K` / `Cmd+K`).
#[derive(Default)]
pub struct QuickSwitcherState {
    /// Whether the quick switcher is open.
    pub open: bool,
    /// Search input text and caret state.
    pub query: TextEdit,
    /// Currently selected row identity, kept stable when server results join.
    pub selected: Option<QuickItemId>,
    /// Element key to restore focus to when closing without navigating elsewhere.
    pub return_focus: Option<String>,
    /// Pending debounced server lookup consumed once by either `tick` or `Backend::delay`.
    pub debounce: Debounce,
    /// Monotonic counter rejecting late or out-of-order server responses.
    pub request_gen: u64,
    /// Channels returned by `search.quick` for the current query.
    pub server_channels: Vec<QuickChannel>,
    /// Members returned by `search.quick` for the current query.
    pub server_members: Vec<Member>,
    /// Files returned by `search.files` for the current query.
    pub server_files: Vec<FileHit>,
    /// Whether `search.quick` is currently in flight.
    pub loading_quick: bool,
    /// Whether `search.files` is currently in flight.
    pub loading_files: bool,
    /// Error from the latest `search.quick` call, if it failed.
    pub error: Option<String>,
}

impl QuickSwitcherState {
    /// Whether any server request is currently in flight.
    #[must_use]
    pub const fn is_loading(&self) -> bool {
        self.loading_quick || self.loading_files
    }

    /// Resets transient server results and bumps generations so in-flight answers are ignored.
    pub fn clear_server_results(&mut self) {
        self.request_gen = self.request_gen.wrapping_add(1);
        self.debounce.cancel();
        self.server_channels.clear();
        self.server_members.clear();
        self.server_files.clear();
        self.loading_quick = false;
        self.loading_files = false;
        self.error = None;
    }

    /// Closes the quick switcher and invalidates any pending requests.
    pub fn close(&mut self) {
        self.open = false;
        self.query = TextEdit::default();
        self.selected = None;
        self.clear_server_results();
    }
}

/// Builds the ordered list of quick-switcher items from `home` and `state`.
///
/// With an empty query, shows unread and recent conversations immediately from the store without
/// any network call. With a non-empty query, local store matches appear first in ranked order,
/// additional server results join cleanly after them so existing rows never shift above the
/// reader's selection, and the final row searches messages for the typed text.
#[must_use]
pub fn quick_items(state: &QuickSwitcherState, home: &Home) -> Vec<QuickItem> {
    let raw = state.query.text.trim();
    if raw.is_empty() {
        return default_quick_items(home);
    }

    let channel_term = raw.strip_prefix('#').unwrap_or(raw).trim();
    let member_term = raw.strip_prefix('@').unwrap_or(raw).trim();
    let channel_folded = fold_text(channel_term);
    let member_folded = fold_text(member_term);
    let raw_folded = fold_text(raw);
    let me = home.store.me().id;

    let mut store_scored: Vec<((u8, u8, Reverse<i64>, Reverse<i64>, String), QuickItem)> = Vec::new();
    let mut seen_channels: HashSet<ChannelId> = HashSet::new();
    let mut seen_members: HashSet<MemberId> = HashSet::new();
    let mut seen_files: HashSet<FileId> = HashSet::new();

    // 1. Joined channels and direct messages from the store.
    for entry in home.store.channels().filter(|entry| !entry.channel.archived) {
        let ch = &entry.channel;
        let unread_info = home.store.unread(ch.id);
        let unread = unread_info.has_unread && !entry.membership.muted;
        let recent_pos = home.recent_channels.iter().position(|id| *id == ch.id);
        let boost = if unread {
            0
        } else if recent_pos.is_some() {
            1
        } else {
            2
        };

        if ch.kind.is_direct() {
            let title = home.channel_title(ch);
            let other = home.other_person(ch);
            let rank = best_rank(&[
                match_rank(&member_folded, &title),
                other.and_then(|m| match_rank(&member_folded, &m.display_name)),
                other.and_then(|m| match_rank(&member_folded, &m.full_name)),
            ]);
            if let Some(rank) = rank {
                seen_channels.insert(ch.id);
                if let Some(person) = other {
                    seen_members.insert(person.id);
                }
                let active = other.is_some_and(|m| home.store.is_active(m.id));
                store_scored.push((
                    (rank, boost, Reverse(unread_info.mentions), Reverse(ch.last_seq.0), fold_text(&title)),
                    QuickItem {
                        id: QuickItemId::Channel(ch.id),
                        kind: QuickKind::Direct {
                            channel: ch.clone(),
                            member: other.cloned(),
                            active,
                            unread,
                            mentions: unread_info.mentions,
                            muted: entry.membership.muted,
                        },
                        from_server: false,
                    },
                ));
            }
        } else {
            let rank =
                best_rank(&[match_rank(&channel_folded, &ch.name), match_rank(&channel_folded, &ch.purpose).map(|r| r.saturating_add(2))]);
            if let Some(rank) = rank {
                seen_channels.insert(ch.id);
                store_scored.push((
                    (rank, boost, Reverse(unread_info.mentions), Reverse(ch.last_seq.0), fold_text(&ch.name)),
                    QuickItem {
                        id: QuickItemId::Channel(ch.id),
                        kind: QuickKind::Channel {
                            channel: ch.clone(),
                            joined: true,
                            unread,
                            mentions: unread_info.mentions,
                            muted: entry.membership.muted,
                        },
                        from_server: false,
                    },
                ));
            }
        }
    }

    // 2. Active people from the store not already covered by a 1:1 DM row.
    for member in home.store.members().filter(|m| !m.deactivated) {
        if seen_members.contains(&member.id) {
            continue;
        }
        let rank = best_rank(&[
            match_rank(&member_folded, &member.display_name),
            match_rank(&member_folded, &member.full_name),
            match_rank(&member_folded, &member.title).map(|r| r.saturating_add(2)),
        ]);
        if let Some(rank) = rank {
            seen_members.insert(member.id);
            let boost = if member.id == me { 3 } else { 2 };
            store_scored.push((
                (rank, boost, Reverse(0), Reverse(0), fold_text(&member.display_name)),
                QuickItem {
                    id: QuickItemId::Member(member.id),
                    kind: QuickKind::Member { member: member.clone(), active: home.store.is_active(member.id) },
                    from_server: false,
                },
            ));
        }
    }

    // 3. Files from already-loaded channel timelines in the store.
    for entry in home.store.channels() {
        let Some(timeline) = home.store.timeline(entry.channel.id) else { continue };
        for item in timeline.items() {
            let Item::Message(message) = item else { continue };
            if message.deleted {
                continue;
            }
            for file in &message.files {
                if seen_files.contains(&file.id) {
                    continue;
                }
                if let Some(rank) = match_rank(&raw_folded, &file.name) {
                    seen_files.insert(file.id);
                    store_scored.push((
                        (rank.saturating_add(1), 3, Reverse(0), Reverse(message.seq.0), fold_text(&file.name)),
                        QuickItem {
                            id: QuickItemId::File(file.id),
                            kind: QuickKind::File {
                                file: file.clone(),
                                channel: entry.channel.clone(),
                                message: message.id,
                                thread: message.thread,
                                seq: Some(message.seq),
                            },
                            from_server: false,
                        },
                    ));
                }
            }
        }
    }

    store_scored.sort_by(|a, b| a.0.cmp(&b.0));
    let mut items: Vec<QuickItem> = store_scored.into_iter().take(12).map(|(_, item)| item).collect();

    // 4. Append additional server results from `search.quick` and `search.files` after local matches
    // so arriving answers never shift existing items above what the reader selected.
    for qc in &state.server_channels {
        if seen_channels.insert(qc.channel.id) {
            items.push(QuickItem {
                id: QuickItemId::Channel(qc.channel.id),
                kind: QuickKind::Channel {
                    channel: qc.channel.clone(),
                    joined: qc.joined || home.store.channel(qc.channel.id).is_some(),
                    unread: false,
                    mentions: 0,
                    muted: false,
                },
                from_server: true,
            });
        }
    }
    for member in &state.server_members {
        if !member.deactivated && seen_members.insert(member.id) {
            items.push(QuickItem {
                id: QuickItemId::Member(member.id),
                kind: QuickKind::Member { member: member.clone(), active: home.store.is_active(member.id) },
                from_server: true,
            });
        }
    }
    for hit in &state.server_files {
        if seen_files.insert(hit.file.id) {
            items.push(QuickItem {
                id: QuickItemId::File(hit.file.id),
                kind: QuickKind::File {
                    file: hit.file.clone(),
                    channel: hit.channel.clone(),
                    message: hit.message,
                    thread: hit.thread,
                    seq: hit.seq,
                },
                from_server: true,
            });
        }
    }

    // 5. Final row always offers full message search for the typed text.
    items.push(QuickItem {
        id: QuickItemId::SearchMessages,
        kind: QuickKind::SearchMessages { query: raw.to_owned() },
        from_server: false,
    });
    items
}

/// Builds the instant zero-network list of unread and recent conversations when the query is empty.
fn default_quick_items(home: &Home) -> Vec<QuickItem> {
    let current = home.channel().map(|ch| ch.id);
    let mut unreads: Vec<(Reverse<i64>, Reverse<i64>, ChannelId)> = Vec::new();
    let mut seen: HashSet<ChannelId> = HashSet::new();

    for entry in home.store.channels().filter(|entry| !entry.channel.archived) {
        let unread = home.store.unread(entry.channel.id);
        if unread.has_unread && !entry.membership.muted && Some(entry.channel.id) != current {
            unreads.push((Reverse(unread.mentions), Reverse(entry.channel.last_seq.0), entry.channel.id));
        }
    }
    unreads.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));

    let mut ordered: Vec<ChannelId> = Vec::with_capacity(QUICK_DEFAULT_SHOWN);
    for (_, _, id) in unreads {
        if seen.insert(id) {
            ordered.push(id);
        }
    }
    for &id in &home.recent_channels {
        if Some(id) != current && home.store.channel(id).is_some_and(|e| !e.channel.archived) && seen.insert(id) {
            ordered.push(id);
        }
    }
    let mut rest: Vec<(Reverse<i64>, ChannelId)> = home
        .store
        .channels()
        .filter(|e| !e.channel.archived && Some(e.channel.id) != current && !seen.contains(&e.channel.id))
        .map(|e| (Reverse(e.channel.last_seq.0), e.channel.id))
        .collect();
    rest.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_, id) in rest {
        if seen.insert(id) {
            ordered.push(id);
        }
    }
    if let Some(cur) = current
        && home.store.channel(cur).is_some_and(|e| !e.channel.archived)
        && seen.insert(cur)
    {
        ordered.push(cur);
    }

    ordered
        .into_iter()
        .take(QUICK_DEFAULT_SHOWN)
        .filter_map(|id| {
            let entry = home.store.channel(id)?;
            let ch = &entry.channel;
            let unread_info = home.store.unread(id);
            let unread = unread_info.has_unread && !entry.membership.muted;
            let kind = if ch.kind.is_direct() {
                let other = home.other_person(ch);
                QuickKind::Direct {
                    channel: ch.clone(),
                    member: other.cloned(),
                    active: other.is_some_and(|m| home.store.is_active(m.id)),
                    unread,
                    mentions: unread_info.mentions,
                    muted: entry.membership.muted,
                }
            } else {
                QuickKind::Channel {
                    channel: ch.clone(),
                    joined: true,
                    unread,
                    mentions: unread_info.mentions,
                    muted: entry.membership.muted,
                }
            };
            Some(QuickItem { id: QuickItemId::Channel(id), kind, from_server: false })
        })
        .collect()
}

/// Returns the lowest (best) match rank among `candidates`, if any matched.
fn best_rank(candidates: &[Option<u8>]) -> Option<u8> {
    candidates.iter().flatten().copied().min()
}

/// Resolves the active quick-switcher selection, preserving `selected` if still in `items`.
#[must_use]
pub fn effective_quick_selection(items: &[QuickItem], selected: Option<QuickItemId>) -> Option<QuickItemId> {
    selected.filter(|id| items.iter().any(|item| item.id == *id)).or_else(|| items.first().map(|item| item.id))
}

/// Moves the quick-switcher selection by `delta` (`-1` up, `+1` down), clamping at list ends.
#[must_use]
pub fn step_quick_selection(items: &[QuickItem], current: Option<QuickItemId>, delta: isize) -> Option<QuickItemId> {
    if items.is_empty() {
        return None;
    }
    let idx = current.and_then(|id| items.iter().position(|item| item.id == id)).unwrap_or(0);
    let next = idx.saturating_add_signed(delta).min(items.len() - 1);
    Some(items[next].id)
}

// -----------------------------------------------------------------------------
// Message search: filters, chips, tabs, and state
// -----------------------------------------------------------------------------

/// Result category tabs on the Message search page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SearchTab {
    /// Matching messages (`search.messages`).
    #[default]
    Messages,
    /// Matching shared files (`search.files`).
    Files,
    /// Matching channels (store + `search.quick`).
    Channels,
    /// Matching workspace people (store + `search.quick`).
    People,
}

impl SearchTab {
    /// All four tabs in display order.
    pub const ALL: [Self; 4] = [Self::Messages, Self::Files, Self::Channels, Self::People];

    /// Plain sentence-case tab heading.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Messages => "Messages",
            Self::Files => "Files",
            Self::Channels => "Channels",
            Self::People => "People",
        }
    }

    /// Zero-based index inside [`Self::ALL`].
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Messages => 0,
            Self::Files => 1,
            Self::Channels => 2,
            Self::People => 3,
        }
    }

    /// Converts a tab index back to a [`SearchTab`].
    #[must_use]
    pub const fn from_index(index: usize) -> Self {
        match index {
            1 => Self::Files,
            2 => Self::Channels,
            3 => Self::People,
            _ => Self::Messages,
        }
    }

    /// Stable element key for this tab button.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Messages => "search-tab-messages",
            Self::Files => "search-tab-files",
            Self::Channels => "search-tab-channels",
            Self::People => "search-tab-people",
        }
    }
}

/// Whether Message search fills the main workspace panel or sits docked beside the conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchViewMode {
    /// Full search page in the main workspace area.
    Page,
    /// Compact results pane docked beside the conversation after jumping to a result in place.
    Docked,
}

/// Which filter or sort menu popover is open inside Message search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchMenu {
    /// Author (`from:`) filter menu.
    From,
    /// Channel or direct message (`in:`) filter menu.
    In,
    /// Date (`on:`, `after:`, `before:`) filter menu.
    Date,
    /// Content property (`has:`, `is:`) filter menu.
    Has,
    /// Sort order (`relevance`, `newest`) menu.
    Sort,
}

/// One structured search filter rendered as a removable chip and kept in step with the query text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilterChip {
    /// `from:me` or `from:@name`.
    From(AuthorFilter),
    /// `in:#channel` or `in:@name`.
    In(InFilter),
    /// `before:day`.
    Before(Day),
    /// `after:day`.
    After(Day),
    /// `on:day`.
    On(Day),
    /// `has:link`, `has:reaction`, `has:file`, or `has::emoji:`.
    Has(Has),
    /// `is:thread`.
    Is(Is),
}

impl FilterChip {
    /// Human-readable chip label in plain sentence case.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::From(AuthorFilter::Me) => "From: me".to_owned(),
            Self::From(AuthorFilter::Member { name }) => format!("From: @{name}"),
            Self::In(InFilter::Channel { name }) => format!("In: #{name}"),
            Self::In(InFilter::Direct { name }) => format!("In: @{name}"),
            Self::Before(day) => format!("Before: {day}"),
            Self::After(day) => format!("After: {day}"),
            Self::On(day) => format!("On: {day}"),
            Self::Has(Has::Link) => "Has: link".to_owned(),
            Self::Has(Has::Reaction) => "Has: reaction".to_owned(),
            Self::Has(Has::File) => "Has: file".to_owned(),
            Self::Has(Has::Emoji(name)) => format!("Has: :{name}:"),
            Self::Is(Is::Thread) => "In a thread".to_owned(),
        }
    }

    /// Stable element key suffix matching the server's modifier token.
    #[must_use]
    pub fn modifier_text(&self) -> String {
        match self {
            Self::From(filter) => filter.to_string(),
            Self::In(filter) => filter.to_string(),
            Self::Before(day) => format!("before:{day}"),
            Self::After(day) => format!("after:{day}"),
            Self::On(day) => format!("on:{day}"),
            Self::Has(has) => has.to_string(),
            Self::Is(is) => is.to_string(),
        }
    }

    /// Stable element key for the removable chip button.
    #[must_use]
    pub fn dom_key(&self) -> String {
        format!("search-chip-{}", self.modifier_text())
    }
}

/// Extracts all removable [`FilterChip`]s from a parsed [`Query`] in canonical display order.
#[must_use]
pub fn chips_from_query(query: &Query) -> Vec<FilterChip> {
    let mut chips = Vec::with_capacity(query.filter_count());
    for author in &query.from {
        chips.push(FilterChip::From(author.clone()));
    }
    for target in &query.r#in {
        chips.push(FilterChip::In(target.clone()));
    }
    if let Some(day) = query.on {
        chips.push(FilterChip::On(day));
    }
    if let Some(day) = query.after {
        chips.push(FilterChip::After(day));
    }
    if let Some(day) = query.before {
        chips.push(FilterChip::Before(day));
    }
    for has in &query.has {
        chips.push(FilterChip::Has(has.clone()));
    }
    for is in &query.is {
        chips.push(FilterChip::Is(*is));
    }
    chips
}

/// Adds or replaces `chip` inside `raw` and returns the updated query string.
///
/// Setting `On` clears `Before`/`After`, and setting `Before` or `After` clears `On`, so menu
/// selections never produce conflicting date windows.
#[must_use]
pub fn apply_chip_to_text(raw: &str, chip: FilterChip) -> String {
    let mut parsed = Query::parse(raw);
    match chip {
        FilterChip::From(author) => {
            if !parsed.from.contains(&author) {
                parsed.from.push(author);
            }
        }
        FilterChip::In(target) => {
            if !parsed.r#in.contains(&target) {
                parsed.r#in.push(target);
            }
        }
        FilterChip::On(day) => {
            parsed.on = Some(day);
            parsed.before = None;
            parsed.after = None;
        }
        FilterChip::Before(day) => {
            parsed.before = Some(day);
            parsed.on = None;
        }
        FilterChip::After(day) => {
            parsed.after = Some(day);
            parsed.on = None;
        }
        FilterChip::Has(has) => {
            if !parsed.has.contains(&has) {
                parsed.has.push(has);
            }
        }
        FilterChip::Is(is) => {
            if !parsed.is.contains(&is) {
                parsed.is.push(is);
            }
        }
    }
    parsed.to_string()
}

/// Removes `chip` from `raw` and returns the remaining query string.
#[must_use]
pub fn remove_chip_from_text(raw: &str, chip: &FilterChip) -> String {
    let mut parsed = Query::parse(raw);
    match chip {
        FilterChip::From(author) => parsed.from.retain(|existing| existing != author),
        FilterChip::In(target) => parsed.r#in.retain(|existing| existing != target),
        FilterChip::Before(day) => {
            if parsed.before == Some(*day) {
                parsed.before = None;
            }
        }
        FilterChip::After(day) => {
            if parsed.after == Some(*day) {
                parsed.after = None;
            }
        }
        FilterChip::On(day) => {
            if parsed.on == Some(*day) {
                parsed.on = None;
            }
        }
        FilterChip::Has(has) => parsed.has.retain(|existing| existing != has),
        FilterChip::Is(is) => parsed.is.retain(|existing| existing != is),
    }
    parsed.to_string()
}

/// Toggles `chip` inside `raw`: removes it when already active, otherwise adds it.
#[must_use]
pub fn toggle_chip_in_text(raw: &str, chip: FilterChip) -> String {
    let parsed = Query::parse(raw);
    let present = chips_from_query(&parsed).contains(&chip);
    if present { remove_chip_from_text(raw, &chip) } else { apply_chip_to_text(raw, chip) }
}

/// Removes all structured filters from `raw` while preserving words, phrases, and exclusions.
#[must_use]
pub fn clear_filters_keep_terms(raw: &str) -> String {
    let parsed = Query::parse(raw);
    Query { words: parsed.words, phrases: parsed.phrases, excluded: parsed.excluded, ..Query::default() }.to_string()
}

/// Extracts only the free-text words and phrases from `query`, for matching channels and people.
#[must_use]
pub fn plain_terms(query: &Query) -> String {
    let mut parts: Vec<&str> = Vec::with_capacity(query.words.len() + query.phrases.len());
    parts.extend(query.words.iter().map(String::as_str));
    parts.extend(query.phrases.iter().map(String::as_str));
    parts.join(" ")
}

/// One paginated list of server search hits (`MessageHit` or `FileHit`).
#[derive(Clone, Debug)]
pub struct PagedResults<T> {
    /// Hits loaded so far across pages.
    pub hits: Vec<T>,
    /// Pagination cursor for the next page, or `None` at the end.
    pub next: Option<String>,
    /// `true` while page 1 is loading.
    pub loading: bool,
    /// `true` while a subsequent page is loading.
    pub loading_more: bool,
    /// Error message when page 1 failed.
    pub error: Option<String>,
    /// Error message when loading a subsequent page failed.
    pub more_error: Option<String>,
}

impl<T> Default for PagedResults<T> {
    fn default() -> Self {
        Self { hits: Vec::new(), next: None, loading: false, loading_more: false, error: None, more_error: None }
    }
}

impl<T> PagedResults<T> {
    /// Clears hits and marks page 1 as loading.
    pub fn start_fresh(&mut self) {
        self.next = None;
        self.loading = true;
        self.loading_more = false;
        self.error = None;
        self.more_error = None;
    }

    /// Clears everything to an idle empty state.
    pub fn clear(&mut self) {
        self.hits.clear();
        self.next = None;
        self.loading = false;
        self.loading_more = false;
        self.error = None;
        self.more_error = None;
    }
}

/// Full state of the Message search page and docked Search results pane.
#[derive(Default)]
pub struct SearchState {
    /// Active presentation mode, or `None` when search is closed.
    pub mode: Option<SearchViewMode>,
    /// Active results tab.
    pub tab: SearchTab,
    /// Raw query text in the search field.
    pub query: TextEdit,
    /// Requested sort order for messages and files.
    pub sort: Sort,
    /// Open filter or sort popover menu, if any.
    pub menu: Option<SearchMenu>,
    /// Pending debounced search consumed once by either `tick` or `Backend::delay`.
    pub debounce: Debounce,
    /// Monotonic counter rejecting late or out-of-order search responses.
    pub request_gen: u64,
    /// Trimmed query string last requested from the server.
    pub submitted_query: String,
    /// Paginated message hits.
    pub messages: PagedResults<MessageHit>,
    /// Paginated file hits.
    pub files: PagedResults<FileHit>,
    /// Channels returned by `search.quick` for the current query.
    pub server_channels: Vec<QuickChannel>,
    /// People returned by `search.quick` for the current query.
    pub server_members: Vec<Member>,
    /// Whether `search.quick` is currently loading for the Channels and People tabs.
    pub quick_loading: bool,
    /// Error message when `search.quick` failed.
    pub quick_error: Option<String>,
    /// Keyboard-selected result index within the active tab.
    pub selected: Option<usize>,
    /// Message ID most recently opened in place from search results.
    pub active_message: Option<MessageId>,
    /// Element key to restore focus to when closing search.
    pub return_focus: Option<String>,
}

impl SearchState {
    /// Whether search is open in either page or docked mode.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.mode.is_some()
    }

    /// Whether search currently fills the main workspace page.
    #[must_use]
    pub const fn is_page(&self) -> bool {
        matches!(self.mode, Some(SearchViewMode::Page))
    }

    /// Whether search is docked beside the open conversation.
    #[must_use]
    pub const fn is_docked(&self) -> bool {
        matches!(self.mode, Some(SearchViewMode::Docked))
    }

    /// Whether any search request is currently running for the active query.
    #[must_use]
    pub const fn is_loading(&self) -> bool {
        self.messages.loading || self.files.loading || self.quick_loading
    }

    /// Clears results and cancels any in-flight responses.
    pub fn clear_results(&mut self) {
        self.request_gen = self.request_gen.wrapping_add(1);
        self.debounce.cancel();
        self.submitted_query.clear();
        self.messages.clear();
        self.files.clear();
        self.server_channels.clear();
        self.server_members.clear();
        self.quick_loading = false;
        self.quick_error = None;
        self.selected = None;
        self.active_message = None;
    }

    /// Closes search completely and invalidates in-flight requests.
    pub fn close(&mut self) {
        self.mode = None;
        self.menu = None;
        self.clear_results();
    }

    /// Merged matching channels for the Channels tab (store matches plus `search.quick` channels).
    #[must_use]
    pub fn channel_matches(&self, home: &Home) -> Vec<QuickChannel> {
        let parsed = Query::parse(&self.submitted_query);
        let term = plain_terms(&parsed);
        let term = term.trim().strip_prefix('#').unwrap_or(term.trim()).trim();
        if term.is_empty() {
            return Vec::new();
        }
        let folded = fold_text(term);
        let mut seen: HashSet<ChannelId> = HashSet::new();
        let mut out: Vec<QuickChannel> = Vec::new();
        for qc in &self.server_channels {
            if seen.insert(qc.channel.id) {
                out.push(QuickChannel { channel: qc.channel.clone(), joined: qc.joined || home.store.channel(qc.channel.id).is_some() });
            }
        }
        let mut local: Vec<(u8, String, QuickChannel)> = home
            .store
            .channels()
            .filter(|e| !e.channel.kind.is_direct() && !e.channel.archived && !seen.contains(&e.channel.id))
            .filter_map(|e| {
                let rank = best_rank(&[
                    match_rank(&folded, &e.channel.name),
                    match_rank(&folded, &e.channel.purpose).map(|r| r.saturating_add(2)),
                ])?;
                Some((rank, fold_text(&e.channel.name), QuickChannel { channel: e.channel.clone(), joined: true }))
            })
            .collect();
        local.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (_, _, qc) in local {
            if seen.insert(qc.channel.id) {
                out.push(qc);
            }
        }
        out
    }

    /// Merged matching people for the People tab (store matches plus `search.quick` members).
    #[must_use]
    pub fn member_matches(&self, home: &Home) -> Vec<Member> {
        let parsed = Query::parse(&self.submitted_query);
        let term = plain_terms(&parsed);
        let term = term.trim().strip_prefix('@').unwrap_or(term.trim()).trim();
        if term.is_empty() {
            return Vec::new();
        }
        let folded = fold_text(term);
        let mut seen: HashSet<MemberId> = HashSet::new();
        let mut out: Vec<Member> = Vec::new();
        for member in &self.server_members {
            if !member.deactivated && seen.insert(member.id) {
                out.push(member.clone());
            }
        }
        let mut local: Vec<(u8, String, Member)> = home
            .store
            .members()
            .filter(|m| !m.deactivated && !seen.contains(&m.id))
            .filter_map(|m| {
                let rank = best_rank(&[
                    match_rank(&folded, &m.display_name),
                    match_rank(&folded, &m.full_name),
                    match_rank(&folded, &m.title).map(|r| r.saturating_add(2)),
                ])?;
                Some((rank, fold_text(&m.display_name), m.clone()))
            })
            .collect();
        local.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (_, _, member) in local {
            if seen.insert(member.id) {
                out.push(member);
            }
        }
        out
    }

    /// Count badge label for `tab` derived from the latest API answers.
    #[must_use]
    pub fn tab_count(&self, tab: SearchTab, home: &Home) -> Option<String> {
        if self.submitted_query.is_empty() {
            return None;
        }
        match tab {
            SearchTab::Messages => Some(format_tab_count(self.messages.hits.len(), self.messages.next.is_some())),
            SearchTab::Files => Some(format_tab_count(self.files.hits.len(), self.files.next.is_some())),
            SearchTab::Channels => {
                let count = self.channel_matches(home).len();
                let more = self.server_channels.len() >= usize::from(MAX_QUICK_PAGE);
                Some(format_tab_count(count, more))
            }
            SearchTab::People => {
                let count = self.member_matches(home).len();
                let more = self.server_members.len() >= usize::from(MAX_QUICK_PAGE);
                Some(format_tab_count(count, more))
            }
        }
    }

    /// Number of results currently shown in the active tab.
    #[must_use]
    pub fn active_count(&self, home: &Home) -> usize {
        match self.tab {
            SearchTab::Messages => self.messages.hits.len(),
            SearchTab::Files => self.files.hits.len(),
            SearchTab::Channels => self.channel_matches(home).len(),
            SearchTab::People => self.member_matches(home).len(),
        }
    }
}

/// Inserts `query` at the front of `recent`, deduplicating case-insensitively and capping at
/// [`MAX_RECENT_SEARCHES`].
pub fn record_recent_search(recent: &mut Vec<String>, query: &str) {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return;
    }
    recent.retain(|existing| !existing.eq_ignore_ascii_case(trimmed));
    recent.insert(0, trimmed.to_owned());
    recent.truncate(MAX_RECENT_SEARCHES);
}

/// Removes `query` from `recent`.
pub fn remove_recent_search(recent: &mut Vec<String>, query: &str) {
    recent.retain(|existing| !existing.eq_ignore_ascii_case(query));
}

// -----------------------------------------------------------------------------
// Channel browser filtering and sorting
// -----------------------------------------------------------------------------

/// Filter tabs in the Channel browser.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ChannelFilter {
    /// Every visible active channel (public and joined private).
    #[default]
    All,
    /// Active channels the reader has joined.
    Mine,
    /// Active public channels the reader has not joined yet.
    NotJoined,
    /// Active private channels the reader is in.
    Private,
    /// Archived channels visible to the reader.
    Archived,
}

impl ChannelFilter {
    /// All filter options in display order.
    pub const ALL: [Self; 5] = [Self::All, Self::Mine, Self::NotJoined, Self::Private, Self::Archived];

    /// Plain sentence-case label for this filter.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Mine => "Mine",
            Self::NotJoined => "Not joined",
            Self::Private => "Private",
            Self::Archived => "Archived",
        }
    }

    /// Stable element key for this filter tab.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::All => "browser-filter-all",
            Self::Mine => "browser-filter-mine",
            Self::NotJoined => "browser-filter-not-joined",
            Self::Private => "browser-filter-private",
            Self::Archived => "browser-filter-archived",
        }
    }

    /// Whether `channels.browse` must include archived channels for this filter.
    #[must_use]
    pub const fn include_archived(self) -> bool {
        matches!(self, Self::Archived)
    }

    /// Converts this UI filter into the server-side [`BrowseFilter`] sent to `channels.browse`.
    #[must_use]
    pub const fn to_browse_filter(self) -> BrowseFilter {
        match self {
            Self::All => BrowseFilter::All,
            Self::Mine => BrowseFilter::Mine,
            Self::NotJoined => BrowseFilter::NotJoined,
            Self::Private => BrowseFilter::Private,
            Self::Archived => BrowseFilter::Archived,
        }
    }
}

/// Sort orders offered by the Channel browser.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ChannelSort {
    /// Alphabetical A to Z.
    #[default]
    NameAsc,
    /// Alphabetical Z to A.
    NameDesc,
    /// Largest member count first.
    MostMembers,
    /// Most recently created first.
    Newest,
    /// Most recently active message first.
    RecentActivity,
}

impl ChannelSort {
    /// All sort choices in display order.
    pub const ALL: [Self; 5] = [Self::NameAsc, Self::NameDesc, Self::MostMembers, Self::Newest, Self::RecentActivity];

    /// Human-readable sort label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::NameAsc => "Name (A–Z)",
            Self::NameDesc => "Name (Z–A)",
            Self::MostMembers => "Most members",
            Self::Newest => "Newest",
            Self::RecentActivity => "Recently active",
        }
    }

    /// Stable identifier for dropdown options.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::NameAsc => "name-asc",
            Self::NameDesc => "name-desc",
            Self::MostMembers => "members",
            Self::Newest => "newest",
            Self::RecentActivity => "active",
        }
    }

    /// Parses an option ID back into a [`ChannelSort`].
    #[must_use]
    pub fn from_id(id: &str) -> Self {
        match id {
            "name-desc" => Self::NameDesc,
            "members" => Self::MostMembers,
            "newest" => Self::Newest,
            "active" => Self::RecentActivity,
            _ => Self::NameAsc,
        }
    }
}

/// Applies `filter`, local text matching for `query`, and `sort` to `entries`, reflecting live
/// membership from `joined_ids`.
#[must_use]
pub fn filter_and_sort_channels(
    entries: &[BrowseEntry],
    joined_ids: &HashSet<ChannelId>,
    filter: ChannelFilter,
    sort: ChannelSort,
    query: &str,
) -> Vec<BrowseEntry> {
    let q = fold_text(query.trim().trim_start_matches('#'));
    let mut out: Vec<BrowseEntry> = entries
        .iter()
        .filter(|entry| !entry.channel.kind.is_direct())
        .map(|entry| BrowseEntry { channel: entry.channel.clone(), joined: entry.joined || joined_ids.contains(&entry.channel.id) })
        .filter(|entry| match filter {
            ChannelFilter::All => !entry.channel.archived,
            ChannelFilter::Mine => !entry.channel.archived && entry.joined,
            ChannelFilter::NotJoined => !entry.channel.archived && !entry.joined,
            ChannelFilter::Private => !entry.channel.archived && entry.channel.kind == ChannelKind::Private && entry.joined,
            ChannelFilter::Archived => entry.channel.archived,
        })
        .filter(|entry| q.is_empty() || match_rank(&q, &entry.channel.name).is_some() || match_rank(&q, &entry.channel.purpose).is_some())
        .collect();

    match sort {
        ChannelSort::NameAsc => {
            out.sort_by(|a, b| fold_text(&a.channel.name).cmp(&fold_text(&b.channel.name)).then_with(|| a.channel.id.cmp(&b.channel.id)))
        }
        ChannelSort::NameDesc => {
            out.sort_by(|a, b| fold_text(&b.channel.name).cmp(&fold_text(&a.channel.name)).then_with(|| a.channel.id.cmp(&b.channel.id)))
        }
        ChannelSort::MostMembers => out.sort_by(|a, b| {
            b.channel.member_count.cmp(&a.channel.member_count).then_with(|| fold_text(&a.channel.name).cmp(&fold_text(&b.channel.name)))
        }),
        ChannelSort::Newest => out.sort_by(|a, b| {
            b.channel.created_at.cmp(&a.channel.created_at).then_with(|| fold_text(&a.channel.name).cmp(&fold_text(&b.channel.name)))
        }),
        ChannelSort::RecentActivity => out.sort_by(|a, b| {
            b.channel.last_seq.cmp(&a.channel.last_seq).then_with(|| fold_text(&a.channel.name).cmp(&fold_text(&b.channel.name)))
        }),
    }
    out
}

// -----------------------------------------------------------------------------
// People directory
// -----------------------------------------------------------------------------

/// Role filters offered in the People directory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RoleFilter {
    /// Every active workspace member.
    #[default]
    All,
    /// Workspace owners.
    Owner,
    /// Workspace admins.
    Admin,
    /// Regular workspace members.
    Member,
    /// Workspace guests.
    Guest,
}

impl RoleFilter {
    /// All role filters in display order.
    pub const ALL: [Self; 5] = [Self::All, Self::Owner, Self::Admin, Self::Member, Self::Guest];

    /// Plain sentence-case label for this filter.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Owner => "Owners",
            Self::Admin => "Admins",
            Self::Member => "Members",
            Self::Guest => "Guests",
        }
    }

    /// Stable element key for this role filter pill.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::All => "directory-role-all",
            Self::Owner => "directory-role-owner",
            Self::Admin => "directory-role-admin",
            Self::Member => "directory-role-member",
            Self::Guest => "directory-role-guest",
        }
    }

    /// Returns `true` when `role` passes this filter.
    #[must_use]
    pub const fn matches(self, role: Role) -> bool {
        match self {
            Self::All => true,
            Self::Owner => matches!(role, Role::Owner),
            Self::Admin => matches!(role, Role::Admin),
            Self::Member => matches!(role, Role::Member),
            Self::Guest => matches!(role, Role::Guest),
        }
    }
}

/// State of the People directory page (`Ctrl+Shift+E` / `Cmd+Shift+E`).
#[derive(Default)]
pub struct DirectoryState {
    /// Whether the People directory page is currently open.
    pub open: bool,
    /// Search filter text.
    pub query: TextEdit,
    /// Active role filter.
    pub role: RoleFilter,
    /// Keyboard-selected member ID inside the directory list.
    pub selected: Option<MemberId>,
    /// Element key to restore focus to when closing the directory.
    pub return_focus: Option<String>,
}

impl DirectoryState {
    /// Closes the People directory and clears selection.
    pub fn close(&mut self) {
        self.open = false;
        self.selected = None;
    }
}

/// Filters and ranks active workspace members by `role` and `query` (matching display name, full
/// name, job title, or active status text).
#[must_use]
pub fn filter_people<'a>(members: impl Iterator<Item = &'a Member>, query: &str, role: RoleFilter, now: Timestamp) -> Vec<&'a Member> {
    let q = fold_text(query.trim().trim_start_matches('@'));
    let mut matched: Vec<(u8, String, &'a Member)> = members
        .filter(|member| !member.deactivated && role.matches(member.role))
        .filter_map(|member| {
            if q.is_empty() {
                return Some((0, fold_text(&member.display_name), member));
            }
            let status_text = member.active_status(now).map(|s| s.text.as_str()).unwrap_or_default();
            let rank = best_rank(&[
                match_rank(&q, &member.display_name),
                match_rank(&q, &member.full_name),
                match_rank(&q, &member.title).map(|r| r.saturating_add(1)),
                match_rank(&q, status_text).map(|r| r.saturating_add(2)),
            ])?;
            Some((rank, fold_text(&member.display_name), member))
        })
        .collect();
    matched.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.id.cmp(&b.2.id)));
    matched.into_iter().map(|(_, _, member)| member).collect()
}

#[cfg(test)]
mod tests {
    //! Unit tests for ranking, query/chip synchronization, channel filtering/sorting, and recent
    //! search history.

    use jiff::civil::date;
    use rivet_core::member::Status;
    use rivet_core::{EventSeq, samples};

    use super::*;

    /// Checks accent folding and tier ordering: exact < prefix < word-prefix < substring < subsequence.
    #[test]
    fn match_rank_orders_exact_prefix_word_substring_and_subsequence() {
        let q = fold_text("tomas");
        assert_eq!(match_rank(&q, "Tomás"), Some(0));
        assert_eq!(match_rank(&q, "Tomás Rivera"), Some(1));
        assert_eq!(match_rank(&fold_text("riv"), "Tomás Rivera"), Some(2));
        assert_eq!(match_rank(&fold_text("mas"), "Tomás"), Some(3));
        assert_eq!(match_rank(&fold_text("lmk"), "launch-mk2"), Some(4));
        assert_eq!(match_rank(&fold_text("xyz"), "launch-mk2"), None);
    }

    /// Checks filter chips stay in exact sync when parsed from typed text, added via menus,
    /// toggled, or removed.
    #[test]
    fn filter_chips_stay_in_step_with_typed_modifiers_and_menus() {
        let initial = r#"from:@"Ada Lovelace" in:#design-crit has:link is:thread thermal "board lock""#;
        let parsed = Query::parse(initial);
        let chips = chips_from_query(&parsed);
        assert_eq!(
            chips,
            vec![
                FilterChip::From(AuthorFilter::Member { name: "Ada Lovelace".into() }),
                FilterChip::In(InFilter::Channel { name: "design-crit".into() }),
                FilterChip::Has(Has::Link),
                FilterChip::Is(Is::Thread),
            ]
        );

        // Adding a date filter via menu keeps existing filters and terms intact.
        let with_date = apply_chip_to_text(initial, FilterChip::On(Day::Today));
        let parsed_with_date = Query::parse(&with_date);
        assert_eq!(parsed_with_date.on, Some(Day::Today));
        assert_eq!(parsed_with_date.words, ["thermal"]);
        assert_eq!(parsed_with_date.phrases, ["board lock"]);

        // Switching to `after:` clears conflicting `on:`.
        let with_after = apply_chip_to_text(&with_date, FilterChip::After(Day::Date(date(2026, 6, 1))));
        let parsed_after = Query::parse(&with_after);
        assert_eq!(parsed_after.on, None);
        assert_eq!(parsed_after.after, Some(Day::Date(date(2026, 6, 1))));

        // Removing a chip removes only that modifier.
        let removed = remove_chip_from_text(&with_after, &FilterChip::Has(Has::Link));
        let parsed_removed = Query::parse(&removed);
        assert!(!parsed_removed.has.contains(&Has::Link));
        assert!(parsed_removed.is.contains(&Is::Thread));
        assert_eq!(parsed_removed.from, [AuthorFilter::Member { name: "Ada Lovelace".into() }]);

        // Toggling a present chip removes it; toggling again restores it.
        let toggled_off = toggle_chip_in_text(&removed, FilterChip::Is(Is::Thread));
        assert!(Query::parse(&toggled_off).is.is_empty());
        let toggled_on = toggle_chip_in_text(&toggled_off, FilterChip::Is(Is::Thread));
        assert_eq!(Query::parse(&toggled_on).is, [Is::Thread]);

        // Clearing filters preserves plain terms and phrases.
        let terms_only = clear_filters_keep_terms(&with_after);
        let parsed_terms = Query::parse(&terms_only);
        assert_eq!(parsed_terms.filter_count(), 0);
        assert_eq!(parsed_terms.words, ["thermal"]);
        assert_eq!(parsed_terms.phrases, ["board lock"]);
    }

    /// Checks channel browser filtering (all, mine, not joined, private, archived) and sort orders.
    #[test]
    fn channel_browser_filters_and_sorts_accurately() {
        let ts = |s: &str| s.parse::<Timestamp>().unwrap();
        let make = |name: &str, kind: ChannelKind, archived: bool, members: i64, seq: i64, at: &str, joined: bool| BrowseEntry {
            channel: Channel {
                id: ChannelId::new(),
                kind,
                name: name.into(),
                purpose: format!("Purpose for {name}"),
                created_at: ts(at),
                archived,
                member_count: members,
                last_seq: EventSeq(seq),
                ..samples::channel()
            },
            joined,
        };
        let entries = vec![
            make("zebra", ChannelKind::Public, false, 3, 50, "2026-06-05T00:00:00Z", true),
            make("alpha", ChannelKind::Public, false, 12, 10, "2026-06-01T00:00:00Z", false),
            make("secret", ChannelKind::Private, false, 4, 90, "2026-06-08T00:00:00Z", true),
            make("old-launch", ChannelKind::Public, true, 20, 5, "2025-01-01T00:00:00Z", false),
        ];
        let joined = HashSet::new();

        let names = |f: ChannelFilter, s: ChannelSort| -> Vec<String> {
            filter_and_sort_channels(&entries, &joined, f, s, "").into_iter().map(|e| e.channel.name).collect()
        };
        assert_eq!(names(ChannelFilter::All, ChannelSort::NameAsc), ["alpha", "secret", "zebra"]);
        assert_eq!(names(ChannelFilter::All, ChannelSort::NameDesc), ["zebra", "secret", "alpha"]);
        assert_eq!(names(ChannelFilter::All, ChannelSort::MostMembers), ["alpha", "secret", "zebra"]);
        assert_eq!(names(ChannelFilter::All, ChannelSort::Newest), ["secret", "zebra", "alpha"]);
        assert_eq!(names(ChannelFilter::All, ChannelSort::RecentActivity), ["secret", "zebra", "alpha"]);
        assert_eq!(names(ChannelFilter::Mine, ChannelSort::NameAsc), ["secret", "zebra"]);
        assert_eq!(names(ChannelFilter::NotJoined, ChannelSort::NameAsc), ["alpha"]);
        assert_eq!(names(ChannelFilter::Private, ChannelSort::NameAsc), ["secret"]);
        assert_eq!(names(ChannelFilter::Archived, ChannelSort::NameAsc), ["old-launch"]);
    }

    /// Checks people directory filtering by role, text, status, and deactivated exclusion.
    #[test]
    fn people_directory_filters_by_role_and_text() {
        let now: Timestamp = "2026-06-10T10:42:00Z".parse().unwrap();
        let make = |name: &str, title: &str, role: Role, deactivated: bool, tz: Option<&str>, status: Option<&str>| Member {
            id: MemberId::new(),
            display_name: name.into(),
            full_name: format!("{name} Example"),
            title: title.into(),
            time_zone: tz.map(str::to_owned),
            status: status.map(|text| Status { emoji: "wrench".into(), text: text.into(), until: None, pause_notifications: false }),
            role,
            deactivated,
            joined_at: now,
            ..samples::member()
        };
        let list = [
            make("Maya", "Product lead", Role::Owner, false, Some("America/New_York"), None),
            make("Ingrid", "Operations", Role::Admin, false, Some("Europe/Oslo"), Some("In planning")),
            make("Tomás", "Hardware engineer", Role::Member, false, Some("Europe/Madrid"), Some("On the bench")),
            make("Former", "Contractor", Role::Guest, true, None, None),
        ];

        assert_eq!(filter_people(list.iter(), "", RoleFilter::All, now).len(), 3);
        assert_eq!(filter_people(list.iter(), "", RoleFilter::Admin, now).len(), 1);
        assert_eq!(filter_people(list.iter(), "bench", RoleFilter::All, now)[0].display_name, "Tomás");
        assert_eq!(filter_people(list.iter(), "tomas", RoleFilter::All, now)[0].display_name, "Tomás");
        assert_eq!(format_member_local_time(&list[0], now).as_deref(), Some("6:42 AM local"));
        assert_eq!(format_member_local_time(&list[3], now), None);
    }

    /// Checks recent searches deduplicate case-insensitively, keep newest first, and cap length.
    #[test]
    fn recent_searches_deduplicate_and_cap() {
        let mut recent = Vec::new();
        for i in 0..15 {
            record_recent_search(&mut recent, &format!("query-{i}"));
        }
        assert_eq!(recent.len(), MAX_RECENT_SEARCHES);
        assert_eq!(recent[0], "query-14");

        record_recent_search(&mut recent, "QUERY-10");
        assert_eq!(recent[0], "QUERY-10");
        assert_eq!(recent.len(), MAX_RECENT_SEARCHES);

        remove_recent_search(&mut recent, "query-10");
        assert!(!recent.iter().any(|q| q.eq_ignore_ascii_case("query-10")));
    }

    /// Checks tab count formatting helper.
    #[test]
    fn formats_tab_counts() {
        assert_eq!(format_tab_count(0, false), "0");
        assert_eq!(format_tab_count(20, true), "20+");
    }

    /// Checks [`Debounce`] consumes each scheduled lookup at most once regardless of whether
    /// `take_due` (`tick`) or `take` (delayed callback) runs first.
    #[test]
    fn debounce_consumes_at_most_once_per_schedule() {
        let t0: Timestamp = "2026-06-10T10:42:00Z".parse().unwrap();
        let due = t0.saturating_add(SEARCH_DEBOUNCE).unwrap();
        let mut debounce = Debounce::default();

        // `tick` wins first -> delayed callback for the same generation is a no-op.
        let g1 = debounce.schedule(due);
        assert!(!debounce.take_due(t0));
        assert!(debounce.take_due(due));
        assert!(!debounce.take(g1));
        assert!(!debounce.take_due(due));

        // Delayed callback wins first -> later `tick` is a no-op.
        let g2 = debounce.schedule(due);
        assert!(debounce.take(g2));
        assert!(!debounce.take(g2));
        assert!(!debounce.take_due(due));

        // Newer schedule invalidates older generation.
        let g3 = debounce.schedule(due);
        let g4 = debounce.schedule(due);
        assert!(!debounce.take(g3));
        assert!(debounce.take(g4));
    }
}
