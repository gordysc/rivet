//! Rune uses byte offsets. The document uses character IDs, including for local undo.

use rivet_client::{CanvasDocument, RenderedBlock, canvas_live};
use rivet_core::{
    CanvasBlockId as Id,
    canvas::{BlockKind as Kind, CanvasCursor, CanvasServerFrame, EmbedTarget, MAX_BLOCK_TEXT, MAX_BLOCKS, MAX_CANVAS_CHARS},
    canvas_crdt::{CanvasOp, CharId, RgaText},
};
use rune::{Key, KeyEvent, TextEdit, Tx};
use std::collections::{HashMap, HashSet};

use crate::compose::{self, Format};

/// A reversible local change. Text deletions name exactly the characters the writer inserted.
enum Step {
    /// Insert at a surviving left neighbour, removing only these IDs.
    Replace(Id, Option<CharId>, Vec<CharId>, String),
    /// Remove a block created by this writer.
    Remove(Id),
    /// Recreate a removed block in its former place.
    Restore(usize, Box<RenderedBlock>, Vec<CharId>),
    /// Restore the previous structural style.
    Style(Id, Kind),
    /// Restore a checklist mark.
    Check(Id, bool),
    /// Restore the position in the list of live blocks.
    Move(Id, usize),
}

/// Caret endpoints in the character order before a remote edit.
struct Selection {
    /// Visible IDs, including possible predecessors of a deleted endpoint.
    ids: Vec<CharId>,
    /// Fixed end in characters.
    anchor: usize,
    /// Moving end in characters.
    head: usize,
    /// Only a focused field may reclaim focus after a reload.
    focused: bool,
}

/// The local document, active fields and the history of this window's edits.
pub(crate) struct Editor {
    /// Authoritative in-memory replica, including unacknowledged work.
    pub doc: CanvasDocument,
    /// Each field keeps its own IME and selection state across moves.
    pub fields: HashMap<Id, TextEdit>,
    /// Block targeted by the toolbar.
    pub active: Option<Id>,
    /// Fixed end of a selection that crosses block boundaries.
    pub anchor: Option<Id>,
    /// Keep the selection until the server supplies the snapshot that recovers pending typing.
    recovery: Option<(Id, Selection)>,
    /// Inverse operations in gesture order.
    undo: Vec<Vec<Step>>,
    /// Undoing an inverse yields a fresh redo with fresh character IDs.
    redo: Vec<Vec<Step>>,
    /// Accumulates all inverse operations for the current gesture.
    group: Vec<Step>,
    /// Set when a gesture would exceed a protocol limit.
    pub limited: bool,
}

/// Converts a character offset to a valid byte boundary, clamping at the end.
pub(crate) fn byte(text: &str, at: usize) -> usize {
    text.char_indices().nth(at).map_or(text.len(), |(index, _)| index)
}

/// Recognizes a prefix only at the start of a block.
fn shortcut(line: &str) -> (Kind, &str) {
    for (prefix, kind) in [
        ("### ", Kind::Heading3),
        ("## ", Kind::Heading2),
        ("# ", Kind::Heading1),
        ("- ", Kind::Bullet),
        ("* ", Kind::Bullet),
        ("1. ", Kind::Number),
        ("[] ", Kind::Checklist),
        ("[x] ", Kind::Checklist),
        ("[ ] ", Kind::Checklist),
        ("> ", Kind::Quote),
        ("``` ", Kind::Code),
    ] {
        if let Some(body) = line.strip_prefix(prefix) {
            return (kind, body);
        }
    }
    (Kind::Paragraph, line)
}

/// Stable key for the field that receives keyboard focus.
pub(crate) fn key(id: Id) -> String {
    format!("canvas-field-{id}")
}

impl Editor {
    /// Starts an independent undo history for this opening of the canvas.
    pub fn new(doc: CanvasDocument) -> Self {
        let active = doc.state().ordered_blocks().first().map(|b| b.id);
        let fields = doc.blocks().into_iter().map(|b| (b.id, TextEdit::new(b.raw_text))).collect();
        Self { doc, fields, active, anchor: None, recovery: None, undo: vec![], redo: vec![], group: vec![], limited: false }
    }

    /// Live order, without holding a borrow on the document during mutations.
    pub fn ids(&self) -> Vec<Id> {
        self.doc.state().ordered_blocks().iter().map(|b| b.id).collect()
    }

    /// Gets the index of an existing block.
    fn index(&self, id: Id) -> Option<usize> {
        self.ids().iter().position(|b| *b == id)
    }

    /// Publishes the selected range in the active block.
    pub fn cursor(&self) -> Option<CanvasCursor> {
        let id = self.active?;
        let field = self.fields.get(&id)?;
        self.doc.cursor_at(id, field.text[..field.anchor].chars().count(), field.text[..field.focus].chars().count())
    }

    /// Translates both selection ends through a merge, falling back to the nearest surviving predecessor.
    pub fn remote(&mut self, frame: &CanvasServerFrame) {
        if !matches!(frame, CanvasServerFrame::Ops { .. } | CanvasServerFrame::Reload { .. }) {
            canvas_live::apply(&mut self.doc, frame);
            return;
        }
        // A live keystroke must not walk every character in an unrelated block.
        let affected = match frame {
            CanvasServerFrame::Ops { entry } => Some(
                entry
                    .ops
                    .iter()
                    .filter_map(|op| match op {
                        CanvasOp::InsertText { block, .. }
                        | CanvasOp::DeleteText { block, .. }
                        | CanvasOp::CreateBlock { block, .. }
                        | CanvasOp::DeleteBlock { block, .. } => Some(*block),
                        _ => None,
                    })
                    .collect::<HashSet<_>>(),
            ),
            _ => None,
        };
        let changed = |id: &Id| affected.as_ref().is_none_or(|ids| ids.contains(id));
        let mut selections = HashMap::new();
        for (&id, field) in &self.fields {
            if changed(&id)
                && (field.focused || self.active == Some(id) || self.anchor == Some(id))
                && let Some(old) = self.doc.state().block(id)
            {
                selections.insert(
                    id,
                    Selection {
                        ids: old.text.visible_chars().into_iter().map(|(id, _)| id).collect(),
                        anchor: field.text[..field.anchor].chars().count(),
                        head: field.text[..field.focus].chars().count(),
                        focused: field.focused,
                    },
                );
            }
        }
        let old_texts: HashMap<Id, RgaText> = if matches!(frame, CanvasServerFrame::Reload { .. }) {
            // Keep pre-reload RGA trees only for blocks referenced by undo/redo anchors so a
            // compacted snapshot can remap pruned tombstones to their nearest surviving neighbour.
            self.undo
                .iter()
                .chain(&self.redo)
                .flatten()
                .filter_map(|step| match step {
                    Step::Replace(id, Some(_), ..) => self.doc.state().block(*id).map(|b| (*id, b.text.clone())),
                    _ => None,
                })
                .collect()
        } else {
            HashMap::new()
        };
        canvas_live::apply(&mut self.doc, frame);
        if !old_texts.is_empty() {
            for step in self.undo.iter_mut().chain(&mut self.redo).flatten() {
                if let Step::Replace(id, left, ..) = step
                    && let Some(anchor) = *left
                    && let Some(block) = self.doc.state().block(*id)
                    && !block.text.contains(anchor)
                {
                    *left = old_texts.get(id).and_then(|old| old.surviving_at_or_before(anchor, &block.text));
                }
            }
        }
        self.fields.retain(|id, _| self.doc.state().block(*id).is_some_and(|b| b.alive));
        if let Some(id) = self.active {
            // Choosing another block cancels a pending focus transfer.
            self.recovery = None;
            if !self.fields.contains_key(&id)
                && let Some(selection) = selections.remove(&id)
            {
                self.recovery = Some((id, selection));
                self.active = None;
                self.anchor = None;
            }
        }
        if let Some((old, selection)) = self.recovery.take() {
            // Rebase may change the block ID but keeps the inserted character IDs.
            let ids: HashSet<_> = selection.ids.iter().copied().collect();
            let target = self.doc.pending_batches().iter().flat_map(|batch| &batch.ops).find_map(|op| match op {
                CanvasOp::InsertText { block, start, .. } if ids.contains(start) => Some(*block),
                _ => None,
            });
            if let Some(new) = target {
                if new == old {
                    self.recovery = Some((old, selection));
                } else {
                    self.active = Some(new);
                    selections.insert(new, selection);
                    for step in self.undo.iter_mut().chain(&mut self.redo).flatten() {
                        if let Step::Replace(id, ..) = step
                            && *id == old
                        {
                            *id = new;
                        }
                    }
                }
            }
        }
        for block in self.doc.state().ordered_blocks().into_iter().filter(|b| changed(&b.id)) {
            let field = self.fields.entry(block.id).or_default();
            let text = block.text.visible_text();
            if text == field.text {
                continue;
            }
            let focused = field.focused;
            *field = TextEdit::new(text);
            field.focused = focused;
            if let Some(selection) = selections.get(&block.id) {
                field.focused = selection.focused;
                let old = &selection.ids;
                let offsets: HashMap<_, _> = block
                    .text
                    .visible_chars()
                    .iter()
                    .zip(field.text.char_indices())
                    .map(|((id, _), (pos, ch))| (*id, pos + ch.len_utf8()))
                    .collect();
                let map = |at: usize| old[..at.min(old.len())].iter().rev().find_map(|id| offsets.get(id).copied()).unwrap_or(0);
                field.set_selection(map(selection.anchor), map(selection.head));
            }
        }
        if self.recovery.is_none() && self.active.is_none_or(|id| !self.fields.contains_key(&id)) {
            self.active = self.ids().first().copied();
            self.anchor = None;
        }
    }

    /// Completes one gesture without retaining unbounded undo data.
    pub fn finish(&mut self) {
        if !self.group.is_empty() {
            self.redo.clear();
            self.undo.push(std::mem::take(&mut self.group));
            if self.undo.len() > 200 {
                self.undo.remove(0);
            }
        }
    }

    /// Reverses a gesture in reverse dependency order.
    pub fn undo(&mut self, redo: bool) {
        let steps = if redo { self.redo.pop() } else { self.undo.pop() };
        let Some(steps) = steps else { return };
        for step in steps.into_iter().rev() {
            match step {
                Step::Replace(id, left, remove, insert) => self.replace(id, left, &remove, &insert),
                Step::Move(id, index) => self.move_to(id, index),
                Step::Style(id, kind) => self.style(id, kind),
                Step::Check(id, value) => self.check(id, value),
                Step::Remove(id) => {
                    let Some(block) = self.doc.state().block(id).filter(|block| block.alive) else { continue };
                    let chars = block.text.visible_chars();
                    let local: Vec<_> = chars.iter().filter(|(key, _)| key.replica == self.doc.replica()).map(|(key, _)| *key).collect();
                    if local.len() == chars.len() {
                        self.remove(id);
                    } else if !local.is_empty() {
                        // Another person has used this paragraph since its creation.
                        self.replace(id, None, &local, "");
                    }
                }
                Step::Restore(index, block, ids) => {
                    let old = block.id;
                    let Some(new) = self.add(index, block.kind, block.embed, &block.raw_text) else { continue };
                    if block.checked {
                        self.doc.set_block_checked(new, true);
                    }
                    if block.language.is_some() {
                        self.doc.set_block_language(new, block.language);
                    }
                    // A deleted block may have been compacted. Future gestures must use the new identity.
                    let Some(restored) = self.doc.state().block(new) else { continue };
                    let mapping: HashMap<_, _> =
                        ids.into_iter().zip(restored.text.visible_chars().into_iter().map(|(key, _)| key)).collect();
                    for step in self.undo.iter_mut().chain(&mut self.redo).flatten() {
                        match step {
                            Step::Replace(id, left, remove, _) if *id == old => {
                                *id = new;
                                *left = left.and_then(|key| mapping.get(&key).copied());
                                *remove = remove.iter().filter_map(|key| mapping.get(key).copied()).collect();
                            }
                            Step::Move(id, _) | Step::Remove(id) | Step::Style(id, _) | Step::Check(id, _) if *id == old => *id = new,
                            _ => {}
                        }
                    }
                }
            }
        }
        let inverse = std::mem::take(&mut self.group);
        if !inverse.is_empty() {
            if redo { self.undo.push(inverse) } else { self.redo.push(inverse) }
        }
    }

    /// Moves a block by drag or keyboard.
    pub fn move_to(&mut self, id: Id, index: usize) {
        if let Some(old) = self.index(id)
            && old != index
        {
            self.doc.move_block(id, index);
            self.group.push(Step::Move(id, old));
        }
    }

    /// Changes the current block without converting an embed into editable text.
    pub fn style(&mut self, id: Id, kind: Kind) {
        if let Some(old) = self.doc.state().block(id).map(|b| b.kind)
            && old != kind
            && !matches!(old, Kind::Divider | Kind::Embed)
        {
            self.doc.set_block_kind(id, kind);
            self.group.push(Step::Style(id, old));
        }
    }

    /// Sets a checklist mark without replacing its text.
    pub fn check(&mut self, id: Id, value: bool) {
        if let Some(old) = self.doc.state().block(id).map(|b| b.checked)
            && old != value
        {
            self.doc.set_block_checked(id, value);
            self.group.push(Step::Check(id, old));
        }
    }

    /// Adds a block and its initial text as one undo gesture.
    fn add(&mut self, index: usize, kind: Kind, target: Option<EmbedTarget>, body: &str) -> Option<Id> {
        if self.fields.len() >= MAX_BLOCKS || body.chars().count() > MAX_BLOCK_TEXT {
            self.limited = true;
            return None;
        }
        let (id, _) = match target {
            Some(embed) => self.doc.insert_embed_block(index, embed),
            None => self.doc.insert_block(index, kind),
        };
        self.doc.insert_text(id, 0, body);
        self.fields.insert(id, TextEdit::new(body));
        self.active = Some(id);
        self.group.push(Step::Remove(id));
        Some(id)
    }

    /// Inserts after the active block.
    pub fn insert(&mut self, kind: Kind, target: Option<EmbedTarget>) -> Option<Id> {
        let index = self.active.and_then(|id| self.index(id)).map_or(self.fields.len(), |i| i + 1);
        self.add(index, kind, target, "")
    }

    /// Keeps just the removed block for undo.
    pub fn remove(&mut self, id: Id) {
        if let Some(block) = self.doc.render_block(id)
            && let Some(index) = self.index(id)
        {
            let Some(state) = self.doc.state().block(id) else { return };
            let ids = state.text.visible_chars().into_iter().map(|(key, _)| key).collect();
            // Snap tombstoned undo anchors to their nearest visible neighbour before removing the
            // block, because `Step::Restore` only maps the characters visible at deletion time.
            for step in self.undo.iter_mut().chain(&mut self.redo).flatten() {
                if let Step::Replace(step_id, left, ..) = step
                    && *step_id == id
                    && let Some(anchor) = *left
                {
                    *left = state.text.nearest_visible_at_or_before(anchor);
                }
            }
            self.doc.delete_block(id);
            self.fields.remove(&id);
            self.group.push(Step::Restore(index, Box::new(block), ids));
            if self.active == Some(id) {
                self.active = self.ids().get(index.saturating_sub(1)).copied();
            }
        }
    }

    /// Deletes runs from right to left so concurrent insertions inside the range survive.
    fn replace(&mut self, id: Id, left: Option<CharId>, remove: &[CharId], insert: &str) {
        let Some(block) = self.doc.state().block(id).filter(|b| b.alive) else { return };
        let chars = block.text.visible_chars();
        let targets: HashSet<_> = remove.iter().copied().collect();
        let deleted: String = chars.iter().filter(|(key, _)| targets.contains(key)).map(|(_, ch)| *ch).collect();
        let mut end = chars.len();
        while end > 0 {
            if !targets.contains(&chars[end - 1].0) {
                end -= 1;
                continue;
            }
            let mut start = end - 1;
            while start > 0 && targets.contains(&chars[start - 1].0) {
                start -= 1
            }
            self.doc.delete_text(id, start, end - start);
            end = start;
        }
        // Resolve the insertion point from the CRDT after deletions, walking through tombstones
        // when another writer deleted `left`.
        let start = self.doc.state().block(id).and_then(|block| left.and_then(|key| block.text.visible_offset_after(key))).unwrap_or(0);
        self.doc.insert_text(id, start, insert);
        let Some(block) = self.doc.state().block(id) else { return };
        let visible = block.text.visible_chars();
        let count = insert.chars().count();
        let added = visible.iter().skip(start).take(count).map(|(key, _)| *key).collect();
        // Keep `left` while the CRDT still holds its node (live or tombstone); otherwise anchor on
        // the current visible character directly before the inserted text.
        let next_left = left.filter(|key| block.text.contains(*key)).or_else(|| start.checked_sub(1).map(|i| visible[i].0));
        self.group.push(Step::Replace(id, next_left, added, deleted));
        let text = block.text.visible_text();
        let field = self.fields.entry(id).or_default();
        if text != field.text {
            let focused = field.focused;
            *field = TextEdit::new(text);
            field.focused = focused;
            field.set_caret(byte(&field.text, start + count));
        }
        self.active = Some(id);
    }

    /// Finds the changed run, leaving the common prefix and suffix under their original IDs.
    fn write(&mut self, id: Id, next: &str) {
        let Some(block) = self.doc.state().block(id) else { return };
        let old = block.text.visible_chars();
        let n = next.chars().count();
        if n > MAX_BLOCK_TEXT
            || next.contains('\0')
            || (n > old.len()
                && self.fields.iter().filter(|(key, _)| **key != id).map(|(_, f)| f.text.chars().count()).sum::<usize>() + n
                    > MAX_CANVAS_CHARS)
        {
            self.limited = true;
            self.fields.insert(id, TextEdit::new(block.text.visible_text()));
            return;
        }
        let prefix = old.iter().zip(next.chars()).take_while(|((_, a), b)| a == b).count();
        if prefix == old.len() && prefix == n {
            return;
        }
        // The same character can repeat on both sides of a Rune insertion or deletion.
        // Do not match a prefix past the start of that change.
        let prefix = if let Some(field) = self.fields.get(&id).filter(|field| field.text == next) {
            prefix.min(next[..field.focus].chars().count().saturating_sub(n.saturating_sub(old.len())))
        } else {
            prefix
        };
        let suffix = old.iter().rev().zip(next.chars().rev()).take(n.min(old.len()) - prefix).take_while(|((_, a), b)| a == b).count();
        let remove: Vec<_> = old[prefix..old.len() - suffix].iter().map(|(key, _)| *key).collect();
        self.replace(id, prefix.checked_sub(1).map(|i| old[i].0), &remove, &next[byte(next, prefix)..byte(next, n - suffix)]);
    }

    /// Accepts Rune typing, IME commits and inline formatting.
    pub fn changed(&mut self, id: Id) {
        let Some(field) = self.fields.get(&id) else { return };
        let next = field.text.clone();
        let (kind, rest) = shortcut(&next);
        if kind != Kind::Paragraph && rest.is_empty() && self.doc.state().block(id).is_some_and(|b| b.kind == Kind::Paragraph) {
            self.style(id, kind);
            self.write(id, "");
            if let Some(field) = self.fields.get_mut(&id) {
                field.replace_text("");
            }
        } else {
            self.write(id, &next);
        }
        self.active = Some(id);
    }

    /// Uses the same inline syntax as a message.
    pub fn format(&mut self, id: Id, format: Format) {
        if let Some(field) = self.fields.get_mut(&id) {
            compose::toggle_format(field, format);
            self.changed(id);
        }
    }

    /// Returns the selected block range in document order.
    pub fn selection(&self) -> Option<Vec<Id>> {
        let (a, b) = (self.index(self.anchor?)?, self.index(self.active?)?);
        Some(self.ids()[a.min(b)..=a.max(b)].to_vec())
    }

    /// Copies selected lines with list markers that paste back into blocks.
    fn copy(&self) -> String {
        self.selection()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|id| {
                let block = self.doc.render_block(id)?;
                let marker = match block.kind {
                    Kind::Bullet => "- ",
                    Kind::Number => "1. ",
                    Kind::Checklist if block.checked => "[x] ",
                    Kind::Checklist => "[] ",
                    _ => "",
                };
                Some(format!("{marker}{}", block.raw_text))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Splits pasted lines and carries the existing suffix to the last new block.
    pub fn paste(&mut self, id: Id, raw: &str, tx: &mut Tx) {
        let clean = compose::clean_paste(raw);
        if self.selection().is_some() && !clean.is_empty() {
            let selected = self.selection().unwrap_or_default();
            let other_chars =
                self.fields.iter().filter(|(id, _)| !selected.contains(id)).map(|(_, f)| f.text.chars().count()).sum::<usize>();
            if other_chars + clean.chars().count() > MAX_CANVAS_CHARS
                || self.fields.len() - selected.len() + clean.split('\n').count() > MAX_BLOCKS
            {
                self.limited = true;
                return;
            }
            if clean.chars().count() > MAX_CANVAS_CHARS
                || clean.split('\n').count() > MAX_BLOCKS
                || clean.split('\n').any(|l| l.chars().count() > MAX_BLOCK_TEXT)
            {
                self.limited = true;
                return;
            }
            self.clear_selection(tx);
            if let Some(new) = self.active {
                self.paste(new, &clean, tx);
            }
            return;
        }
        let Some(field) = self.fields.get(&id) else { return };
        let Some(kind) = self.doc.state().block(id).map(|b| b.kind) else { return };
        let (a, b) = field.range();
        let prefix = field.text[..a].to_owned();
        let suffix = field.text[b..].to_owned();
        let mut lines: Vec<_> = clean.split('\n').collect();
        if kind == Kind::Code || lines.len() == 1 && (!prefix.is_empty() || shortcut(&clean).0 == Kind::Paragraph) {
            if let Some(field) = self.fields.get_mut(&id) {
                field.insert(&clean);
            }
            self.changed(id);
            return;
        }
        let Some(index) = self.index(id) else { return };
        let first = lines.remove(0);
        if self.fields.len() + lines.len() > MAX_BLOCKS
            || clean.contains('\0')
            || clean.split('\n').any(|l| l.chars().count() + prefix.chars().count() + suffix.chars().count() > MAX_BLOCK_TEXT)
            || self.fields.values().map(|f| f.text.chars().count()).sum::<usize>() + clean.chars().count() > MAX_CANVAS_CHARS
        {
            self.limited = true;
            return;
        }
        let (style, body) = if prefix.is_empty() { shortcut(first) } else { (kind, first) };
        if style != Kind::Paragraph {
            self.style(id, style);
        }
        if first.starts_with("[x] ") && prefix.is_empty() {
            self.check(id, true);
        }
        self.write(id, &format!("{prefix}{body}{}", if lines.is_empty() { &suffix } else { "" }));
        let mut last = id;
        for (i, line) in lines.iter().enumerate() {
            let (mut style, text) = shortcut(line);
            if line.is_empty() && raw == "\n" && matches!(kind, Kind::Bullet | Kind::Number | Kind::Checklist | Kind::Quote) {
                style = kind;
            }
            let tail = if i + 1 == lines.len() { suffix.as_str() } else { "" };
            if let Some(new) = self.add(index + i + 1, style, None, &format!("{text}{tail}")) {
                if line.starts_with("[x] ") {
                    self.doc.set_block_checked(new, true);
                }
                last = new;
            }
        }
        if let Some(field) = self.fields.get_mut(&last) {
            field.set_caret(field.text.len().saturating_sub(suffix.len()));
        }
        tx.focus_when_shown(key(last), false);
    }

    /// Merges adjacent text blocks at the caret boundary.
    fn join(&mut self, id: Id, prev: Id, tx: &mut Tx) {
        let Some(left) = self.doc.render_block(prev) else { return };
        let Some(right) = self.doc.render_block(id) else { return };
        if matches!(left.kind, Kind::Divider | Kind::Embed) {
            self.remove(prev);
            return;
        }
        if left.raw_text.chars().count() + right.raw_text.chars().count() > MAX_BLOCK_TEXT {
            self.limited = true;
            return;
        }
        self.remove(id);
        self.write(prev, &format!("{}{}", left.raw_text, right.raw_text));
        if let Some(field) = self.fields.get_mut(&prev) {
            field.set_caret(left.raw_text.len());
        }
        self.active = Some(prev);
        tx.focus_when_shown(key(prev), false);
    }

    /// Whether the caret is on the first (`up`) or last (`!up`) displayed line of block `id`.
    ///
    /// Queries Rune's live shaped layout via [`Tx::input_at_visual_edge`] so soft wraps stay
    /// inside the block, and falls back to hard line breaks when no layout snapshot is available.
    fn at_vertical_edge(id: Id, field: &TextEdit, up: bool, tx: &Tx) -> bool {
        let block_key = key(id);
        let edge = tx
            .input_at_visual_edge(&format!("{block_key}/scroll/input"), up)
            .or_else(|| tx.input_at_visual_edge(&format!("{block_key}/input"), up))
            .or_else(|| tx.input_at_visual_edge(&block_key, up));
        edge.unwrap_or_else(|| if up { !field.text[..field.focus].contains('\n') } else { !field.text[field.focus..].contains('\n') })
    }

    /// Handles structural commands before Rune consumes keys in one field.
    pub fn key(&mut self, id: Id, event: &KeyEvent, tx: &mut Tx) -> bool {
        if let Some(format) = Format::from_key_event(event, tx) {
            match format {
                Format::Quote => self.style(id, Kind::Quote),
                Format::CodeBlock => self.style(id, Kind::Code),
                Format::OrderedList => self.style(id, Kind::Number),
                Format::BulletedList => self.style(id, Kind::Bullet),
                _ => self.format(id, format),
            }
            return true;
        }
        let Some(index) = self.index(id) else { return false };
        let Some(field) = self.fields.get(&id) else { return false };
        let shift = event.mods.shift;
        let command = event.mods.cmd || event.mods.ctrl;
        let ids = self.ids();
        let prev = index.checked_sub(1).and_then(|i| ids.get(i)).copied();
        let start = field.focus == 0;
        let end = field.focus == field.text.len();
        let empty = field.text.is_empty();
        let kind = self.doc.state().block(id).map(|b| b.kind).unwrap_or_default();
        match &event.key {
            Key::Command(t) if command => match t.to_ascii_lowercase() {
                'z' => self.undo(shift),
                'y' => self.undo(true),
                'b' => self.format(id, Format::Bold),
                'i' => self.format(id, Format::Italic),
                'a' => {
                    self.anchor = ids.first().copied();
                    self.active = ids.last().copied();
                }
                'c' if self.anchor.is_some() => tx.copy(self.copy()),
                'x' if self.anchor.is_some() => {
                    tx.copy(self.copy());
                    self.clear_selection(tx);
                }
                _ => return false,
            },
            Key::Up | Key::Down if command && shift => {
                self.move_to(id, if event.key == Key::Up { index.saturating_sub(1) } else { index + 1 })
            }
            Key::Up | Key::Down if shift && !command && !event.mods.alt => {
                if self.anchor.is_none() && !Self::at_vertical_edge(id, field, event.key == Key::Up, tx) {
                    return false;
                }
                self.anchor.get_or_insert(id);
                let at = self.active.and_then(|b| self.index(b)).unwrap_or(index);
                self.active = ids.get(if event.key == Key::Up { at.saturating_sub(1) } else { (at + 1).min(ids.len() - 1) }).copied();
            }
            Key::Text(value) if self.anchor.is_some() && !command => self.paste(id, value, tx),
            Key::Escape if self.anchor.is_some() => self.anchor = None,
            Key::Backspace | Key::Delete if self.anchor.is_some() => self.clear_selection(tx),
            Key::Enter if !shift && kind != Kind::Code => {
                if empty && kind != Kind::Paragraph {
                    self.style(id, Kind::Paragraph)
                } else {
                    self.paste(id, "\n", tx);
                }
            }
            Key::Function(6) => tx.focus("canvas-insert", false),
            Key::Tab if !command && !event.mods.alt => {
                let text =
                    if shift { field.text.strip_prefix("    ").unwrap_or(&field.text).to_owned() } else { format!("    {}", field.text) };
                self.write(id, &text);
            }
            Key::Backspace if start && field.anchor == 0 => {
                if kind != Kind::Paragraph {
                    self.style(id, Kind::Paragraph)
                } else if let Some(prev) = prev {
                    self.join(id, prev, tx)
                }
            }
            Key::Left | Key::Right | Key::Up | Key::Down if !shift && !command && !event.mods.alt => {
                self.anchor = None;
                let backward = matches!(event.key, Key::Up | Key::Left);
                if (event.key == Key::Left && !start)
                    || (event.key == Key::Right && !end)
                    || (matches!(event.key, Key::Up | Key::Down) && !Self::at_vertical_edge(id, field, backward, tx))
                {
                    return false;
                }
                let can_focus = |id: &&Id| self.doc.state().block(**id).is_some_and(|b| !matches!(b.kind, Kind::Embed | Kind::Divider));
                let other = if backward { ids[..index].iter().rev().find(can_focus) } else { ids[index + 1..].iter().find(can_focus) };
                let Some(&other) = other else { return false };
                if let Some(field) = self.fields.get_mut(&other) {
                    field.set_caret(if backward { field.text.len() } else { 0 });
                }
                self.active = Some(other);
                tx.focus_when_shown(key(other), false);
            }
            _ => {
                self.anchor = None;
                return false;
            }
        }
        true
    }

    /// Replaces a whole-block selection with one editable paragraph.
    fn clear_selection(&mut self, tx: &mut Tx) {
        let Some(ids) = self.selection() else { return };
        self.anchor = None;
        let start = ids.first().and_then(|id| self.index(*id)).unwrap_or(0);
        for id in ids {
            self.remove(id);
        }
        if let Some(id) = self.add(start, Kind::Paragraph, None, "") {
            tx.focus_when_shown(key(id), false);
        }
    }
}

#[cfg(test)]
mod tests {
    //! Cross-replica editing checks using generated content.
    use super::*;
    use rivet_core::{CanvasSeq, MemberId, canvas_crdt::CanvasLogEntry};
    use uuid::Uuid;

    /// One remote log entry without a live connection.
    fn remote(batch: rivet_client::CanvasBatch) -> CanvasServerFrame {
        CanvasServerFrame::Ops {
            entry: CanvasLogEntry {
                op_id: batch.op_id,
                seq: CanvasSeq(1),
                author: MemberId::new(),
                ops: batch.ops,
                created_at: jiff::Timestamp::UNIX_EPOCH,
            },
        }
    }

    /// A remote insertion before the selection must move both byte positions by its UTF-8 length.
    #[test]
    fn selection_stays_on_the_same_characters() {
        let mut peer = CanvasDocument::new(Uuid::new_v4());
        let (id, _) = peer.insert_block(0, Kind::Paragraph);
        let generated = Uuid::new_v4().to_string();
        peer.insert_text(id, 0, &generated);
        let mut local = Editor::new(CanvasDocument::from_snapshot(Uuid::new_v4(), &peer.to_snapshot(), CanvasSeq::ZERO));
        local.fields.get_mut(&id).expect("the paragraph exists").set_selection(3, 7);
        let prefix = char::from_u32(0x1f331).expect("a valid Unicode scalar").to_string();
        local.remote(&remote(peer.insert_text(id, 0, &prefix).expect("inserting a scalar makes a batch")));
        assert_eq!(local.fields[&id].range(), (3 + prefix.len(), 7 + prefix.len()));
    }

    /// Equal characters on either side of the caret keep their original IDs.
    #[test]
    fn typing_inside_a_repeated_run() {
        let mut doc = CanvasDocument::new(Uuid::new_v4());
        let (id, _) = doc.insert_block(0, Kind::Paragraph);
        let scalar = Uuid::new_v4().to_string()[..1].to_owned();
        doc.insert_text(id, 0, &scalar.repeat(3));
        let before = doc.state().block(id).expect("the block exists").text.visible_chars();
        let mut local = Editor::new(doc);
        let field = local.fields.get_mut(&id).expect("the block has a field");
        field.set_caret(1);
        field.insert(&scalar);
        local.changed(id);
        let after = local.doc.state().block(id).expect("the block exists").text.visible_chars();
        assert_eq!(after[2].0, before[1].0);
    }

    /// A remote deletion followed by a conflict reload recovers the caret with the pending characters.
    #[test]
    fn recovery_follows_typing() {
        let mut peer = CanvasDocument::new(Uuid::new_v4());
        peer.insert_block(0, Kind::Paragraph);
        let (id, _) = peer.insert_block(1, Kind::Paragraph);
        let mut local = Editor::new(CanvasDocument::from_snapshot(Uuid::new_v4(), &peer.to_snapshot(), CanvasSeq::ZERO));
        local.write(id, &Uuid::new_v4().to_string());
        local.finish();
        local.fields.get_mut(&id).expect("the paragraph exists").set_caret(5);
        local.remote(&remote(peer.delete_block(id).expect("the paragraph exists")));
        local.remote(&CanvasServerFrame::Reload { seq: CanvasSeq(1), snapshot: peer.to_snapshot() });
        let recovered = local.active.expect("the pending run was recovered");
        assert_ne!(id, recovered);
        assert_eq!(local.fields[&recovered].focus, 5);
        local.undo(false);
        assert!(local.fields[&recovered].text.is_empty());
    }

    /// Undoing block creation leaves another writer's additions in place.
    #[test]
    fn undo_keeps_a_shared_block() {
        let mut local = Editor::new(CanvasDocument::new(Uuid::new_v4()));
        let id = local.add(0, Kind::Paragraph, None, &Uuid::new_v4().to_string()).expect("the document is empty");
        local.finish();
        let mut peer = CanvasDocument::from_snapshot(Uuid::new_v4(), &local.doc.to_snapshot(), CanvasSeq::ZERO);
        let generated = Uuid::new_v4().to_string();
        local.remote(&remote(peer.insert_text(id, 3, &generated).expect("the block is live")));
        local.undo(false);
        assert!(local.fields[&id].text == generated);
    }

    /// Restoring a deleted paragraph also restores the targets of earlier undo gestures.
    #[test]
    fn undo_after_restore() {
        let mut doc = CanvasDocument::new(Uuid::new_v4());
        let (id, _) = doc.insert_block(0, Kind::Paragraph);
        let mut local = Editor::new(doc);
        local.write(id, &Uuid::new_v4().to_string());
        local.finish();
        local.remove(id);
        local.finish();
        local.undo(false);
        local.undo(false);
        assert!(local.fields[&local.ids()[0]].text.is_empty());
    }

    /// An insertion by a second author inside a local run survives undo.
    #[test]
    fn undo_removes_only_local_ids() {
        let mut doc = CanvasDocument::new(Uuid::new_v4());
        let (id, _) = doc.insert_block(0, Kind::Paragraph);
        let mut local = Editor::new(doc);
        local.write(id, &Uuid::new_v4().to_string());
        local.finish();
        let mut peer = CanvasDocument::from_snapshot(Uuid::new_v4(), &local.doc.to_snapshot(), CanvasSeq::ZERO);
        let generated = Uuid::new_v4().to_string();
        local.remote(&remote(peer.insert_text(id, 3, &generated).expect("the block is live")));
        local.undo(false);
        assert!(local.fields[&id].text == generated);
        local.undo(true);
        assert_eq!(local.fields[&id].text.len(), generated.len() * 2);
    }

    /// Undoing a local deletion uses the CRDT's tombstone order when a peer deletes the left
    /// neighbour, placing the restored character after the nearest surviving character.
    #[test]
    fn undo_places_text_after_surviving_neighbour() {
        let mut peer = CanvasDocument::new(Uuid::new_v4());
        let (id, _) = peer.insert_block(0, Kind::Paragraph);
        peer.insert_text(id, 0, "abcde");
        let mut local = Editor::new(CanvasDocument::from_snapshot(Uuid::new_v4(), &peer.to_snapshot(), CanvasSeq::ZERO));
        // Local deletes `d` (left neighbour is `c`), then peer deletes `c`.
        local.write(id, "abce");
        local.finish();
        local.remote(&remote(peer.delete_text(id, 2, 1).expect("`c` is live on peer")));
        assert_eq!(local.fields[&id].text, "abe");
        local.undo(false);
        assert_eq!(local.fields[&id].text, "abde");
        local.undo(true);
        assert_eq!(local.fields[&id].text, "abe");
        local.undo(false);
        assert_eq!(local.fields[&id].text, "abde");
    }

    /// A compacted reload remaps pruned left-neighbour tombstones so undo still restores in place.
    #[test]
    fn undo_places_text_after_surviving_neighbour_across_compacted_reload() {
        let mut peer = CanvasDocument::new(Uuid::new_v4());
        let (id, _) = peer.insert_block(0, Kind::Paragraph);
        peer.insert_text(id, 0, "abcde");
        let mut local = Editor::new(CanvasDocument::from_snapshot(Uuid::new_v4(), &peer.to_snapshot(), CanvasSeq::ZERO));
        local.write(id, "abce");
        local.finish();
        let batch = local.doc.pending_batches()[0].clone();
        peer.apply_remote(CanvasSeq(1), batch.op_id, &batch.ops);
        peer.delete_text(id, 2, 1).expect("`c` is still live on peer");
        let mut compacted = peer.state().clone();
        assert!(compacted.compact_tombstones_if_needed(0, 0));
        local.remote(&CanvasServerFrame::Ack { op_id: batch.op_id, seq: CanvasSeq(1) });
        local.remote(&CanvasServerFrame::Reload { seq: CanvasSeq(2), snapshot: compacted.to_snapshot() });
        assert_eq!(local.fields[&id].text, "abe");
        local.undo(false);
        assert_eq!(local.fields[&id].text, "abde");
    }

    /// Without a layout snapshot, Up and Down stay inside a multi-line code block until the caret
    /// reaches its first or last hard line.
    #[test]
    fn vertical_moves_stay_inside_multiline_code_block() {
        let mut doc = CanvasDocument::new(Uuid::new_v4());
        let (above, _) = doc.insert_block(0, Kind::Paragraph);
        let (code, _) = doc.insert_block(1, Kind::Code);
        let (below, _) = doc.insert_block(2, Kind::Paragraph);
        doc.insert_text(above, 0, "top");
        doc.insert_text(code, 0, "a\nb\nc");
        doc.insert_text(below, 0, "end");
        let mut local = Editor::new(doc);
        local.active = Some(code);
        let mut tx = Tx::default();
        let down = KeyEvent { key: Key::Down, mods: rune::Mods::NONE };
        let up = KeyEvent { key: Key::Up, mods: rune::Mods::NONE };

        // First line: Down stays inside the code block; Up leaves to `above`.
        local.fields.get_mut(&code).expect("code block field exists").set_caret(0);
        assert!(!local.key(code, &down, &mut tx));
        assert_eq!(local.active, Some(code));

        // Middle line: both Up and Down stay inside the code block.
        local.fields.get_mut(&code).expect("code block field exists").set_caret(2);
        assert!(!local.key(code, &up, &mut tx));
        assert!(!local.key(code, &down, &mut tx));
        assert_eq!(local.active, Some(code));

        // Last line: Down leaves to `below`; Up stays inside the code block.
        local.fields.get_mut(&code).expect("code block field exists").set_caret(4);
        assert!(!local.key(code, &up, &mut tx));
        assert!(local.key(code, &down, &mut tx));
        assert_eq!(local.active, Some(below));

        // Return to the first line of `code` and verify Up leaves to `above`.
        local.active = Some(code);
        local.fields.get_mut(&code).expect("code block field exists").set_caret(0);
        assert!(local.key(code, &up, &mut tx));
        assert_eq!(local.active, Some(above));
    }
}
