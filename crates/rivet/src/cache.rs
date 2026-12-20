//! Wiring between [`App`], the OS keychain, and the encrypted on-disk workspace cache.
//!
//! Keeps cache loading, background persistence, channel-loss cleanup, sign-out wiping, offline
//! outbox ordering, and the calm offline status line out of [`crate::app`] so the core app state
//! stays small and easy to read.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use rivet_cache::{
    CacheDb, CacheKey, CacheLimits, CacheOp, CacheWriter, CachedPendingSend, CachedWorkspace, DEFAULT_DEBOUNCE, account_cache_dir,
    cache_path, list_cached_workspaces, remove_cache_files, wipe_dir, wipe_path,
};
use rivet_client::api::Api;
use rivet_client::store::{Applied, PendingSendRecord, Store};
use rivet_core::account::{Account, Me, MeOutput, Secret};
use rivet_core::message::{Anchor, History, HistoryOutput, MAX_PAGE, Post};
use rivet_core::{AccountId, ApiError, ErrorCode, Event, WorkspaceId};
use url::Url;
use uuid::Uuid;

use crate::app::{App, Connection, Home, Place};
use crate::attach::UploadState;
use crate::compose;
use crate::saved;
use crate::ui::time;

/// Keychain key lookup tuple for in-memory test keychains.
type KeySlot = (Url, AccountId, WorkspaceId);

/// Returned when the operating system keychain cannot be accessed or the person refuses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeychainUnavailable;

impl std::fmt::Display for KeychainUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The system keychain isn't available.")
    }
}

impl std::error::Error for KeychainUnavailable {}

/// Where workspace cache keys are stored and read.
///
/// Production builds use [`Self::System`], which delegates to the operating system's keychain via
/// [`saved`]. Tests use [`Self::Memory`] or [`Self::Unavailable`] to exercise encrypted disk
/// caches and missing-keychain behavior without touching the host's real keychain.
#[derive(Clone)]
pub enum KeyProvider {
    /// Reads, writes, and deletes random keys in the OS keychain beside the session token.
    System,
    /// In-memory keychain used by integration tests.
    Memory(Arc<Mutex<HashMap<KeySlot, CacheKey>>>),
    /// Simulates a machine with no usable keychain so tests can verify nothing is written to disk.
    Unavailable,
}

impl KeyProvider {
    /// Creates an empty in-memory keychain for tests.
    #[must_use]
    pub fn memory() -> Self {
        Self::Memory(Arc::new(Mutex::new(HashMap::new())))
    }

    /// Reads the stored cache key for `(server, account, workspace)`.
    ///
    /// # Errors
    ///
    /// Returns [`KeychainUnavailable`] when the keychain is unavailable or the user refuses access.
    pub fn read(&self, server: &Url, account: AccountId, workspace: WorkspaceId) -> Result<Option<CacheKey>, KeychainUnavailable> {
        match self {
            Self::System => saved::cache_key(server, account, workspace).map_err(|error| {
                tracing::warn!(%error, "keychain unavailable for reading cache key; keeping nothing on disk");
                KeychainUnavailable
            }),
            Self::Memory(map) => {
                let guard = map.lock().unwrap_or_else(PoisonError::into_inner);
                Ok(guard.get(&(server.clone(), account, workspace)).cloned())
            }
            Self::Unavailable => Err(KeychainUnavailable),
        }
    }

    /// Stores `key` for `(server, account, workspace)`.
    ///
    /// # Errors
    ///
    /// Returns [`KeychainUnavailable`] when the keychain is unavailable or the user refuses access.
    pub fn write(&self, server: &Url, account: AccountId, workspace: WorkspaceId, key: &CacheKey) -> Result<(), KeychainUnavailable> {
        match self {
            Self::System => saved::keep_cache_key(server, account, workspace, key).map_err(|error| {
                tracing::warn!(%error, "keychain unavailable for saving cache key; keeping nothing on disk");
                KeychainUnavailable
            }),
            Self::Memory(map) => {
                let mut guard = map.lock().unwrap_or_else(PoisonError::into_inner);
                guard.insert((server.clone(), account, workspace), key.clone());
                Ok(())
            }
            Self::Unavailable => Err(KeychainUnavailable),
        }
    }

    /// Deletes the stored cache key for `(server, account, workspace)`, ignoring missing entries.
    pub fn delete(&self, server: &Url, account: AccountId, workspace: WorkspaceId) {
        match self {
            Self::System => {
                if let Err(error) = saved::forget_cache_key(server, account, workspace) {
                    tracing::debug!(%error, "couldn't remove a cache key from the keychain");
                }
            }
            Self::Memory(map) => {
                let mut guard = map.lock().unwrap_or_else(PoisonError::into_inner);
                guard.remove(&(server.clone(), account, workspace));
            }
            Self::Unavailable => {}
        }
    }
}

/// Configuration for the app's encrypted on-disk workspace caches.
#[derive(Clone)]
pub struct CacheStore {
    /// Root directory containing `<server_slug>/<account>/<workspace>.sqlite` files.
    pub dir: PathBuf,
    /// Keychain backend holding one random 256-bit key per `(server, account, workspace)`.
    pub keys: KeyProvider,
    /// Retention caps enforced on every SQLite batch write.
    pub limits: CacheLimits,
    /// Coalescing delay used by [`CacheWriter`] to batch rapid updates.
    pub debounce: Duration,
}

impl CacheStore {
    /// Production configuration backed by `dir` and the operating system's keychain.
    #[must_use]
    pub fn system(dir: PathBuf) -> Self {
        Self { dir, keys: KeyProvider::System, limits: CacheLimits::default(), debounce: DEFAULT_DEBOUNCE }
    }

    /// Custom configuration for tests (zero debounce, custom limits, or synthetic keychain).
    #[must_use]
    pub fn custom(dir: PathBuf, keys: KeyProvider, limits: CacheLimits, debounce: Duration) -> Self {
        Self { dir, keys, limits, debounce }
    }
}

/// Outcome of trying to open an existing cached workspace off the UI thread.
pub(crate) struct LoadedCache {
    /// Decrypted cached boot snapshot, timelines, threads, and pending sends.
    pub workspace: CachedWorkspace,
    /// Background writer ready to accept follow-up mutations for this workspace.
    pub writer: CacheWriter,
}

/// Opens an existing workspace cache off the UI thread if its keychain key and boot snapshot exist.
///
/// Returns `None` without writing anything to disk when the keychain is unavailable, when no key
/// exists yet, or when the cache file is empty or had to be rebuilt empty.
pub(crate) fn load_existing_workspace(store: &CacheStore, server: &Url, account: AccountId, workspace: WorkspaceId) -> Option<LoadedCache> {
    let key = match store.keys.read(server, account, workspace) {
        Ok(Some(key)) => key,
        // Without a keychain or existing key there is no readable cache to open.
        Ok(None) | Err(KeychainUnavailable) => return None,
    };
    let path = cache_path(&store.dir, server, account, workspace);
    if !path.exists() {
        return None;
    }
    let Ok(mut db) = CacheDb::open(path, workspace, key, store.limits) else {
        return None;
    };
    let Ok(loaded) = db.load() else {
        return None;
    };
    if !loaded.has_boot() {
        return None;
    }
    let writer = CacheWriter::start(db, store.debounce);
    Some(LoadedCache { workspace: loaded, writer })
}

/// Opens or creates a workspace cache off the UI thread, creating a fresh random key in the
/// keychain first.
///
/// If the keychain is unavailable or refuses access, returns `None` and writes nothing to disk.
pub(crate) fn open_or_create_writer(store: &CacheStore, server: &Url, account: AccountId, workspace: WorkspaceId) -> Option<CacheWriter> {
    let path = cache_path(&store.dir, server, account, workspace);
    let key = match store.keys.read(server, account, workspace) {
        Ok(Some(key)) => key,
        Ok(None) => {
            // Drop any leftover file whose key was forgotten before creating a fresh encrypted cache.
            remove_cache_files(&path);
            let fresh = CacheKey::generate();
            if store.keys.write(server, account, workspace, &fresh).is_err() {
                return None;
            }
            fresh
        }
        Err(KeychainUnavailable) => return None,
    };
    let Ok(db) = CacheDb::open(path, workspace, key, store.limits) else {
        return None;
    };
    Some(CacheWriter::start(db, store.debounce))
}

/// Hydrates a pure in-memory [`Store`] from a decrypted [`CachedWorkspace`].
///
/// Restores the boot snapshot, all cached channel and thread timelines at `boot.seq`, and all
/// queued offline/failed text sends in creation order.
pub(crate) fn hydrate_store(cached: CachedWorkspace) -> Option<(Store, Timestamp)> {
    let boot = cached.boot?;
    let saved_at = cached.saved_at?;
    let boot_seq = boot.seq;
    let mut store = Store::new(boot).ok()?;
    for timeline in cached.timelines {
        if let Some(mut snapshot) = timeline.bookmarks {
            // The cache commits gateway changes with the boot record. An API reply can be further ahead.
            snapshot.seq = snapshot.seq.max(boot_seq);
            store.set_bookmarks(timeline.channel, snapshot);
        }
        let request = History { channel: timeline.channel, thread: None, from: Anchor::Latest, limit: MAX_PAGE };
        let output = HistoryOutput {
            messages: timeline.messages,
            more_before: timeline.more_before,
            more_after: false,
            seq: boot_seq,
            expansions: Vec::new(),
        };
        let _ = store.add_page(request, output);
    }
    for thread in cached.threads {
        let request = History { channel: thread.channel, thread: Some(thread.root), from: Anchor::Latest, limit: MAX_PAGE };
        let output = HistoryOutput {
            messages: thread.messages,
            more_before: thread.more_before,
            more_after: false,
            seq: boot_seq,
            expansions: Vec::new(),
        };
        let _ = store.add_page(request, output);
    }
    for send in cached.pending_sends {
        let post = Post {
            channel: send.channel,
            text: send.text,
            thread: send.thread,
            broadcast: send.broadcast,
            nonce: send.nonce,
            files: send.files,
            kind: send.kind,
            blocks: Vec::new(),
        };
        store.restore_pending(&post, send.created_at, send.failed, send.missing_files, send.order, send.started_seq);
    }
    Some((store, saved_at))
}

/// Converts a [`PendingSendRecord`] from [`Store`] into the disk-cached form, keeping uploaded
/// [`FileId`](rivet_core::FileId)s and any `missing_files` flag.
fn to_cached_pending(record: PendingSendRecord) -> Option<CachedPendingSend> {
    if record.text.trim().is_empty() && record.files.is_empty() && record.failed.is_none() {
        return None;
    }
    Some(CachedPendingSend {
        kind: record.kind,
        nonce: record.nonce,
        channel: record.channel,
        thread: record.thread,
        broadcast: record.broadcast,
        text: record.text,
        files: record.files,
        missing_files: record.missing_files,
        created_at: record.created_at,
        failed: record.failed,
        order: record.order,
        started_seq: record.started_seq,
    })
}

/// Calm status line shown when displaying a saved copy while offline or reconnecting.
///
/// Returns `None` once online or when no saved timestamp is known.
#[must_use]
pub fn offline_status_line(home: &Home, now: Timestamp, zone: &TimeZone) -> Option<String> {
    let at = home.synced_at?;
    let when = format_saved_time(at, now, zone);
    match home.connection {
        Connection::Offline => Some(format!("You're offline. Showing messages from {when}.")),
        Connection::Connecting if home.showing_cached => Some(format!("Connecting… Showing saved messages from {when}.")),
        Connection::Online | Connection::Connecting => None,
    }
}

/// Formats `at` concisely relative to `now` in `zone`, matching the app's clock style.
fn format_saved_time(at: Timestamp, now: Timestamp, zone: &TimeZone) -> String {
    let clock = time::clock(at, zone);
    let date = zone.to_datetime(at).date();
    let today = zone.to_datetime(now).date();
    if date == today {
        clock
    } else if today.yesterday().is_ok_and(|yesterday| date == yesterday) {
        format!("yesterday at {clock}")
    } else if date.year() == today.year() {
        format!("{}, {clock}", date.strftime("%B %-d"))
    } else {
        format!("{}, {clock}", date.strftime("%B %-d, %Y"))
    }
}

impl App {
    /// Configures encrypted on-disk workspace caching under `dir` using the OS keychain.
    ///
    /// Does no disk or keychain IO on the calling thread.
    pub fn configure_cache(&mut self, dir: PathBuf) {
        self.cache_store = Some(CacheStore::system(dir));
    }

    /// Configures encrypted on-disk workspace caching with a custom [`CacheStore`] (for tests).
    pub fn configure_cache_store(&mut self, store: CacheStore) {
        self.cache_store = Some(store);
    }

    /// Returns the server URL and account ID for the current session, if both are known.
    pub(crate) fn cache_identity(&self) -> Option<(Url, AccountId)> {
        let server = self.backend.api().map(|api| api.server().clone()).or_else(|| self.saved.last_server.clone())?;
        let account = self.account.as_ref()?.id;
        Some((server, account))
    }

    /// Opens a workspace immediately from its decrypted disk cache, then connects to the gateway
    /// from the cached sequence number and refreshes `Me` silently in the background.
    pub(crate) fn open_from_startup_cache(
        &mut self,
        server: Url,
        account: Account,
        token: Secret,
        workspace: WorkspaceId,
        loaded: LoadedCache,
    ) {
        let Some((store, saved_at)) = hydrate_store(loaded.workspace) else {
            return;
        };
        let api = match Api::new(server) {
            Ok(api) => api.with_token(token).with_workspace(workspace),
            Err(error) => {
                self.sign_in.busy = false;
                self.sign_in.error = Some(error.to_string());
                return;
            }
        };
        let seq = store.seq();
        self.sign_in.busy = false;
        self.sign_in.error = None;
        self.sign_in.challenge = None;
        self.account = Some(account);
        self.backend.set_api(Some(api));
        self.show_cached(store, saved_at, loaded.writer);
        self.backend.follow(seq);
        self.refresh_account_silently();
    }

    /// Switches to `workspace` from an already-loaded cache, connecting the gateway from its
    /// cached sequence number.
    pub(crate) fn open_workspace_from_cache(&mut self, workspace: WorkspaceId, loaded: LoadedCache) -> bool {
        let Some((store, saved_at)) = hydrate_store(loaded.workspace) else {
            return false;
        };
        let seq = store.seq();
        self.set_workspace(Some(workspace));
        // Finish this switch before a queued link can start another one.
        self.settle_switch();
        if let Some(account) = self.saved_account_mut() {
            account.last_workspace = Some(workspace);
        }
        self.save();
        self.close_invite();
        self.close_workspace_pages();
        self.show_cached(store, saved_at, loaded.writer);
        self.backend.follow(seq);
        true
    }

    /// Shows a workspace loaded from disk right away while the gateway connects and catches up.
    pub(crate) fn show_cached(&mut self, store: Store, saved_at: Timestamp, writer: CacheWriter) {
        let workspace = store.workspace().id;
        let last = self.saved_account().and_then(|account| account.last_channels.get(&workspace).copied());
        let mut home = Home::new(store, last);
        home.showing_cached = true;
        home.synced_at = Some(saved_at);
        home.cache = Some(writer);
        if let Some(saved_drafts) = self.saved_account().and_then(|account| account.drafts.get(&workspace)).cloned() {
            for saved_draft in saved_drafts {
                if !saved_draft.text.trim().is_empty() && home.store.channel(saved_draft.channel).is_some() {
                    let place = Place { channel: saved_draft.channel, thread: saved_draft.thread };
                    let edit = compose::from_markup(&saved_draft.text, &home);
                    home.drafts.insert(place, edit);
                }
            }
        }
        if let Some(place) = home.transcript.place() {
            home.focus(place);
        }
        if self.home.as_ref().is_some_and(|old| old.store.workspace().id != workspace) {
            for transfer_id in self.actions.fail_workspace_actions(crate::actions::ActionError::workspace_changed()) {
                self.backend.cancel_download(transfer_id);
            }
        }
        self.home = Some(home);
        // A clicked notice can open its conversation from the saved copy, before the server answers.
        self.on_workspace_shown_notifications();
        self.changed();
        self.resolve_pending_link(None);
    }

    /// Calls `accounts.me` in the background to refresh the workspace list and enforce workspace
    /// removal without disturbing an offline cached workspace.
    pub(crate) fn refresh_account_silently(&mut self) {
        self.backend.call(Me {}, |app, answer: Result<MeOutput, ApiError>| match answer {
            Ok(me) => {
                app.reconcile_account(me);
                app.resolve_pending_link(None);
            }
            Err(error) if error.code == ErrorCode::Unauthenticated => {
                app.forget();
                app.sign_in.error = Some(error.message);
            }
            // Staying offline while reading a cached copy is expected; retry once back online.
            Err(_) => {}
        });
    }

    /// Updates `account` and `workspaces` from `MeOutput`, pruning any cached workspaces the
    /// person no longer belongs to (and leaving the open workspace immediately if it was removed).
    pub(crate) fn reconcile_account(&mut self, me: MeOutput) {
        let account_id = me.account.id;
        let allowed: HashSet<WorkspaceId> = me.workspaces.iter().map(|entry| entry.workspace.id).collect();
        self.account = Some(me.account);
        self.workspaces = me.workspaces;

        let open_removed = self.home.as_ref().map(|home| home.store.workspace().id).filter(|id| !allowed.contains(id));
        if let Some(removed_id) = open_removed {
            self.removed_from_workspace(removed_id, Some("You aren't a member of that workspace any more.".into()));
        }

        if let (Some(store_cfg), Some((server, _))) = (self.cache_store.clone(), self.cache_identity()) {
            self.backend.background(
                move || {
                    for cached_ws in list_cached_workspaces(&store_cfg.dir, &server, account_id) {
                        if !allowed.contains(&cached_ws) {
                            let path = cache_path(&store_cfg.dir, &server, account_id, cached_ws);
                            wipe_path(&path);
                            store_cfg.keys.delete(&server, account_id, cached_ws);
                        }
                    }
                },
                |_, ()| {},
            );
        }
    }

    /// Opens or creates the encrypted cache writer for `workspace` off the UI thread and snapshots
    /// current in-memory state into it once ready.
    ///
    /// Does nothing when no [`CacheStore`] is configured or when the OS keychain is unavailable.
    pub(crate) fn attach_workspace_cache(&mut self, workspace: WorkspaceId) {
        let Some(store_cfg) = self.cache_store.clone() else { return };
        let Some((server, account)) = self.cache_identity() else { return };
        if self.home.as_ref().is_some_and(|home| home.store.workspace().id == workspace && home.cache.is_some()) {
            return;
        }
        self.backend.background(
            move || open_or_create_writer(&store_cfg, &server, account, workspace),
            move |app, writer| {
                let Some(writer) = writer else { return };
                let Some(home) = &mut app.home else { return };
                if home.store.workspace().id != workspace || home.cache.is_some() {
                    return;
                }
                home.cache = Some(writer);
                app.cache_snapshot_all(true);
            },
        );
    }

    /// Writes the full current `Store` snapshot (boot, all tail timelines/threads, and pending
    /// sends) to the active workspace's cache writer.
    pub(crate) fn cache_snapshot_all(&self, clear_timelines: bool) {
        let Some(home) = &self.home else { return };
        let Some(writer) = &home.cache else { return };
        let now = self.now;
        writer.push(CacheOp::SaveBoot {
            boot: Box::new(home.store.boot_snapshot()),
            saved_at: home.synced_at.unwrap_or(now),
            clear_timelines,
        });
        for channel in home.store.loaded_timelines() {
            if let Some((messages, more_before, tail_seq)) = home.store.confirmed_timeline(channel, None) {
                writer.push(CacheOp::SaveTimeline { channel, messages, more_before, tail_seq, touched_at: now });
                self.cache_bookmarks(channel);
            }
        }
        for (channel, root) in home.store.loaded_threads() {
            if let Some((messages, more_before, tail_seq)) = home.store.confirmed_timeline(channel, Some(root)) {
                writer.push(CacheOp::SaveThread { channel, root, messages, more_before, tail_seq, touched_at: now });
            }
        }
        for record in home.store.pending_sends() {
            if let Some(send) = to_cached_pending(record) {
                writer.push(CacheOp::SavePending { send });
            }
        }
    }

    /// Writes the latest confirmed boot snapshot to the active workspace's cache.
    pub(crate) fn cache_boot(&self, clear_timelines: bool) {
        let Some(home) = &self.home else { return };
        let Some(writer) = &home.cache else { return };
        writer.push(CacheOp::SaveBoot {
            boot: Box::new(home.store.boot_snapshot()),
            saved_at: home.synced_at.unwrap_or(self.now),
            clear_timelines,
        });
    }

    /// Persists the confirmed tail timeline for `place` into the active workspace's cache.
    pub(crate) fn cache_timeline(&self, place: Place) {
        let Some(home) = &self.home else { return };
        let Some(writer) = &home.cache else { return };
        let Some((messages, more_before, tail_seq)) = home.store.confirmed_timeline(place.channel, place.thread) else {
            return;
        };
        let touched_at = self.now;
        match place.thread {
            None => {
                writer.push(CacheOp::SaveTimeline { channel: place.channel, messages, more_before, tail_seq, touched_at });
                // The bookmark request can finish before the first history page.
                self.cache_bookmarks(place.channel);
            }
            Some(root) => writer.push(CacheOp::SaveThread { channel: place.channel, root, messages, more_before, tail_seq, touched_at }),
        }
    }

    /// Saves the confirmed list with its timeline. A public preview never enters the cache.
    pub(crate) fn cache_bookmarks(&self, channel: rivet_core::ChannelId) {
        if let Some(home) = &self.home
            && let Some(writer) = &home.cache
            && home.store.channel(channel).is_some()
            && let Some(snapshot) = home.store.bookmark_snapshot(channel)
        {
            writer.push(CacheOp::SaveBookmarks { channel, snapshot });
        }
    }

    /// Persists the effect of one applied gateway `event` at `seq` to the active workspace's cache.
    ///
    /// Applies message mutations directly against stored SQLite rows so the saved `boot.seq` can
    /// never advance past cached content, even when the UI is viewing an older jumped page
    /// (`more_after == true`).
    pub(crate) fn cache_event(&self, seq: rivet_core::EventSeq, event: &Event, applied: &Applied) {
        if !applied.applied {
            return;
        }
        let Some(home) = &self.home else { return };
        let Some(writer) = &home.cache else { return };
        let now = self.now;
        match event {
            Event::BookmarkAdded { .. }
            | Event::BookmarkUpdated { .. }
            | Event::BookmarkRemoved { .. }
            | Event::BookmarksReordered { .. } => {
                if let Some(channel) = applied.channel {
                    self.cache_bookmarks(channel);
                }
                self.cache_boot(false);
            }
            Event::ChannelLeft { channel } | Event::ChannelDeleted { channel } => {
                writer.push(CacheOp::RemoveChannel { channel: *channel });
                self.cache_boot(false);
            }
            Event::MessagePosted { message, nonce, .. } => {
                if let Some(nonce) = nonce {
                    writer.push(CacheOp::RemovePending { nonce: *nonce });
                }
                if message.thread.is_none() || message.broadcast {
                    writer.push(CacheOp::UpsertMessage {
                        channel: message.channel,
                        thread: None,
                        message: Box::new(message.clone()),
                        touched_at: now,
                    });
                }
                if let Some(root) = message.thread {
                    writer.push(CacheOp::UpsertMessage {
                        channel: message.channel,
                        thread: Some(root),
                        message: Box::new(message.clone()),
                        touched_at: now,
                    });
                }
                self.cache_boot(false);
            }
            Event::MessageUpdated { message } => {
                writer.push(CacheOp::ApplyMessageUpdated { message: Box::new(message.clone()), seq, touched_at: now });
                self.cache_boot(false);
            }
            Event::ReactionUpdated { channel, message, emoji, member, on } => {
                writer.push(CacheOp::ApplyReaction {
                    channel: *channel,
                    message: *message,
                    emoji: emoji.clone(),
                    member: *member,
                    on: *on,
                    seq,
                    touched_at: now,
                });
                self.cache_boot(false);
            }
            Event::LinkPreviewsUpdated { channel, message, previews, .. } => {
                writer.push(CacheOp::ApplyLinkPreviews {
                    channel: *channel,
                    message: *message,
                    previews: previews.clone(),
                    seq,
                    touched_at: now,
                });
                self.cache_boot(false);
            }
            Event::CanvasAccessChanged { .. } | Event::CanvasUpdated { .. } | Event::CanvasDeleted { .. } => {
                // Only advance the saved sequence; canvas content lives on the server.
                self.cache_boot(false);
            }
            Event::ListUpdated { .. }
            | Event::ListRemoved { .. }
            | Event::ListFieldsUpdated { .. }
            | Event::ListViewsUpdated { .. }
            | Event::ListItemUpdated { .. }
            | Event::ListPositionsUpdated { .. }
            | Event::ListItemDeleted { .. }
            | Event::ListCommentAdded { .. }
            | Event::ListCommentUpdated { .. }
            | Event::ListCommentDeleted { .. } => {
                // Work-tracking lists are fetched on demand; only advance the cached sequence.
                self.cache_boot(false);
            }
            Event::MessagesPurged { channel, messages, .. } => {
                // Saving only the new `seq` would leave the expired text on this computer, and the
                // server never sends the purge again.
                writer.push(CacheOp::PurgeMessages { channel: *channel, messages: messages.clone(), seq, touched_at: now });
                self.cache_boot(false);
            }
            Event::Unknown => {
                // An unknown event from a newer server may have altered cached messages; clear
                // cached timelines so saved content never lags behind the saved `seq`.
                self.cache_boot(true);
            }
            _ => {
                self.cache_boot(false);
            }
        }
    }

    /// Converts any composer send waiting on unuploaded files into a persisted failed send before
    /// quitting so Rivet never drops the user's intent or later sends a message missing its file.
    pub(crate) fn record_waiting_attachment_sends_failed(&mut self) {
        let now = self.now;
        let waiting_places: Vec<Place> = self
            .home
            .as_ref()
            .map(|home| {
                home.attach
                    .drafts
                    .iter()
                    .filter(|(_, draft)| draft.waiting_to_send && (draft.has_in_flight() || draft.has_failed()))
                    .map(|(&place, _)| place)
                    .collect()
            })
            .unwrap_or_default();
        if waiting_places.is_empty() {
            return;
        }
        let mut recorded_nonces = Vec::new();
        if let Some(home) = &mut self.home {
            for place in waiting_places {
                let Some(draft_files) = home.attach.drafts.remove(&place) else { continue };
                let ready_ids: Vec<rivet_core::FileId> = draft_files
                    .items
                    .into_iter()
                    .filter_map(|item| match item.state {
                        UploadState::Ready(file) => Some(file.id),
                        UploadState::Uploading { .. } | UploadState::Failed(_) => None,
                    })
                    .collect();
                let raw = home.drafts.remove(&place).map(|edit| compose::to_markup(&edit)).unwrap_or_default();
                let (kind, text) = match rivet_core::commands::parse_command(&raw) {
                    Some(cmd) if matches!(cmd.name.as_str(), "me" | "shrug") => crate::slash::message_body(&cmd.name, &cmd.args),
                    _ => (Default::default(), raw.trim().to_owned()),
                };
                home.drafts_dirty = true;
                let broadcast = place.thread.is_some() && home.broadcast_places.remove(&place);
                let nonce = Uuid::new_v4();
                let post = Post {
                    channel: place.channel,
                    text,
                    thread: place.thread,
                    broadcast,
                    nonce,
                    files: ready_ids,
                    kind,
                    blocks: Vec::new(),
                };
                let error = ApiError::invalid(
                    "An attached file didn't finish uploading before Rivet closed, so this message wasn't sent. Attach the file again to send it.",
                );
                home.store.post_failed_missing_files(&post, now, error);
                recorded_nonces.push(nonce);
            }
        }
        for nonce in recorded_nonces {
            self.cache_pending_send(nonce);
        }
    }

    /// Persists the pending or failed send identified by `nonce`, including uploaded file IDs.
    pub(crate) fn cache_pending_send(&self, nonce: Uuid) {
        let Some(home) = &self.home else { return };
        let Some(writer) = &home.cache else { return };
        if let Some(record) = home.store.pending_send_record(nonce)
            && let Some(send) = to_cached_pending(record)
        {
            writer.push(CacheOp::SavePending { send });
        }
    }

    /// Removes the persisted pending send for `nonce` after confirmation or discard.
    pub(crate) fn cache_remove_pending(&self, nonce: Uuid) {
        let Some(home) = &self.home else { return };
        let Some(writer) = &home.cache else { return };
        writer.push(CacheOp::RemovePending { nonce });
    }

    /// Sends the oldest waiting (non-failed) pending message when online and no send is currently
    /// in flight, so offline messages go out strictly once and in order.
    pub(crate) fn flush_outbox(&mut self) {
        let next = {
            let Some(home) = &mut self.home else { return };
            if home.connection != Connection::Online || home.outbox_in_flight.is_some() {
                return;
            }
            let Some(record) = home.store.pending_sends().into_iter().find(|item| item.failed.is_none() && !item.missing_files) else {
                return;
            };
            let attach_files = home.attach.pending_file_ids(record.nonce);
            let files = if record.files.is_empty() { attach_files } else { record.files };
            home.outbox_in_flight = Some(record.nonce);
            Post {
                channel: record.channel,
                text: record.text,
                thread: record.thread,
                broadcast: record.broadcast,
                nonce: record.nonce,
                files,
                kind: record.kind,
                blocks: Vec::new(),
            }
        };
        self.dispatch_post(next);
    }

    /// Dispatches one `messages.post` call through the shared action helper and advances the
    /// ordered outbox when it finishes.
    pub(crate) fn dispatch_post(&mut self, post: Post) {
        crate::actions::messages::dispatch_post_outbox(self, post);
    }

    /// Handles removal from `workspace`: leaves it if open, clears saved workspace entries, and
    /// deletes its encrypted cache file and keychain key off the UI thread.
    pub(crate) fn removed_from_workspace(&mut self, workspace: WorkspaceId, reason: Option<String>) {
        let identity = self.cache_identity();
        self.workspaces.retain(|entry| entry.workspace.id != workspace);
        if let Some(account) = self.saved_account_mut() {
            if account.last_workspace == Some(workspace) {
                account.last_workspace = None;
            }
            account.last_channels.remove(&workspace);
            account.drafts.remove(&workspace);
        }
        let active_writer = self.home.as_mut().filter(|home| home.store.workspace().id == workspace).and_then(|home| home.cache.take());
        if self.home.as_ref().is_some_and(|home| home.store.workspace().id == workspace) {
            self.leave_workspace();
            if let Some(reason) = reason {
                self.sign_in.error = Some(reason);
            }
        } else {
            self.save();
        }
        if let Some((server, account)) = identity {
            self.evict_workspace_cache(server, account, workspace, active_writer);
        } else if let Some(writer) = active_writer {
            self.backend.background(move || writer.wipe_and_wait(), |_, ()| {});
        }
    }

    /// Deletes one workspace's SQLite cache file and keychain key off the UI thread, waiting for
    /// any active or detached writer on that file to stop before removing the file and key.
    pub(crate) fn evict_workspace_cache(
        &mut self,
        server: Url,
        account: AccountId,
        workspace: WorkspaceId,
        active_writer: Option<CacheWriter>,
    ) {
        let Some(store_cfg) = self.cache_store.clone() else {
            if let Some(writer) = active_writer {
                self.backend.background(move || writer.wipe_and_wait(), |_, ()| {});
            }
            return;
        };
        self.backend.background(
            move || {
                if let Some(writer) = active_writer {
                    writer.wipe_and_wait();
                }
                let path = cache_path(&store_cfg.dir, &server, account, workspace);
                wipe_path(&path);
                store_cfg.keys.delete(&server, account, workspace);
            },
            |_, ()| {},
        );
    }

    /// Deletes every workspace cache file and keychain key for `(server, account)` off the UI
    /// thread when signing out, stopping any detached writers first so nothing can be recreated.
    pub(crate) fn wipe_account_caches(
        &mut self,
        server: Url,
        account: AccountId,
        known_workspaces: Vec<WorkspaceId>,
        active_writer: Option<CacheWriter>,
    ) {
        let Some(store_cfg) = self.cache_store.clone() else {
            if let Some(writer) = active_writer {
                self.backend.background(move || writer.wipe_and_wait(), |_, ()| {});
            }
            return;
        };
        self.backend.background(
            move || {
                if let Some(writer) = active_writer {
                    writer.wipe_and_wait();
                }
                let mut workspaces: HashSet<WorkspaceId> = known_workspaces.into_iter().collect();
                workspaces.extend(list_cached_workspaces(&store_cfg.dir, &server, account));
                let dir = account_cache_dir(&store_cfg.dir, &server, account);
                wipe_dir(&dir);
                for workspace in workspaces {
                    store_cfg.keys.delete(&server, account, workspace);
                }
            },
            |_, ()| {},
        );
    }
}
