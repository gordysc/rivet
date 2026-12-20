//! Conflict-free replicated document engine for collaborative canvases.
//!
//! Each canvas is an ordered list of blocks with stable [`CanvasBlockId`]s. Every mutation is
//! expressed as an idempotent, commutative [`CanvasOp`] so concurrent edits from any number of
//! clients converge to the exact same state regardless of delivery order:
//!
//! - **Block text** uses a Replicated Growable Array (RGA) represented as a rooted tree of
//!   characters keyed by globally unique Lamport [`CharId`]s. Siblings sharing an `origin` sort in
//!   descending [`CharId`] order, preserving contiguous typing from concurrent authors without
//!   interleaving. Deleted characters keep only their [`CharId`] tombstone so deleted text is
//!   dropped from snapshots.
//! - **Block ordering** uses variable-length base-62 [`PositionKey`]s paired with a per-block
//!   last-writer-wins [`Stamp`]. Concurrent moves of different blocks both apply without conflict;
//!   concurrent moves of the same block pick the higher [`Stamp`] deterministically without cycles
//!   or duplication.
//! - **Block attributes** (`kind`, `checked`, `language`, `embed`, and `alive`) are independent
//!   last-writer-wins registers keyed by [`Stamp`].

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::canvas::{
    BlockKind, EmbedTarget, MAX_BLOCK_TEXT, MAX_BLOCKS, MAX_CANVAS_CHARS, MAX_DELETE_RANGES, MAX_INSERT_CHARS, MAX_OPS_PER_BATCH,
    MAX_POSITION_KEY, VersionBlock, check_embed_target, check_language,
};
use crate::{ApiError, CanvasBlockId, CanvasSeq, MemberId, markup};

/// Base-62 alphabet sorted in ascending ASCII byte order for fractional position keys.
const POSITION_ALPHABET: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
/// Length of the deterministic tie-breaker suffix appended to generated position keys.
const TIE_BREAKER_LEN: usize = 6;
/// Maximum dead RGA character tombstones retained in one canvas before compaction prunes them.
pub const MAX_DEAD_CHARS: usize = 100_000;
/// Maximum deleted block tombstones retained in one canvas before compaction prunes them.
pub const MAX_DEAD_BLOCKS: usize = 500;
/// One batch can erase one full block, including repeated or overlapping ranges.
pub const MAX_DELETE_CHARS: usize = MAX_BLOCK_TEXT;
/// One million ticks allow five full canvases of offline typing between synchronizations.
pub const MAX_CLOCK_LEAD: u64 = 1_000_000;
/// Reserve the upper half of the clock space for local work and generated restores.
const MAX_SERVER_CLOCK: u64 = u64::MAX / 2;

/// Lamport timestamp paired with a replica UUID, giving a strict total order over operations.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Stamp {
    /// Logical clock; strictly greater than every clock observed before this operation.
    pub clock: u64,
    /// Client or server replica identifier breaking equal-clock ties deterministically.
    pub replica: Uuid,
}

impl Stamp {
    /// Sentinel lower bound strictly smaller than every valid operation stamp (`clock >= 1`).
    pub const ZERO: Self = Self { clock: 0, replica: Uuid::nil() };

    /// Creates a new stamp at `clock` authored by `replica`.
    #[must_use]
    pub const fn new(clock: u64, replica: Uuid) -> Self {
        Self { clock, replica }
    }
}

/// Globally unique identifier for one character in a block's RGA text tree.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CharId {
    /// Lamport clock assigned to this character (always `>= 1`).
    pub clock: u64,
    /// Replica that inserted this character.
    pub replica: Uuid,
}

impl CharId {
    /// Creates a character ID at `clock` authored by `replica`.
    #[must_use]
    pub const fn new(clock: u64, replica: Uuid) -> Self {
        Self { clock, replica }
    }

    /// Returns the character ID `offset` positions later in the same replica's contiguous run.
    #[must_use]
    pub fn advance(self, offset: u64) -> Option<Self> {
        self.clock.checked_add(offset).map(|clock| Self { clock, replica: self.replica })
    }
}

/// Compact run of contiguous [`CharId`]s from one replica, used in delete operations and snapshots.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CharRange {
    /// First character ID in the run (inclusive).
    pub start: CharId,
    /// Number of consecutive clocks (`start.clock .. start.clock + len`). Must be at least 1.
    pub len: u32,
}

impl CharRange {
    /// Compresses a sequence of [`CharId`]s into the shortest list of contiguous [`CharRange`]s.
    #[must_use]
    pub fn compact(ids: &[CharId]) -> Vec<Self> {
        let mut ranges: Vec<Self> = Vec::new();
        for &id in ids {
            if let Some(last) = ranges.last_mut()
                && last.start.replica == id.replica
                && last.start.clock.checked_add(u64::from(last.len)) == Some(id.clock)
                && let Some(next_len) = last.len.checked_add(1)
            {
                last.len = next_len;
                continue;
            }
            ranges.push(Self { start: id, len: 1 });
        }
        ranges
    }
}

/// Variable-length base-62 fractional index key that orders blocks without pointer cycles.
///
/// Keys consist of ASCII base-62 characters (`0-9`, `A-Z`, `a-z`), are at most [`MAX_POSITION_KEY`]
/// bytes long, and never end in `'0'` so a key strictly smaller than any given key always exists.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PositionKey(String);

impl Default for PositionKey {
    /// Places a block in the middle of an empty document.
    fn default() -> Self {
        Self("V".to_owned())
    }
}

impl PositionKey {
    /// Borrows the single field for exhaustive schema and secret checks.
    #[must_use]
    pub fn as_inner(&self) -> &String {
        let Self(value) = self;
        value
    }

    /// Validates and wraps a raw string as a [`PositionKey`].
    ///
    /// # Errors
    ///
    /// Returns [`ApiError`] if the key is empty, longer than [`MAX_POSITION_KEY`], contains bytes
    /// outside base-62, or ends with `'0'`.
    pub fn parse(raw: String) -> Result<Self, ApiError> {
        if raw.is_empty() || raw.len() > MAX_POSITION_KEY {
            return Err(ApiError::invalid("That block position key isn't valid."));
        }
        let bytes = raw.as_bytes();
        if !bytes.iter().all(|&b| digit_index(b).is_some()) || bytes.last() == Some(&b'0') {
            return Err(ApiError::invalid("That block position key isn't valid."));
        }
        Ok(Self(raw))
    }

    /// Borrows the underlying base-62 string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Generates a key strictly between `left` and `right`, appending a deterministic suffix from
    /// `tie_breaker` so concurrent replicas inserting in the same gap do not collide.
    ///
    /// Returns `None` if `left >= right` or the gap would exceed [`MAX_POSITION_KEY`].
    #[must_use]
    pub fn between(left: Option<&Self>, right: Option<&Self>, tie_breaker: Stamp) -> Option<Self> {
        let left_bytes = left.map(|k| k.0.as_bytes());
        let right_bytes = right.map(|k| k.0.as_bytes());
        let mut out: Vec<u8> = Vec::new();
        // `bounded_right` stays true only while `out` equals the prefix of `right_bytes`.
        let mut bounded_right = right_bytes.is_some();
        let mut i = 0;

        loop {
            let l = left_bytes.and_then(|b| b.get(i).copied()).and_then(digit_index).unwrap_or(0);
            let r = if bounded_right {
                // `None` means `left` matched all of `right`, so `left >= right`.
                let byte = right_bytes.and_then(|b| b.get(i).copied())?;
                digit_index(byte)?
            } else {
                POSITION_ALPHABET.len()
            };

            if l > r {
                return None;
            }
            if r - l > 1 {
                let mid = l + (r - l) / 2;
                out.push(POSITION_ALPHABET[mid]);
                break;
            }
            out.push(POSITION_ALPHABET[l]);
            if r == l + 1 {
                bounded_right = false;
            }
            i += 1;
            if out.len() >= MAX_POSITION_KEY.saturating_sub(TIE_BREAKER_LEN) {
                return None;
            }
        }

        // Mix the stamp's clock and replica UUID into 6 base-62 digits, forcing the final digit
        // to be non-zero so the invariant "never ends in '0'" holds.
        let mut hash = mix_stamp(tie_breaker);
        for slot in 0..TIE_BREAKER_LEN {
            let byte = if slot + 1 == TIE_BREAKER_LEN {
                let idx = 1 + (hash as usize % (POSITION_ALPHABET.len() - 1));
                POSITION_ALPHABET[idx]
            } else {
                let idx = hash as usize % POSITION_ALPHABET.len();
                POSITION_ALPHABET[idx]
            };
            out.push(byte);
            hash = splitmix64(hash);
        }

        // SAFETY-free UTF-8 conversion: every byte came from ASCII `POSITION_ALPHABET`.
        let key = String::from_utf8(out).ok()?;
        Some(Self(key))
    }
}

/// Maps an ASCII base-62 byte to its `0..62` index.
fn digit_index(byte: u8) -> Option<usize> {
    match byte {
        b'0'..=b'9' => Some(usize::from(byte - b'0')),
        b'A'..=b'Z' => Some(10 + usize::from(byte - b'A')),
        b'a'..=b'z' => Some(36 + usize::from(byte - b'a')),
        _ => None,
    }
}

/// Mixes a [`Stamp`] into a well-distributed 64-bit value for position tie-breaking.
fn mix_stamp(stamp: Stamp) -> u64 {
    let bytes = stamp.replica.as_bytes();
    let hi = u64::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7]]);
    let lo = u64::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]]);
    splitmix64(stamp.clock ^ splitmix64(hi) ^ splitmix64(lo.rotate_left(17)))
}

/// SplitMix64 mixing step used for deterministic tie-breaking.
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// One node in a block's RGA character tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RgaNode {
    /// Character immediately to the left when this character was inserted, or `None` at start.
    origin: Option<CharId>,
    /// Stored Unicode scalar value, or `'\0'` once tombstoned so deleted text is not retained.
    ch: char,
}

/// One run-length-encoded segment of an [`RgaText`] snapshot.
///
/// A live run stores its UTF-8 characters in `text` with `deleted_len == 0`. A deleted run stores
/// `deleted_len > 0` with empty `text`, so deleted text never sits in database snapshots.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RgaRun {
    /// Character ID of the first element in this run.
    pub start: CharId,
    /// Parent character ID of the first element; subsequent elements chain off the previous ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<CharId>,
    /// Live UTF-8 characters when this run is visible; empty for deleted runs.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// Number of consecutive tombstoned characters when this run is deleted.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub deleted_len: u32,
}

/// Serde skip helper for zero `u32` fields.
fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// Serializable snapshot of one block's RGA text state.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RgaSnapshot {
    /// Run-length-encoded character tree nodes in DFS order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<RgaRun>,
    /// Tombstones received before their matching inserts (rare out-of-order deliveries).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_deletes: Vec<CharRange>,
}

/// Replicated Growable Array for one block's mrkdwn text.
///
/// Stores the full `(id -> (origin, ch))` tree and a `deleted` tombstone set. Because tree edges
/// and set membership are union-only and sibling order depends solely on descending [`CharId`],
/// applying the same operations in any order produces the identical linearized text.
#[derive(Clone, Debug, Default)]
pub struct RgaText {
    /// Every inserted character node, live or tombstoned.
    nodes: HashMap<CharId, RgaNode>,
    /// Children of each `origin`, sorted in descending [`CharId`] order via [`Reverse`].
    children: HashMap<Option<CharId>, BTreeSet<Reverse<CharId>>>,
    /// Set of tombstoned character IDs (may include IDs whose insert has not arrived yet).
    deleted: HashSet<CharId>,
}

impl RgaText {
    /// Reconstructs an [`RgaText`] from its run-length-encoded [`RgaSnapshot`].
    #[must_use]
    pub fn from_snapshot(snapshot: &RgaSnapshot) -> Self {
        let mut text = Self::default();
        for run in &snapshot.runs {
            if run.deleted_len > 0 {
                for offset in 0..run.deleted_len {
                    let Some(id) = run.start.advance(u64::from(offset)) else { break };
                    let parent = if offset == 0 { run.origin } else { run.start.advance(u64::from(offset - 1)) };
                    text.deleted.insert(id);
                    if text.nodes.insert(id, RgaNode { origin: parent, ch: '\0' }).is_none() {
                        text.children.entry(parent).or_default().insert(Reverse(id));
                    }
                }
            } else if !run.text.is_empty() {
                text.insert_run(run.start, run.origin, &run.text);
            }
        }
        text.delete_ranges(&snapshot.pending_deletes);
        text
    }

    /// Serializes this RGA text into a run-length-encoded [`RgaSnapshot`].
    #[must_use]
    pub fn to_snapshot(&self) -> RgaSnapshot {
        let order = self.linearize_all();
        let mut runs: Vec<RgaRun> = Vec::new();
        // Track the run length so long inserts need only one pass.
        let mut last_len = 0u64;

        for id in order {
            let Some(&node) = self.nodes.get(&id) else { continue };
            let is_deleted = self.deleted.contains(&id);

            // Extend the current run when `id` continues the same replica, clock+1, parent chain,
            // and deleted status.
            if let Some(last) = runs.last_mut() {
                let expected_prev = last.start.advance(last_len.saturating_sub(1));
                let expected_next = last.start.advance(last_len);
                let same_kind = (last.deleted_len > 0) == is_deleted;
                if same_kind && expected_next == Some(id) && node.origin == expected_prev {
                    last_len += 1;
                    if is_deleted {
                        if let Some(next_del) = last.deleted_len.checked_add(1) {
                            last.deleted_len = next_del;
                            continue;
                        }
                    } else {
                        last.text.push(node.ch);
                        continue;
                    }
                }
            }

            last_len = 1;
            if is_deleted {
                runs.push(RgaRun { start: id, origin: node.origin, text: String::new(), deleted_len: 1 });
            } else {
                let mut s = String::new();
                s.push(node.ch);
                runs.push(RgaRun { start: id, origin: node.origin, text: s, deleted_len: 0 });
            }
        }

        let mut orphan_deletes: Vec<CharId> = self.deleted.iter().copied().filter(|id| !self.nodes.contains_key(id)).collect();
        orphan_deletes.sort_unstable();
        let pending_deletes = CharRange::compact(&orphan_deletes);
        RgaSnapshot { runs, pending_deletes }
    }

    /// Inserts a contiguous run of characters starting at `start` after `origin`.
    ///
    /// Returns `true` if at least one character was newly inserted. Already-present character IDs
    /// are skipped so reapplying the same insert is idempotent.
    pub fn insert_run(&mut self, start: CharId, origin: Option<CharId>, text: &str) -> bool {
        let mut changed = false;
        let mut prev_id = origin;
        for (idx, ch) in text.chars().enumerate() {
            let Some(id) = start.advance(idx as u64) else { break };
            if !self.nodes.contains_key(&id) {
                let stored = if self.deleted.contains(&id) { '\0' } else { ch };
                self.nodes.insert(id, RgaNode { origin: prev_id, ch: stored });
                self.children.entry(prev_id).or_default().insert(Reverse(id));
                changed = true;
            }
            prev_id = Some(id);
        }
        changed
    }

    /// Marks every character ID in `ranges` as deleted, returning `true` if any ID was newly added.
    pub fn delete_ranges(&mut self, ranges: &[CharRange]) -> bool {
        let mut changed = false;
        for range in ranges {
            for offset in 0..range.len {
                let Some(id) = range.start.advance(u64::from(offset)) else { break };
                if self.deleted.insert(id) {
                    if let Some(node) = self.nodes.get_mut(&id) {
                        node.ch = '\0';
                    }
                    changed = true;
                }
            }
        }
        changed
    }

    /// Returns the linearized visible characters paired with their [`CharId`]s.
    #[must_use]
    pub fn visible_chars(&self) -> Vec<(CharId, char)> {
        let mut out = Vec::new();
        for id in self.linearize_reachable() {
            if !self.deleted.contains(&id)
                && let Some(node) = self.nodes.get(&id)
            {
                out.push((id, node.ch));
            }
        }
        out
    }

    /// Returns the current visible text string for this block.
    #[must_use]
    pub fn visible_text(&self) -> String {
        let mut out = String::new();
        for id in self.linearize_reachable() {
            if !self.deleted.contains(&id)
                && let Some(node) = self.nodes.get(&id)
            {
                out.push(node.ch);
            }
        }
        out
    }

    /// Number of visible Unicode scalar values in this block.
    #[must_use]
    pub fn visible_len(&self) -> usize {
        self.linearize_reachable().into_iter().filter(|id| !self.deleted.contains(id)).count()
    }

    /// Number of tombstoned nodes currently held by this block.
    #[must_use]
    pub fn dead_len(&self) -> usize {
        self.deleted.len()
    }

    /// Returns the highest Lamport clock appearing in any node or tombstone in this block.
    #[must_use]
    pub fn max_clock(&self) -> u64 {
        let node_max = self.nodes.keys().map(|id| id.clock).max().unwrap_or(0);
        let del_max = self.deleted.iter().map(|id| id.clock).max().unwrap_or(0);
        node_max.max(del_max)
    }

    /// Tests whether an insert reached this replica, including a since-deleted character.
    #[must_use]
    pub fn contains(&self, id: CharId) -> bool {
        self.nodes.contains_key(&id)
    }

    /// Returns the visible character offset immediately after `anchor`, walking through tombstones
    /// when `anchor` itself was deleted.
    ///
    /// Returns `None` if `anchor` is not in the character tree.
    #[must_use]
    pub fn visible_offset_after(&self, anchor: CharId) -> Option<usize> {
        if !self.nodes.contains_key(&anchor) {
            return None;
        }
        let mut offset = 0;
        for id in self.linearize_reachable() {
            if !self.deleted.contains(&id) {
                offset += 1;
            }
            if id == anchor {
                return Some(offset);
            }
        }
        None
    }

    /// Returns `anchor` if it is still visible, or the nearest visible character before it.
    #[must_use]
    pub fn nearest_visible_at_or_before(&self, anchor: CharId) -> Option<CharId> {
        if !self.nodes.contains_key(&anchor) {
            return None;
        }
        let mut last_visible = None;
        for id in self.linearize_reachable() {
            if !self.deleted.contains(&id) {
                last_visible = Some(id);
            }
            if id == anchor {
                return last_visible;
            }
        }
        None
    }

    /// Finds `anchor` or the closest earlier character in this tree that still exists in
    /// `restored`.
    #[must_use]
    pub fn surviving_at_or_before(&self, anchor: CharId, restored: &Self) -> Option<CharId> {
        let order = self.linearize_reachable();
        let index = order.iter().position(|id| *id == anchor)?;
        order[..=index].iter().rev().copied().find(|id| restored.contains(*id))
    }

    /// Finds the closest earlier anchor that survived a reload and predates the pending insert.
    ///
    /// Walk the old order including tombstones. Local deletes can hide the original anchor.
    #[must_use]
    pub fn surviving_predecessor(&self, anchor: CharId, restored: &Self, start: CharId) -> Option<CharId> {
        let order = self.linearize_reachable();
        let index = order.iter().position(|id| *id == anchor)?;
        order[..index].iter().rev().copied().find(|id| id.clock < start.clock && restored.contains(*id))
    }

    /// Threads the visible characters into a single chain in their current display order.
    fn prune(&mut self) {
        let mut clean = Self::default();
        let mut origin = None;
        for (id, ch) in self.visible_chars() {
            clean.nodes.insert(id, RgaNode { origin, ch });
            clean.children.entry(origin).or_default().insert(Reverse(id));
            origin = Some(id);
        }
        *self = clean;
    }

    /// Iterative pre-order DFS of every node reachable from the root (`origin == None`).
    ///
    /// Using an explicit stack avoids call-stack overflow on long sequential paragraphs.
    fn linearize_reachable(&self) -> Vec<CharId> {
        let mut order = Vec::with_capacity(self.nodes.len());
        let mut stack: Vec<CharId> = Vec::new();
        if let Some(root_kids) = self.children.get(&None) {
            // `BTreeSet<Reverse<CharId>>` iterates in descending `CharId` order; pushing in
            // reverse onto a LIFO stack pops them in descending `CharId` order.
            for &Reverse(id) in root_kids.iter().rev() {
                stack.push(id);
            }
        }
        while let Some(id) = stack.pop() {
            order.push(id);
            if let Some(kids) = self.children.get(&Some(id)) {
                for &Reverse(child) in kids.iter().rev() {
                    stack.push(child);
                }
            }
        }
        order
    }

    /// Linearizes reachable nodes first, then appends any unreachable nodes (whose `origin` has
    /// not arrived yet) in sorted [`CharId`] order so snapshots never drop out-of-order nodes.
    fn linearize_all(&self) -> Vec<CharId> {
        let mut order = self.linearize_reachable();
        if order.len() < self.nodes.len() {
            let visited: HashSet<CharId> = order.iter().copied().collect();
            let mut rest: Vec<CharId> = self.nodes.keys().copied().filter(|id| !visited.contains(id)).collect();
            rest.sort_unstable();
            order.extend(rest);
        }
        order
    }
}

/// Serializable snapshot of one block's CRDT state.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockSnapshot {
    /// Stable block identifier.
    pub id: CanvasBlockId,
    /// Whether this block is currently live (`false` means deleted tombstone).
    pub alive: bool,
    /// Last-writer-wins stamp for [`alive`](Self::alive).
    pub alive_stamp: Stamp,
    /// Fractional ordering key among live blocks.
    pub position: PositionKey,
    /// Last-writer-wins stamp for [`position`](Self::position).
    pub position_stamp: Stamp,
    /// Structural block kind.
    pub kind: BlockKind,
    /// Last-writer-wins stamp for [`kind`](Self::kind).
    pub kind_stamp: Stamp,
    /// Checklist completion state (meaningful for [`BlockKind::Checklist`]).
    #[serde(default)]
    pub checked: bool,
    /// Last-writer-wins stamp for [`checked`](Self::checked).
    #[serde(default)]
    pub checked_stamp: Stamp,
    /// Optional code block language tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Last-writer-wins stamp for [`language`](Self::language).
    #[serde(default)]
    pub language_stamp: Stamp,
    /// Optional embed target (meaningful for [`BlockKind::Embed`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embed: Option<EmbedTarget>,
    /// Last-writer-wins stamp for [`embed`](Self::embed).
    #[serde(default)]
    pub embed_stamp: Stamp,
    /// Run-length-encoded RGA text state for this block.
    #[serde(default)]
    pub text: RgaSnapshot,
}

/// In-memory CRDT state for one block.
#[derive(Clone, Debug)]
pub struct BlockState {
    /// Stable block identifier.
    pub id: CanvasBlockId,
    /// Whether this block is currently live.
    pub alive: bool,
    /// LWW stamp controlling [`alive`](Self::alive).
    pub alive_stamp: Stamp,
    /// Fractional ordering key.
    pub position: PositionKey,
    /// LWW stamp controlling [`position`](Self::position).
    pub position_stamp: Stamp,
    /// Structural kind.
    pub kind: BlockKind,
    /// LWW stamp controlling [`kind`](Self::kind).
    pub kind_stamp: Stamp,
    /// Checklist state.
    pub checked: bool,
    /// LWW stamp controlling [`checked`](Self::checked).
    pub checked_stamp: Stamp,
    /// Code block language label.
    pub language: Option<String>,
    /// LWW stamp controlling [`language`](Self::language).
    pub language_stamp: Stamp,
    /// Embed target reference.
    pub embed: Option<EmbedTarget>,
    /// LWW stamp controlling [`embed`](Self::embed).
    pub embed_stamp: Stamp,
    /// RGA character tree for the block's text.
    pub text: RgaText,
}

impl BlockState {
    /// Placeholder state created when an attribute or text op arrives before `CreateBlock`.
    fn placeholder(id: CanvasBlockId) -> Self {
        Self {
            id,
            alive: false,
            alive_stamp: Stamp::ZERO,
            // Deterministic fallback key replaced as soon as `CreateBlock` or `MoveBlock` arrives.
            position: PositionKey::default(),
            position_stamp: Stamp::ZERO,
            kind: BlockKind::Paragraph,
            kind_stamp: Stamp::ZERO,
            checked: false,
            checked_stamp: Stamp::ZERO,
            language: None,
            language_stamp: Stamp::ZERO,
            embed: None,
            embed_stamp: Stamp::ZERO,
            text: RgaText::default(),
        }
    }

    /// Reconstructs a [`BlockState`] from its serialized [`BlockSnapshot`].
    #[must_use]
    pub fn from_snapshot(snap: &BlockSnapshot) -> Self {
        Self {
            id: snap.id,
            alive: snap.alive,
            alive_stamp: snap.alive_stamp,
            position: snap.position.clone(),
            position_stamp: snap.position_stamp,
            kind: snap.kind,
            kind_stamp: snap.kind_stamp,
            checked: snap.checked,
            checked_stamp: snap.checked_stamp,
            language: snap.language.clone(),
            language_stamp: snap.language_stamp,
            embed: snap.embed.clone(),
            embed_stamp: snap.embed_stamp,
            text: RgaText::from_snapshot(&snap.text),
        }
    }

    /// Serializes this block into a [`BlockSnapshot`].
    #[must_use]
    pub fn to_snapshot(&self) -> BlockSnapshot {
        BlockSnapshot {
            id: self.id,
            alive: self.alive,
            alive_stamp: self.alive_stamp,
            position: self.position.clone(),
            position_stamp: self.position_stamp,
            kind: self.kind,
            kind_stamp: self.kind_stamp,
            checked: self.checked,
            checked_stamp: self.checked_stamp,
            language: self.language.clone(),
            language_stamp: self.language_stamp,
            embed: self.embed.clone(),
            embed_stamp: self.embed_stamp,
            text: self.text.to_snapshot(),
        }
    }

    /// Highest Lamport clock observed anywhere inside this block.
    #[must_use]
    pub fn max_clock(&self) -> u64 {
        self.alive_stamp
            .clock
            .max(self.position_stamp.clock)
            .max(self.kind_stamp.clock)
            .max(self.checked_stamp.clock)
            .max(self.language_stamp.clock)
            .max(self.embed_stamp.clock)
            .max(self.text.max_clock())
    }
}

/// Serializable full CRDT state of a canvas, stored in Postgres and sent on initial load or reload.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasSnapshot {
    /// Snapshot schema version (currently `1`).
    #[serde(default = "default_snapshot_version")]
    pub version: u32,
    /// Highest observed clock, even when cleanup removed the edit that set it.
    #[serde(default)]
    pub max_clock: u64,
    /// Every block (live and deleted tombstones), sorted by block ID for deterministic output.
    #[serde(default)]
    pub blocks: Vec<BlockSnapshot>,
}

/// Default CRDT snapshot format version.
fn default_snapshot_version() -> u32 {
    1
}

/// One atomic CRDT operation on a canvas.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CanvasOp {
    /// Creates (or revives) a block at `position` with initial attributes.
    CreateBlock {
        /// Stable block identifier.
        block: CanvasBlockId,
        /// Initial structural kind.
        kind: BlockKind,
        /// Fractional position key placing this block relative to others.
        position: PositionKey,
        /// Lamport stamp for the creation.
        stamp: Stamp,
        /// Initial checklist state (for [`BlockKind::Checklist`]).
        #[serde(default)]
        checked: bool,
        /// Initial code language tag (for [`BlockKind::Code`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        /// Initial embed target (for [`BlockKind::Embed`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        embed: Option<EmbedTarget>,
    },
    /// Soft-deletes a block using LWW semantics on `alive`.
    DeleteBlock {
        /// Block to delete.
        block: CanvasBlockId,
        /// Lamport stamp for the deletion.
        stamp: Stamp,
    },
    /// Moves a block to a new fractional `position` using LWW semantics.
    MoveBlock {
        /// Block to move.
        block: CanvasBlockId,
        /// New fractional position key.
        position: PositionKey,
        /// Lamport stamp for the move.
        stamp: Stamp,
    },
    /// Changes a block's structural [`BlockKind`].
    SetBlockKind {
        /// Target block.
        block: CanvasBlockId,
        /// New kind.
        kind: BlockKind,
        /// Lamport stamp for the change.
        stamp: Stamp,
    },
    /// Sets a checklist block's `checked` flag.
    SetBlockChecked {
        /// Target block.
        block: CanvasBlockId,
        /// New checked state.
        checked: bool,
        /// Lamport stamp for the change.
        stamp: Stamp,
    },
    /// Sets or clears a code block's `language` label.
    SetBlockLanguage {
        /// Target block.
        block: CanvasBlockId,
        /// New language label, or `None` to clear.
        language: Option<String>,
        /// Lamport stamp for the change.
        stamp: Stamp,
    },
    /// Sets or clears an embed block's target.
    SetBlockEmbed {
        /// Target block.
        block: CanvasBlockId,
        /// New embed target, or `None` to clear.
        embed: Option<EmbedTarget>,
        /// Lamport stamp for the change.
        stamp: Stamp,
    },
    /// Inserts a contiguous run of UTF-8 characters into a block's RGA text tree.
    InsertText {
        /// Target block.
        block: CanvasBlockId,
        /// Character ID of the first character in `text`; subsequent chars increment `clock` by 1.
        start: CharId,
        /// Parent character immediately to the left of the insert, or `None` at start of block.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<CharId>,
        /// Characters to insert (up to [`MAX_INSERT_CHARS`] scalar values).
        text: String,
    },
    /// Deletes one or more ranges of character IDs from a block's RGA text tree.
    DeleteText {
        /// Target block.
        block: CanvasBlockId,
        /// Contiguous character ID ranges to tombstone.
        targets: Vec<CharRange>,
    },
}

/// One committed batch in a canvas's operation log (`canvas_ops`).
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasLogEntry {
    /// Per-canvas sequence position assigned by the server.
    pub seq: CanvasSeq,
    /// Client-generated batch ID used for idempotent retries.
    pub op_id: Uuid,
    /// Member who submitted this batch.
    pub author: MemberId,
    /// Operations applied in this batch.
    pub ops: Vec<CanvasOp>,
    /// When the server committed this batch.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
}

/// Pure in-memory CRDT state of a canvas document.
#[derive(Clone, Debug, Default)]
pub struct CanvasState {
    /// All known blocks (live and tombstoned) indexed by their stable ID.
    blocks: HashMap<CanvasBlockId, BlockState>,
    /// Highest Lamport clock observed across all applied operations.
    max_clock: u64,
}

impl CanvasState {
    /// Creates an empty canvas state with no blocks.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reconstructs a [`CanvasState`] from a serialized [`CanvasSnapshot`].
    #[must_use]
    pub fn from_snapshot(snapshot: &CanvasSnapshot) -> Self {
        let mut state = Self::new();
        state.max_clock = snapshot.max_clock;
        for snap in &snapshot.blocks {
            let block = BlockState::from_snapshot(snap);
            state.max_clock = state.max_clock.max(block.max_clock());
            state.blocks.insert(block.id, block);
        }
        state
    }

    /// Serializes this state into a deterministic [`CanvasSnapshot`].
    #[must_use]
    pub fn to_snapshot(&self) -> CanvasSnapshot {
        let mut blocks: Vec<BlockSnapshot> = self.blocks.values().map(BlockState::to_snapshot).collect();
        blocks.sort_by_key(|b| b.id);
        CanvasSnapshot { version: default_snapshot_version(), max_clock: self.max_clock, blocks }
    }

    /// Highest Lamport clock observed so far.
    #[must_use]
    pub fn max_clock(&self) -> u64 {
        self.max_clock
    }

    /// Looks up a block (live or deleted) by ID.
    #[must_use]
    pub fn block(&self, id: CanvasBlockId) -> Option<&BlockState> {
        self.blocks.get(&id)
    }

    /// Returns all currently live blocks sorted in deterministic display order `(position, id)`.
    #[must_use]
    pub fn ordered_blocks(&self) -> Vec<&BlockState> {
        let mut live: Vec<&BlockState> = self.blocks.values().filter(|b| b.alive).collect();
        live.sort_by(|a, b| a.position.cmp(&b.position).then_with(|| a.id.cmp(&b.id)));
        live
    }

    /// Returns the number of live blocks.
    #[must_use]
    pub fn live_block_count(&self) -> usize {
        self.blocks.values().filter(|b| b.alive).count()
    }

    /// Validates a client batch before applying it.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError`] if the batch is empty, exceeds [`MAX_OPS_PER_BATCH`], contains an
    /// invalid position key, invalid stamp/origin ordering, overlong text, or invalid embed URL.
    pub fn validate_batch(ops: &[CanvasOp]) -> Result<(), ApiError> {
        if ops.is_empty() {
            return Err(ApiError::invalid("Send at least one edit operation."));
        }
        if ops.len() > MAX_OPS_PER_BATCH {
            return Err(ApiError::invalid(format!("One edit batch can hold up to {MAX_OPS_PER_BATCH} operations.")));
        }
        let mut remaining = MAX_DELETE_CHARS;
        for op in ops {
            validate_op(op)?;
            if let CanvasOp::DeleteText { targets, .. } = op {
                for range in targets {
                    remaining = remaining
                        .checked_sub(range.len as usize)
                        .ok_or_else(|| ApiError::invalid(format!("Delete at most {MAX_DELETE_CHARS} characters in one batch.")))?;
                }
            }
        }
        Ok(())
    }

    /// Validates and applies one batch in causal order to a private working copy.
    ///
    /// The server discards this copy on error. Other replicas can still merge log entries in any order.
    ///
    /// # Errors
    ///
    /// Returns a conflict for missing dependencies. Rejects malformed batches and excessive clocks.
    pub fn apply_validated_batch(&mut self, ops: &[CanvasOp]) -> Result<bool, ApiError> {
        Self::validate_batch(ops)?;
        let ceiling = self.max_clock.saturating_add(MAX_CLOCK_LEAD).min(MAX_SERVER_CLOCK);
        let mut changed = false;
        for op in ops {
            // Never expand ranges before validate_batch checks their combined size.
            let known = match op {
                CanvasOp::InsertText { block, origin, .. } => {
                    self.block(*block).is_some_and(|b| b.alive && origin.is_none_or(|id| b.text.contains(id)))
                }
                CanvasOp::DeleteText { block, targets } => self.block(*block).is_some_and(|b| {
                    b.alive
                        && targets.iter().all(|r| (0..r.len).all(|i| r.start.advance(u64::from(i)).is_some_and(|id| b.text.contains(id))))
                }),
                CanvasOp::CreateBlock { .. } => true,
                CanvasOp::DeleteBlock { block, .. }
                | CanvasOp::MoveBlock { block, .. }
                | CanvasOp::SetBlockChecked { block, .. }
                | CanvasOp::SetBlockKind { block, .. }
                | CanvasOp::SetBlockLanguage { block, .. }
                | CanvasOp::SetBlockEmbed { block, .. } => self.block(*block).is_some_and(|b| b.alive),
            };
            if !known {
                return Err(ApiError::conflict("This edit refers to missing content. Reload the canvas and retry."));
            }
            changed |= self.apply_op(op);
            if self.max_clock > ceiling {
                return Err(ApiError::invalid("The edit clock is too far ahead. Reload the canvas and retry."));
            }
        }
        Ok(changed)
    }

    /// Checks every stored block and character, including unreachable nodes and pending deletes.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError`] if any canvas size limit is exceeded.
    pub fn check_bounds(&self) -> Result<(), ApiError> {
        let mut live_blocks = 0usize;
        let mut total_chars = 0usize;
        if self.blocks.len() > MAX_BLOCKS + MAX_DEAD_BLOCKS {
            return Err(ApiError::invalid("This canvas has too many stored blocks. Remove unused blocks and retry."));
        }
        let mut stored = 0;
        for block in self.blocks.values() {
            let text = &block.text;
            let orphans = text.deleted.iter().filter(|id| !text.nodes.contains_key(id)).count();
            stored += text.nodes.len() + orphans;
            if stored > MAX_CANVAS_CHARS + MAX_DEAD_CHARS {
                return Err(ApiError::invalid("This canvas has too many stored characters. Shorten the text and retry."));
            }
            // Include unreachable inserts in the block limit even when the block is deleted.
            let len = text.nodes.len() + orphans - text.deleted.len();
            if len > MAX_BLOCK_TEXT {
                return Err(ApiError::invalid(format!("A block can hold up to {MAX_BLOCK_TEXT} characters.")));
            }
            if !block.alive {
                continue;
            }
            live_blocks += 1;
            if live_blocks > MAX_BLOCKS {
                return Err(ApiError::invalid(format!("A canvas can hold up to {MAX_BLOCKS} blocks.")));
            }
            total_chars = total_chars.saturating_add(len);
            if total_chars > MAX_CANVAS_CHARS {
                return Err(ApiError::invalid(format!("A canvas can hold up to {MAX_CANVAS_CHARS} characters.")));
            }
        }
        Ok(())
    }

    /// Applies one [`CanvasOp`] idempotently and returns `true` if it changed any field or tree.
    pub fn apply_op(&mut self, op: &CanvasOp) -> bool {
        match op {
            CanvasOp::CreateBlock { block, kind, position, stamp, checked, language, embed } => {
                self.max_clock = self.max_clock.max(stamp.clock);
                let entry = self.blocks.entry(*block).or_insert_with(|| BlockState::placeholder(*block));
                let mut changed = false;
                if *stamp > entry.alive_stamp {
                    entry.alive = true;
                    entry.alive_stamp = *stamp;
                    changed = true;
                }
                if *stamp > entry.position_stamp {
                    entry.position = position.clone();
                    entry.position_stamp = *stamp;
                    changed = true;
                }
                if *stamp > entry.kind_stamp {
                    entry.kind = *kind;
                    entry.kind_stamp = *stamp;
                    changed = true;
                }
                if *stamp > entry.checked_stamp {
                    entry.checked = *checked;
                    entry.checked_stamp = *stamp;
                    changed = true;
                }
                if *stamp > entry.language_stamp {
                    entry.language = language.clone();
                    entry.language_stamp = *stamp;
                    changed = true;
                }
                if *stamp > entry.embed_stamp {
                    entry.embed = embed.clone();
                    entry.embed_stamp = *stamp;
                    changed = true;
                }
                changed
            }
            CanvasOp::DeleteBlock { block, stamp } => {
                self.max_clock = self.max_clock.max(stamp.clock);
                let entry = self.blocks.entry(*block).or_insert_with(|| BlockState::placeholder(*block));
                // Remove-wins tie-break when an equal stamp creates and deletes the same block.
                if *stamp > entry.alive_stamp || (*stamp == entry.alive_stamp && entry.alive) {
                    entry.alive = false;
                    entry.alive_stamp = *stamp;
                    true
                } else {
                    false
                }
            }
            CanvasOp::MoveBlock { block, position, stamp } => {
                self.max_clock = self.max_clock.max(stamp.clock);
                let entry = self.blocks.entry(*block).or_insert_with(|| BlockState::placeholder(*block));
                if *stamp > entry.position_stamp {
                    entry.position = position.clone();
                    entry.position_stamp = *stamp;
                    true
                } else {
                    false
                }
            }
            CanvasOp::SetBlockKind { block, kind, stamp } => {
                self.max_clock = self.max_clock.max(stamp.clock);
                let entry = self.blocks.entry(*block).or_insert_with(|| BlockState::placeholder(*block));
                if *stamp > entry.kind_stamp {
                    entry.kind = *kind;
                    entry.kind_stamp = *stamp;
                    true
                } else {
                    false
                }
            }
            CanvasOp::SetBlockChecked { block, checked, stamp } => {
                self.max_clock = self.max_clock.max(stamp.clock);
                let entry = self.blocks.entry(*block).or_insert_with(|| BlockState::placeholder(*block));
                if *stamp > entry.checked_stamp {
                    entry.checked = *checked;
                    entry.checked_stamp = *stamp;
                    true
                } else {
                    false
                }
            }
            CanvasOp::SetBlockLanguage { block, language, stamp } => {
                self.max_clock = self.max_clock.max(stamp.clock);
                let entry = self.blocks.entry(*block).or_insert_with(|| BlockState::placeholder(*block));
                if *stamp > entry.language_stamp {
                    entry.language = language.clone();
                    entry.language_stamp = *stamp;
                    true
                } else {
                    false
                }
            }
            CanvasOp::SetBlockEmbed { block, embed, stamp } => {
                self.max_clock = self.max_clock.max(stamp.clock);
                let entry = self.blocks.entry(*block).or_insert_with(|| BlockState::placeholder(*block));
                if *stamp > entry.embed_stamp {
                    entry.embed = embed.clone();
                    entry.embed_stamp = *stamp;
                    true
                } else {
                    false
                }
            }
            CanvasOp::InsertText { block, start, origin, text } => {
                let len = text.chars().count() as u64;
                if let Some(last) = start.advance(len.saturating_sub(1)) {
                    self.max_clock = self.max_clock.max(last.clock);
                }
                let entry = self.blocks.entry(*block).or_insert_with(|| BlockState::placeholder(*block));
                entry.text.insert_run(*start, *origin, text)
            }
            CanvasOp::DeleteText { block, targets } => {
                for range in targets {
                    if let Some(last) = range.start.advance(u64::from(range.len).saturating_sub(1)) {
                        self.max_clock = self.max_clock.max(last.clock);
                    }
                }
                let entry = self.blocks.entry(*block).or_insert_with(|| BlockState::placeholder(*block));
                entry.text.delete_ranges(targets)
            }
        }
    }

    /// Applies a slice of operations in order, returning `true` if any operation changed state.
    pub fn apply_ops(&mut self, ops: &[CanvasOp]) -> bool {
        let mut changed = false;
        for op in ops {
            if self.apply_op(op) {
                changed = true;
            }
        }
        changed
    }

    /// Drops deleted blocks and characters once either storage budget runs out.
    ///
    /// A true result starts a new replay window. Every older replica must load this snapshot.
    pub fn compact_tombstones_if_needed(&mut self, max_dead_chars: usize, max_dead_blocks: usize) -> bool {
        let dead_blocks = self.blocks.len() - self.live_block_count();
        let dead_chars: usize = self.blocks.values().map(|b| if b.alive { b.text.dead_len() } else { b.text.nodes.len() }).sum();
        if dead_blocks <= max_dead_blocks.min(MAX_DEAD_BLOCKS) && dead_chars <= max_dead_chars.min(MAX_DEAD_CHARS) {
            return false;
        }
        self.blocks.retain(|_, b| b.alive);
        for block in self.blocks.values_mut().filter(|b| b.text.dead_len() > 0) {
            block.text.prune();
        }
        true
    }

    /// Captures the live blocks in display order as a [`Vec<VersionBlock>`] for version history.
    #[must_use]
    pub fn to_version_blocks(&self) -> Vec<VersionBlock> {
        self.ordered_blocks()
            .into_iter()
            .map(|b| VersionBlock {
                id: b.id,
                kind: b.kind,
                text: b.text.visible_text(),
                checked: b.checked,
                language: b.language.clone(),
                embed: b.embed.clone(),
            })
            .collect()
    }

    /// Builds CRDT operations that transform this state into `target` blocks using fresh Lamport
    /// clocks authored by `replica`.
    ///
    /// Restoring via CRDT operations lets every live client converge seamlessly without a forced
    /// reset while preserving full version history.
    #[must_use]
    pub fn diff_to_restore(&self, target: &[VersionBlock], replica: Uuid) -> Vec<CanvasOp> {
        let mut ops = Vec::new();
        let mut clock = self.max_clock.saturating_add(1);
        let target_ids: HashSet<CanvasBlockId> = target.iter().map(|b| b.id).collect();

        // Delete live blocks that are absent from the restored version.
        let mut to_delete: Vec<CanvasBlockId> =
            self.blocks.values().filter(|b| b.alive && !target_ids.contains(&b.id)).map(|b| b.id).collect();
        to_delete.sort_unstable();
        for id in to_delete {
            ops.push(CanvasOp::DeleteBlock { block: id, stamp: Stamp::new(clock, replica) });
            clock = clock.saturating_add(1);
        }

        // Create, revive, reorder, and update each target block.
        let mut prev_pos: Option<PositionKey> = None;
        for tb in target {
            let stamp = Stamp::new(clock, replica);
            clock = clock.saturating_add(1);
            let pos = PositionKey::between(prev_pos.as_ref(), None, stamp).unwrap_or_default();

            match self.blocks.get(&tb.id) {
                None => {
                    ops.push(CanvasOp::CreateBlock {
                        block: tb.id,
                        kind: tb.kind,
                        position: pos.clone(),
                        stamp,
                        checked: tb.checked,
                        language: tb.language.clone(),
                        embed: tb.embed.clone(),
                    });
                }
                Some(existing) if !existing.alive => {
                    ops.push(CanvasOp::CreateBlock {
                        block: tb.id,
                        kind: tb.kind,
                        position: pos.clone(),
                        stamp,
                        checked: tb.checked,
                        language: tb.language.clone(),
                        embed: tb.embed.clone(),
                    });
                }
                Some(existing) => {
                    ops.push(CanvasOp::MoveBlock { block: tb.id, position: pos.clone(), stamp });
                    if existing.kind != tb.kind {
                        ops.push(CanvasOp::SetBlockKind { block: tb.id, kind: tb.kind, stamp });
                    }
                    if existing.checked != tb.checked {
                        ops.push(CanvasOp::SetBlockChecked { block: tb.id, checked: tb.checked, stamp });
                    }
                    if existing.language != tb.language {
                        ops.push(CanvasOp::SetBlockLanguage { block: tb.id, language: tb.language.clone(), stamp });
                    }
                    if existing.embed != tb.embed {
                        ops.push(CanvasOp::SetBlockEmbed { block: tb.id, embed: tb.embed.clone(), stamp });
                    }
                }
            }

            let existing_text = self.blocks.get(&tb.id).map(|b| b.text.visible_text()).unwrap_or_default();
            if existing_text != tb.text {
                if let Some(existing) = self.blocks.get(&tb.id) {
                    let vis_ids: Vec<CharId> = existing.text.visible_chars().into_iter().map(|(id, _)| id).collect();
                    let ranges = CharRange::compact(&vis_ids);
                    for chunk in ranges.chunks(MAX_DELETE_RANGES) {
                        ops.push(CanvasOp::DeleteText { block: tb.id, targets: chunk.to_vec() });
                    }
                }
                if !tb.text.is_empty() {
                    let len = tb.text.chars().count() as u64;
                    let start = CharId::new(clock, replica);
                    clock = clock.saturating_add(len);
                    ops.push(CanvasOp::InsertText { block: tb.id, start, origin: None, text: tb.text.clone() });
                }
            }

            prev_pos = Some(pos);
        }

        ops
    }

    /// Extracts plain searchable text across all live blocks for Postgres full-text indexing.
    ///
    /// Drops mention UUIDs, keeps link labels and plain words, and includes code block text.
    #[must_use]
    pub fn plain_search_text(&self) -> String {
        let mut out = String::new();
        for block in self.ordered_blocks() {
            let text = block.text.visible_text();
            let piece = match block.kind {
                BlockKind::Code => text,
                BlockKind::Divider => String::new(),
                BlockKind::Embed => match &block.embed {
                    Some(EmbedTarget::Link { url, title }) => title.clone().unwrap_or_else(|| url.clone()),
                    _ => String::new(),
                },
                _ => {
                    let mut line = String::new();
                    for inline in markup::parse_inline(&text) {
                        match inline {
                            markup::Inline::Text { text, .. } => line.push_str(&text),
                            markup::Inline::Link { url, label, .. } => line.push_str(label.as_deref().unwrap_or(&url)),
                            markup::Inline::Emoji(name) => {
                                line.push(':');
                                line.push_str(&name);
                                line.push(':');
                            }
                            markup::Inline::Everyone(reach) => {
                                line.push('@');
                                line.push_str(reach.as_str());
                            }
                            // Omit UUIDs from full-text search so searching hex fragments never hits mentions.
                            markup::Inline::Member(_) | markup::Inline::Channel(_) | markup::Inline::Group(_) => {}
                        }
                    }
                    line
                }
            };
            let trimmed = piece.trim();
            if !trimmed.is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(trimmed);
            }
        }
        out
    }
}

/// Validates a single [`CanvasOp`] before it enters a canvas log.
fn validate_op(op: &CanvasOp) -> Result<(), ApiError> {
    match op {
        CanvasOp::CreateBlock { position, stamp, language, embed, .. } => {
            check_stamp(*stamp)?;
            PositionKey::parse(position.as_str().to_owned())?;
            if let Some(lang) = language {
                check_language(lang)?;
            }
            if let Some(target) = embed {
                check_embed_target(target)?;
            }
        }
        CanvasOp::DeleteBlock { stamp, .. } | CanvasOp::SetBlockKind { stamp, .. } | CanvasOp::SetBlockChecked { stamp, .. } => {
            check_stamp(*stamp)?;
        }
        CanvasOp::MoveBlock { position, stamp, .. } => {
            check_stamp(*stamp)?;
            PositionKey::parse(position.as_str().to_owned())?;
        }
        CanvasOp::SetBlockLanguage { language, stamp, .. } => {
            check_stamp(*stamp)?;
            if let Some(lang) = language {
                check_language(lang)?;
            }
        }
        CanvasOp::SetBlockEmbed { embed, stamp, .. } => {
            check_stamp(*stamp)?;
            if let Some(target) = embed {
                check_embed_target(target)?;
            }
        }
        CanvasOp::InsertText { start, origin, text, .. } => {
            if start.clock == 0 {
                return Err(ApiError::invalid("Edit clock must be greater than zero."));
            }
            if let Some(parent) = origin
                && (parent.clock == 0 || parent.clock >= start.clock)
            {
                return Err(ApiError::invalid("Edit origin must come before the inserted character."));
            }
            if text.is_empty() {
                return Err(ApiError::invalid("Insert text can't be empty."));
            }
            if text.contains('\0') {
                return Err(ApiError::invalid("Canvas text can't contain null bytes."));
            }
            let count = text.chars().count();
            if count > MAX_INSERT_CHARS {
                return Err(ApiError::invalid(format!("One insert can add up to {MAX_INSERT_CHARS} characters.")));
            }
            if start.advance(count as u64).is_none() {
                return Err(ApiError::invalid("Edit clock is out of range."));
            }
        }
        CanvasOp::DeleteText { targets, .. } => {
            if targets.is_empty() {
                return Err(ApiError::invalid("Delete text must name at least one character."));
            }
            if targets.len() > MAX_DELETE_RANGES {
                return Err(ApiError::invalid(format!("One delete can cover up to {MAX_DELETE_RANGES} character ranges.")));
            }
            for range in targets {
                if range.start.clock == 0 || range.len == 0 || range.start.advance(u64::from(range.len)).is_none() {
                    return Err(ApiError::invalid("Delete range isn't valid."));
                }
            }
        }
    }
    Ok(())
}

/// Ensures a [`Stamp`] has a positive Lamport clock.
fn check_stamp(stamp: Stamp) -> Result<(), ApiError> {
    if stamp.clock == 0 {
        return Err(ApiError::invalid("Edit clock must be greater than zero."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies base-62 fractional keys maintain strict ordering across arbitrary repeated splits.
    #[test]
    fn position_keys_stay_strictly_ordered() {
        let r1 = Uuid::from_u128(1);
        let r2 = Uuid::from_u128(2);
        let a = PositionKey::between(None, None, Stamp::new(1, r1)).unwrap();
        let b = PositionKey::between(Some(&a), None, Stamp::new(2, r1)).unwrap();
        let c = PositionKey::between(None, Some(&a), Stamp::new(3, r1)).unwrap();
        assert!(c < a && a < b);

        // Repeatedly bisect between `c` and `a` 100 times from alternating replicas.
        let mut left = c;
        let right = a;
        for step in 4..104 {
            let replica = if step % 2 == 0 { r1 } else { r2 };
            let mid = PositionKey::between(Some(&left), Some(&right), Stamp::new(step, replica)).unwrap();
            assert!(left < mid && mid < right, "failed at step {step}: {left:?} < {mid:?} < {right:?}");
            left = mid;
        }
    }

    /// Confirms concurrent inserts at the same point keep both users' contiguous strings intact.
    #[test]
    fn rga_concurrent_typing_converges_without_interleaving() {
        let block = CanvasBlockId::new();
        let alice = Uuid::from_u128(10);
        let bob = Uuid::from_u128(20);

        let create = CanvasOp::CreateBlock {
            block,
            kind: BlockKind::Paragraph,
            position: PositionKey::between(None, None, Stamp::new(1, alice)).unwrap(),
            stamp: Stamp::new(1, alice),
            checked: false,
            language: None,
            embed: None,
        };
        let seed = CanvasOp::InsertText { block, start: CharId::new(2, alice), origin: None, text: "Hello !".into() };
        // Both Alice and Bob concurrently insert after "Hello " (clock 7 = ' ').
        let space_id = CharId::new(7, alice);
        let alice_edit = CanvasOp::InsertText { block, start: CharId::new(9, alice), origin: Some(space_id), text: "Alice".into() };
        let bob_edit = CanvasOp::InsertText { block, start: CharId::new(9, bob), origin: Some(space_id), text: "Bob".into() };

        let mut s1 = CanvasState::new();
        s1.apply_ops(&[create.clone(), seed.clone(), alice_edit.clone(), bob_edit.clone()]);
        let mut s2 = CanvasState::new();
        s2.apply_ops(&[bob_edit, alice_edit, seed, create]);

        let t1 = s1.block(block).unwrap().text.visible_text();
        let t2 = s2.block(block).unwrap().text.visible_text();
        assert!(t1 == t2);
        assert!(t1 == "Hello BobAlice!" || t1 == "Hello AliceBob!", "Unexpected merge.");
    }

    /// Confirms snapshot round-trip preserves exact live text while dropping deleted characters.
    #[test]
    fn snapshot_round_trips_and_drops_deleted_text() {
        let block = CanvasBlockId::new();
        let alice = Uuid::from_u128(1);
        let mut state = CanvasState::new();
        state.apply_ops(&[
            CanvasOp::CreateBlock {
                block,
                kind: BlockKind::Paragraph,
                position: PositionKey::between(None, None, Stamp::new(1, alice)).unwrap(),
                stamp: Stamp::new(1, alice),
                checked: false,
                language: None,
                embed: None,
            },
            CanvasOp::InsertText { block, start: CharId::new(2, alice), origin: None, text: "secret keep".into() },
            CanvasOp::DeleteText { block, targets: vec![CharRange { start: CharId::new(2, alice), len: 7 }] },
        ]);

        let snap = state.to_snapshot();
        let json = serde_json::to_string(&snap).unwrap();
        assert!(!json.contains("secret"), "deleted text must not appear in snapshots");
        let restored = CanvasState::from_snapshot(&serde_json::from_str(&json).unwrap());
        assert_eq!(restored.block(block).unwrap().text.visible_text(), "keep");
    }

    /// A batch shares one budget even when several operations target the same range.
    #[test]
    fn bounded_deletes_and_hidden_state() {
        let block = CanvasBlockId::new();
        let start = CharId::new(1, Uuid::nil());
        let delete = |len| CanvasOp::DeleteText { block, targets: vec![CharRange { start, len }] };
        assert!(CanvasState::validate_batch(&[delete(u32::MAX)]).is_err());
        assert!(CanvasState::validate_batch(&[delete(MAX_DELETE_CHARS as u32), delete(1)]).is_err());
        let mut state = CanvasState::new();
        for i in 0..=MAX_BLOCKS + MAX_DEAD_BLOCKS {
            state.apply_op(&CanvasOp::DeleteBlock { block: CanvasBlockId(Uuid::from_u128(i as u128)), stamp: Stamp::new(1, Uuid::nil()) });
        }
        assert!(state.check_bounds().is_err());
        let mut state = CanvasState::new();
        state.apply_op(&CanvasOp::InsertText {
            block,
            start,
            origin: Some(CharId::new(3, Uuid::max())),
            text: "x".repeat(MAX_BLOCK_TEXT + 1),
        });
        assert!(state.check_bounds().is_err());
    }

    /// The whole batch shares the starting clock ceiling. The end of a run must fit.
    #[test]
    fn clock_budget_does_not_move_during_a_batch() {
        let replica = Uuid::nil();
        let block = CanvasBlockId::new();
        let mut state = CanvasState::new();
        let create = CanvasOp::CreateBlock {
            block,
            stamp: Stamp::new(MAX_CLOCK_LEAD, replica),
            position: PositionKey::default(),
            kind: BlockKind::Paragraph,
            checked: false,
            language: None,
            embed: None,
        };
        let insert = CanvasOp::InsertText { block, start: CharId::new(MAX_CLOCK_LEAD, replica), origin: None, text: "xy".into() };
        assert!(state.clone().apply_validated_batch(&[create.clone(), insert]).is_err());
        assert!(state.apply_validated_batch(&[create]).unwrap());
        let far = CanvasOp::DeleteBlock { block, stamp: Stamp::new(2 * MAX_CLOCK_LEAD + 1, replica) };
        assert!(state.apply_validated_batch(&[far]).is_err());
    }

    /// Removing random interior nodes preserves the order and identity of every survivor.
    #[test]
    fn cleanup_keeps_ids_and_clock() {
        let block = CanvasBlockId::new();
        let replica = Uuid::from_u128(123);
        let stamp = Stamp::new(1, replica);
        let mut state = CanvasState::new();
        state.apply_op(&CanvasOp::CreateBlock {
            block,
            stamp,
            position: PositionKey::between(None, None, stamp).unwrap(),
            kind: BlockKind::Paragraph,
            checked: false,
            language: None,
            embed: None,
        });
        for seed in 1..40 {
            let start = CharId::new(state.max_clock() + 1, replica);
            state.apply_op(&CanvasOp::InsertText { block, start, origin: None, text: "x".repeat(12) });
            let ids: Vec<_> = state
                .block(block)
                .unwrap()
                .text
                .visible_chars()
                .into_iter()
                .map(|(id, _)| id)
                .filter(|id| splitmix64(seed ^ id.clock).is_multiple_of(3) || id.clock == state.max_clock())
                .collect();
            state.apply_op(&CanvasOp::DeleteText { block, targets: CharRange::compact(&ids) });
            let before = state.block(block).unwrap().text.visible_chars();
            let clock = state.max_clock();
            assert!(state.compact_tombstones_if_needed(0, 0));
            state = CanvasState::from_snapshot(&state.to_snapshot());
            assert_eq!(clock, state.max_clock());
            assert!(before == state.block(block).unwrap().text.visible_chars());
        }
    }
}
