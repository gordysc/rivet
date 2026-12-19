//! Cross-device draft synchronization: debounced saving, flush on navigation, conflict retry,
//! and safe reconciliation of drafts updated on other devices.

use std::collections::{HashMap, HashSet};

use jiff::{SignedDuration, Timestamp};
use rivet_core::drafts::{Clear, ClearOutput, List, Set, SetOutput};
use rivet_core::message::MAX_TEXT;
use rivet_core::{ApiError, ErrorCode, EventSeq};
use rune::TextEdit;

use crate::app::{App, Place};
use crate::compose;
use crate::later::LaterRetry;

/// Quiet period after the last keystroke before sending `drafts.set` or `drafts.clear`.
pub const DRAFT_DEBOUNCE: SignedDuration = SignedDuration::from_secs(1);
/// Maximum automatic retries after a server version conflict for one edit burst.
const MAX_CONFLICT_RETRIES: u8 = 3;

/// Reports whether a failed `drafts.set` or `drafts.clear` error is transient and should be
/// retried after a backoff delay or on reconnect.
///
/// Permanent refusals (such as no access, missing channel, invalid input, or unauthenticated
/// sessions) return `false` so the client does not loop forever.
#[must_use]
fn is_retryable_draft_error(code: ErrorCode) -> bool {
    matches!(code, ErrorCode::Unreachable | ErrorCode::RateLimited | ErrorCode::Internal)
}

/// One `drafts.set` or `drafts.clear` request currently in flight for a [`Place`].
#[derive(Clone, Debug)]
struct InFlight {
    /// Monotonic request identifier so late answers from superseded sends are ignored.
    request_id: u64,
}

/// Tracks local draft edits, debounce deadlines, failed-sync retries, and in-flight sync requests
/// per [`Place`].
#[derive(Debug, Default)]
pub struct DraftSync {
    /// Places edited locally since the last sync, mapped to the timestamp of the latest keystroke.
    dirty: HashMap<Place, Timestamp>,
    /// Places whose `drafts.clear` still needs to reach the server (for example after an offline
    /// send or clear failure).
    pending_clear: HashSet<Place>,
    /// Exponential backoff per place after a transient `drafts.set` or `drafts.clear` failure.
    retry: HashMap<Place, LaterRetry>,
    /// Places where the reader has typed locally and has not yet sent or cleared the draft.
    ///
    /// Incoming drafts or clears from other devices never overwrite a place in this set.
    locally_edited: HashSet<Place>,
    /// Places whose current composer text was filled from another device without local edits yet.
    remote_filled: HashSet<Place>,
    /// Active `drafts.set` or `drafts.clear` request per place.
    in_flight: HashMap<Place, InFlight>,
    /// Monotonic counter assigning unique request IDs across all places.
    next_request_id: u64,
}

impl DraftSync {
    /// Allocates a fresh monotonic request identifier.
    fn next_id(&mut self) -> u64 {
        self.next_request_id = self.next_request_id.wrapping_add(1);
        self.next_request_id
    }

    /// Records a local edit in `place` at `now`, marking it dirty for debounced sync and
    /// protecting it from being overwritten by incoming remote drafts.
    pub fn note_edited(&mut self, place: Place, now: Timestamp) {
        self.dirty.insert(place, now);
        self.pending_clear.remove(&place);
        self.retry.remove(&place);
        self.locally_edited.insert(place);
        self.remote_filled.remove(&place);
    }

    /// Marks `place` as sent or explicitly discarded, cancelling pending debounce saves and
    /// releasing remote-overwrite protection.
    pub fn note_cleared_locally(&mut self, place: Place) {
        self.dirty.remove(&place);
        self.pending_clear.remove(&place);
        self.retry.remove(&place);
        self.locally_edited.remove(&place);
        self.remote_filled.remove(&place);
    }

    /// Clears waiting retry delays so queued saves and clears flush immediately on reconnect.
    pub fn reset_retries(&mut self) {
        self.retry.retain(|_, retry| retry.is_in_flight());
    }

    /// Returns every dirty or pending-clear place whose debounce or retry backoff delay has
    /// elapsed at `now` and has no request currently in flight.
    #[must_use]
    pub fn due_places(&self, now: Timestamp) -> Vec<Place> {
        let mut places: Vec<Place> = self
            .dirty
            .iter()
            .filter(|(place, edited_at)| {
                if self.in_flight.contains_key(place) {
                    return false;
                }
                match self.retry.get(place) {
                    Some(retry) => retry.ready(now),
                    None => edited_at.saturating_add(DRAFT_DEBOUNCE).unwrap_or(Timestamp::MAX) <= now,
                }
            })
            .map(|(&place, _)| place)
            .collect();
        for &place in &self.pending_clear {
            if self.in_flight.contains_key(&place) || self.dirty.contains_key(&place) {
                continue;
            }
            let ready = self.retry.get(&place).is_none_or(|retry| retry.ready(now));
            if ready {
                places.push(place);
            }
        }
        places.sort_by_key(|p| (p.channel, p.thread));
        places
    }

    /// Returns every dirty or pending-clear place that has no request currently in flight, for
    /// immediate flush when leaving a workspace or reconnecting.
    #[must_use]
    pub fn all_flushable_places(&self) -> Vec<Place> {
        let mut seen: HashSet<Place> = self.dirty.keys().copied().collect();
        seen.extend(self.pending_clear.iter().copied());
        let mut places: Vec<Place> = seen.into_iter().filter(|place| !self.in_flight.contains_key(place)).collect();
        places.sort_by_key(|p| (p.channel, p.thread));
        places
    }

    /// Whether `place` has unsaved local edits waiting to sync.
    #[must_use]
    pub fn is_dirty(&self, place: Place) -> bool {
        self.dirty.contains_key(&place)
    }

    /// Whether `place` has a failed `drafts.clear` queued to retry.
    #[must_use]
    pub fn has_pending_clear(&self, place: Place) -> bool {
        self.pending_clear.contains(&place)
    }

    /// Whether `place` has an active sync request in flight.
    #[must_use]
    pub fn is_in_flight(&self, place: Place) -> bool {
        self.in_flight.contains_key(&place)
    }

    /// Drops all tracking state for a channel the member left or lost access to.
    pub fn drop_channel(&mut self, channel: rivet_core::ChannelId) {
        self.dirty.retain(|p, _| p.channel != channel);
        self.pending_clear.retain(|p| p.channel != channel);
        self.retry.retain(|p, _| p.channel != channel);
        self.locally_edited.retain(|p| p.channel != channel);
        self.remote_filled.retain(|p| p.channel != channel);
        self.in_flight.retain(|p, _| p.channel != channel);
    }
}

impl App {
    /// Fetches the member's synced drafts (`drafts.list`) once per workspace session, retrying
    /// with exponential backoff on failure or stale snapshot refusal.
    pub(crate) fn load_drafts(&mut self) {
        let now = self.now;
        let Some(home) = &mut self.home else { return };
        if home.store.drafts_loaded() {
            home.later.drafts_retry = None;
            return;
        }
        if home.later.drafts_retry.is_some_and(|retry| !retry.ready(now)) {
            return;
        }
        home.later.drafts_retry.get_or_insert_with(LaterRetry::in_flight).next_at = None;
        self.backend.call(List {}, |app, answer| {
            let now = app.now;
            let stored = match answer {
                Ok(output) => app.home.as_mut().is_some_and(|home| home.store.set_drafts(output)),
                Err(_) => false,
            };
            if stored {
                if let Some(home) = &mut app.home {
                    home.later.drafts_retry = None;
                }
                app.reconcile_remote_drafts();
            } else if let Some(home) = &mut app.home {
                if home.store.drafts_loaded() {
                    home.later.drafts_retry = None;
                } else {
                    home.later.drafts_retry.get_or_insert_with(LaterRetry::in_flight).failed(now);
                }
            }
        });
    }

    /// Records that the reader edited the draft composer at `place`.
    pub(crate) fn note_draft_edited(&mut self, place: Place) {
        let now = self.now;
        if let Some(home) = &mut self.home {
            home.later.draft_sync.note_edited(place, now);
        }
    }

    /// Flushes every dirty draft whose debounce period has elapsed at `self.now`.
    pub(crate) fn tick_draft_sync(&mut self) {
        let now = self.now;
        let places = self.home.as_ref().map(|home| home.later.draft_sync.due_places(now)).unwrap_or_default();
        for place in places {
            self.flush_draft(place);
        }
    }

    /// Immediately flushes any pending draft change for `place` (for example when leaving a
    /// channel or closing a thread), skipping places where an inline message edit is open.
    pub fn flush_draft(&mut self, place: Place) {
        self.flush_draft_with_retries(place, 0);
    }

    /// Flushes every dirty draft in the open workspace (for example before leaving or switching
    /// workspaces), skipping any place where an inline edit is open.
    pub fn flush_all_drafts(&mut self) {
        let places = self.home.as_ref().map(|home| home.later.draft_sync.all_flushable_places()).unwrap_or_default();
        for place in places {
            self.flush_draft(place);
        }
    }

    /// Sends `drafts.set` or `drafts.clear` for `place` unless an inline edit is open in `place`
    /// or another request for `place` is already in flight.
    fn flush_draft_with_retries(&mut self, place: Place, conflict_retries: u8) {
        let Some(home) = &mut self.home else { return };
        // Never sync a draft while an inline message edit is open in its place.
        if home.editing.as_ref().is_some_and(|editing| editing.place == place) {
            return;
        }
        if home.store.channel(place.channel).is_none() {
            home.later.draft_sync.drop_channel(place.channel);
            return;
        }
        if home.later.draft_sync.is_in_flight(place) {
            return;
        }

        let raw = home.drafts.get(&place).map(compose::to_markup).unwrap_or_default();
        let trimmed = raw.trim();

        if trimmed.is_empty() {
            home.later.draft_sync.dirty.remove(&place);
            let had_pending_clear = home.later.draft_sync.pending_clear.remove(&place);
            let server_has_draft = home.store.draft(place.channel, place.thread).is_some();
            if !server_has_draft && !had_pending_clear {
                home.later.draft_sync.retry.remove(&place);
                home.later.draft_sync.locally_edited.remove(&place);
                home.later.draft_sync.remote_filled.remove(&place);
                return;
            }
            self.send_draft_clear(place);
            return;
        }

        // Refuse locally without sending if the draft exceeds the server's text limit.
        if trimmed.chars().count() > MAX_TEXT {
            home.later.draft_sync.dirty.remove(&place);
            home.later.draft_sync.pending_clear.remove(&place);
            home.later.draft_sync.retry.remove(&place);
            return;
        }

        let text = trimmed.to_owned();
        // Skip a redundant network call when the server already holds the exact same text.
        if conflict_retries == 0 && home.store.draft(place.channel, place.thread).is_some_and(|existing| existing.text == text) {
            home.later.draft_sync.dirty.remove(&place);
            home.later.draft_sync.pending_clear.remove(&place);
            home.later.draft_sync.retry.remove(&place);
            return;
        }

        let base_version = home.store.draft_version(place.channel, place.thread);
        let request_id = home.later.draft_sync.next_id();
        home.later.draft_sync.dirty.remove(&place);
        home.later.draft_sync.pending_clear.remove(&place);
        if let Some(retry) = home.later.draft_sync.retry.get_mut(&place) {
            retry.next_at = None;
        }
        home.later.draft_sync.in_flight.insert(place, InFlight { request_id });

        let request = Set { channel: place.channel, thread: place.thread, text: text.clone(), base_version };
        self.backend.call(request, move |app, answer| {
            app.draft_set_finished(place, request_id, text, base_version, conflict_retries, answer);
        });
    }

    /// Handles the server's answer to `drafts.set` for `place`, retrying on version conflict while
    /// keeping whatever text the reader has typed, and backing off on transient failures.
    fn draft_set_finished(
        &mut self,
        place: Place,
        request_id: u64,
        sent_text: String,
        _base_version: Option<EventSeq>,
        conflict_retries: u8,
        answer: Result<SetOutput, ApiError>,
    ) {
        let now = self.now;
        let Some(home) = &mut self.home else { return };
        let is_current = home.later.draft_sync.in_flight.get(&place).is_some_and(|f| f.request_id == request_id);
        if is_current {
            home.later.draft_sync.in_flight.remove(&place);
        }

        match answer {
            Ok(output) => {
                let saved_version = output.version;
                let applied = home.store.apply_draft_set(place.channel, place.thread, output);
                if !is_current {
                    return;
                }
                home.later.draft_sync.retry.remove(&place);

                // Inspect what the composer holds right now; the reader may have kept typing or sent it.
                let current = home.drafts.get(&place).map(compose::to_markup).unwrap_or_default();
                let current_trimmed = current.trim().to_owned();
                let editing_here = home.editing.as_ref().is_some_and(|editing| editing.place == place);

                if current_trimmed.is_empty() {
                    // The reader emptied or sent the composer while `drafts.set` was in flight.
                    if home.store.draft(place.channel, place.thread).is_some() && !editing_here {
                        self.send_draft_clear(place);
                    }
                    return;
                }

                // Version conflict: a newer clear (`!applied`) or a newer concurrent draft from
                // another device beat this save. Keep the typed text and save again on the newer
                // server version.
                let server_newer_different =
                    home.store.draft(place.channel, place.thread).is_some_and(|d| d.version > saved_version && d.text != current_trimmed);
                if (!applied || server_newer_different) && !editing_here && conflict_retries < MAX_CONFLICT_RETRIES {
                    self.flush_draft_with_retries(place, conflict_retries + 1);
                    return;
                }

                // If the reader typed more while this save was in flight, ensure it stays scheduled.
                if current_trimmed != sent_text
                    && let Some(home) = &mut self.home
                {
                    home.later.draft_sync.dirty.entry(place).or_insert(now);
                }
            }
            Err(error) => {
                if !is_current {
                    return;
                }
                if !is_retryable_draft_error(error.code) {
                    home.later.draft_sync.retry.remove(&place);
                    return;
                }
                // Keep the local draft intact and re-queue with exponential backoff so offline
                // edits retry after a delay and immediately on reconnect.
                let local_empty = home.drafts.get(&place).is_none_or(|e| e.text.trim().is_empty());
                if local_empty {
                    if home.store.draft(place.channel, place.thread).is_some() {
                        home.later.draft_sync.pending_clear.insert(place);
                        home.later.draft_sync.retry.entry(place).or_insert_with(LaterRetry::in_flight).failed(now);
                    } else {
                        home.later.draft_sync.retry.remove(&place);
                    }
                } else {
                    home.later.draft_sync.dirty.entry(place).or_insert(now);
                    home.later.draft_sync.retry.entry(place).or_insert_with(LaterRetry::in_flight).failed(now);
                }
            }
        }
    }

    /// Clears the server draft for `place` after sending or scheduling a message, or when the
    /// reader deletes a draft from the Later page.
    pub(crate) fn clear_synced_draft(&mut self, place: Place) {
        let Some(home) = &mut self.home else { return };
        let had_in_flight = home.later.draft_sync.in_flight.contains_key(&place);
        let server_has_draft = home.store.draft(place.channel, place.thread).is_some();
        let had_pending_clear = home.later.draft_sync.pending_clear.contains(&place);
        home.later.draft_sync.note_cleared_locally(place);
        if home.editing.as_ref().is_some_and(|editing| editing.place == place) {
            return;
        }
        if server_has_draft || had_in_flight || had_pending_clear {
            self.send_draft_clear(place);
        }
    }

    /// Dispatches `drafts.clear` for `place` and updates `Store` on completion.
    fn send_draft_clear(&mut self, place: Place) {
        let Some(home) = &mut self.home else { return };
        let request_id = home.later.draft_sync.next_id();
        home.later.draft_sync.pending_clear.remove(&place);
        if let Some(retry) = home.later.draft_sync.retry.get_mut(&place) {
            retry.next_at = None;
        }
        home.later.draft_sync.in_flight.insert(place, InFlight { request_id });
        self.backend.call(Clear { channel: place.channel, thread: place.thread }, move |app, answer| {
            app.draft_clear_finished(place, request_id, answer);
        });
    }

    /// Handles the server's answer to `drafts.clear` for `place`, re-queuing with backoff on
    /// transient failures and dropping permanent refusals.
    fn draft_clear_finished(&mut self, place: Place, request_id: u64, answer: Result<ClearOutput, ApiError>) {
        let now = self.now;
        let Some(home) = &mut self.home else { return };
        let is_current = home.later.draft_sync.in_flight.get(&place).is_some_and(|f| f.request_id == request_id);
        if is_current {
            home.later.draft_sync.in_flight.remove(&place);
        }
        match answer {
            Ok(output) => {
                home.store.apply_draft_clear(place.channel, place.thread, output);
                if !is_current {
                    return;
                }
                home.later.draft_sync.retry.remove(&place);
                home.later.draft_sync.pending_clear.remove(&place);
                let local_empty = home.drafts.get(&place).is_none_or(|e| e.text.trim().is_empty());
                if local_empty {
                    home.later.draft_sync.locally_edited.remove(&place);
                    home.later.draft_sync.remote_filled.remove(&place);
                } else {
                    // The reader started typing again while the clear ran; save the new text on top
                    // of the clear version.
                    home.later.draft_sync.dirty.entry(place).or_insert(now);
                }
            }
            Err(error) => {
                if !is_current {
                    return;
                }
                if !is_retryable_draft_error(error.code) {
                    home.later.draft_sync.pending_clear.remove(&place);
                    home.later.draft_sync.retry.remove(&place);
                    return;
                }
                let local_empty = home.drafts.get(&place).is_none_or(|e| e.text.trim().is_empty());
                if local_empty {
                    home.later.draft_sync.pending_clear.insert(place);
                } else {
                    home.later.draft_sync.dirty.entry(place).or_insert(now);
                }
                home.later.draft_sync.retry.entry(place).or_insert_with(LaterRetry::in_flight).failed(now);
            }
        }
    }

    /// Reconciles remote drafts in `home.store` into `home.drafts`, filling or clearing a composer
    /// ONLY when the reader has not typed there locally.
    pub(crate) fn reconcile_remote_drafts(&mut self) {
        let Some(home) = &mut self.home else { return };
        // Collect remote drafts first so we don't hold an immutable borrow on `home.store` while
        // mutating `home.drafts`.
        let remote: HashMap<Place, String> = home
            .store
            .drafts()
            .into_iter()
            .filter(|d| home.store.channel(d.channel).is_some() && !d.text.trim().is_empty())
            .map(|d| (Place { channel: d.channel, thread: d.thread }, d.text.clone()))
            .collect();

        // 1. Fill untouched composers from remote drafts.
        for (place, remote_text) in &remote {
            if home.later.draft_sync.locally_edited.contains(place)
                || home.later.draft_sync.in_flight.contains_key(place)
                || home.later.draft_sync.pending_clear.contains(place)
            {
                continue;
            }
            let existing_empty = home.drafts.get(place).is_none_or(|e| e.text.trim().is_empty());
            let was_remote = home.later.draft_sync.remote_filled.contains(place);
            if !existing_empty && !was_remote {
                // Local text restored from disk before `drafts.list` arrived: preserve it.
                continue;
            }
            if home.drafts.get(place).is_some_and(|e| compose::to_markup(e).trim() == remote_text.trim()) {
                home.later.draft_sync.remote_filled.insert(*place);
                continue;
            }
            let focused = home.drafts.get(place).is_some_and(|e| e.focused);
            let mut edit = compose::from_markup(remote_text, home);
            edit.focused = focused;
            home.drafts.insert(*place, edit);
            home.later.draft_sync.remote_filled.insert(*place);
            home.drafts_dirty = true;
        }

        // 2. Clear untouched remote-filled composers whose draft was cleared on another device.
        let cleared: Vec<Place> = home
            .later
            .draft_sync
            .remote_filled
            .iter()
            .copied()
            .filter(|place| !remote.contains_key(place) && !home.later.draft_sync.locally_edited.contains(place))
            .collect();
        for place in cleared {
            home.later.draft_sync.remote_filled.remove(&place);
            if let Some(edit) = home.drafts.get_mut(&place) {
                let focused = edit.focused;
                *edit = TextEdit::default();
                edit.focused = focused;
                home.drafts_dirty = true;
            }
        }
    }

    /// Removes a draft completely (local text, staged attachments, and server draft) from the
    /// Later page, restoring the text and showing an error toast if the server refuses `drafts.clear`.
    pub fn delete_draft(&mut self, place: Place) {
        let Some(home) = &mut self.home else { return };
        let previous_text = home
            .drafts
            .get(&place)
            .map(compose::to_markup)
            .filter(|t| !t.trim().is_empty())
            .or_else(|| home.store.draft(place.channel, place.thread).map(|d| d.text.clone()));
        let server_has_draft =
            home.store.draft(place.channel, place.thread).is_some() || home.later.draft_sync.in_flight.contains_key(&place);

        home.drafts.remove(&place);
        home.composers.remove(&place);
        home.broadcast_places.remove(&place);
        if let Some(files) = home.attach.drafts.remove(&place) {
            for item in files.items {
                self.backend.cancel_upload(item.id);
            }
        }
        home.drafts_dirty = true;
        home.later.draft_sync.note_cleared_locally(place);

        if server_has_draft {
            let request_id = home.later.draft_sync.next_id();
            home.later.draft_sync.in_flight.insert(place, InFlight { request_id });
            self.backend.call(Clear { channel: place.channel, thread: place.thread }, move |app, answer| {
                let Some(home) = &mut app.home else { return };
                let is_current = home.later.draft_sync.in_flight.get(&place).is_some_and(|f| f.request_id == request_id);
                if is_current {
                    home.later.draft_sync.in_flight.remove(&place);
                }
                match answer {
                    Ok(output) => {
                        home.store.apply_draft_clear(place.channel, place.thread, output);
                    }
                    Err(error) => {
                        if is_current
                            && home.drafts.get(&place).is_none_or(|e| e.text.trim().is_empty())
                            && let Some(prev) = previous_text
                        {
                            let edit = compose::from_markup(&prev, home);
                            home.drafts.insert(place, edit);
                            home.drafts_dirty = true;
                        }
                        app.toast_error(error.message);
                    }
                }
            });
        }
        self.save();
        self.changed();
    }
}
