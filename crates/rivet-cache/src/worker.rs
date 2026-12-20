//! Dedicated background SQLite writer that batches cache mutations off the UI thread.
//!
//! Callers push [`CacheOp`] values without waiting on disk IO. Dropping a [`CacheWriter`] signals
//! its worker to finish remaining writes in the background and returns immediately so switching
//! workspaces never stalls drawing.
//!
//! A per-file lease table ([`PathLease`]) serializes access to each `.sqlite` path across
//! overlapping opens, rapid workspace switches, app-quit flushes ([`flush_all_in`]), and sign-out
//! wipes ([`wipe_path`], [`wipe_dir`]).

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::db::CacheDb;
use crate::{CacheOp, remove_cache_files};

/// Default wait to coalesce a burst of events into one SQLite transaction.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(150);

/// Shared queue and condition variable owned by one [`CacheWriter`] and its background thread.
pub(crate) type SharedQueue = Arc<(Mutex<Queue>, Condvar)>;

/// Per-file coordination state for one `.sqlite` cache path.
///
/// Lock hierarchy (always acquired in strictly ascending order, never reversed):
/// 1. [`FILE_GATES`] — held only to look up, insert, or prune an `Arc<PathGate>`.
/// 2. [`PathGate::state`] — held only to check/update `active`, `waiters`, or clone `writer`.
/// 3. [`Queue`] — never locked while holding level 1 or level 2.
struct GateState {
    /// `true` while a [`CacheDb`] or wipe holds exclusive ownership of this cache file.
    active: bool,
    /// Number of threads currently blocked waiting to acquire this gate.
    waiters: usize,
    /// Queue handle of the [`CacheWriter`] currently owning this file, if any.
    writer: Option<SharedQueue>,
}

/// Synchronization primitive guarding one cache file path across threads.
struct PathGate {
    /// Mutable lease state for this file path.
    state: Mutex<GateState>,
    /// Wakes waiters whenever the active lease drops.
    cv: Condvar,
}

/// Process-wide table of active or contended cache file paths.
static FILE_GATES: LazyLock<Mutex<HashMap<PathBuf, Arc<PathGate>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Exclusive RAII lease on one `.sqlite` cache file path.
///
/// Held inside [`CacheDb`] and dropped *after* its SQLite connection closes (and after files are
/// unlinked on wipe), guaranteeing that a fast reopen or wipe waits until any detached background
/// writer finishes committing and closes its file handle.
pub(crate) struct PathLease {
    /// Key under which `gate` is stored in [`FILE_GATES`].
    path: PathBuf,
    /// Shared per-path gate released on drop.
    gate: Arc<PathGate>,
}

impl PathLease {
    /// Acquires exclusive ownership of `path`, waiting until any previous [`CacheDb`] or detached
    /// [`CacheWriter`] on the same file finishes and closes SQLite.
    ///
    /// If a detached writer (`closing == true`) currently holds `path`, this immediately wakes it
    /// to skip any remaining debounce wait so reopening is fast.
    pub(crate) fn acquire(path: PathBuf) -> Self {
        let gate = get_or_insert_gate(&path);
        // If a detached writer is sleeping in its debounce timer, tell it to flush right away.
        let active_writer = {
            let state = gate.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.writer.clone()
        };
        if let Some(writer) = active_writer {
            let mut queue = writer.0.lock().unwrap_or_else(PoisonError::into_inner);
            if queue.closing {
                queue.flush_requested = true;
                writer.1.notify_all();
            }
        }
        let mut state = gate.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.waiters += 1;
        while state.active {
            state = gate.cv.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
        state.waiters -= 1;
        state.active = true;
        drop(state);
        Self { path, gate }
    }

    /// Registers a [`CacheWriter`]'s queue on this lease so quit flushes and sign-out wipes can
    /// wake or cancel the worker even after the writer has been dropped on the UI thread.
    pub(crate) fn attach_writer(&self, writer: SharedQueue) {
        let mut state = self.gate.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.writer = Some(writer);
    }
}

impl Drop for PathLease {
    fn drop(&mut self) {
        let can_prune = {
            let mut state = self.gate.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.active = false;
            state.writer = None;
            self.gate.cv.notify_all();
            state.waiters == 0
        };
        if can_prune {
            // Lock order: level 1 (`FILE_GATES`) -> level 2 (`gate.state`), matching the global hierarchy.
            let mut table = FILE_GATES.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = table.get(&self.path)
                && Arc::ptr_eq(entry, &self.gate)
            {
                let idle = {
                    let state = self.gate.state.lock().unwrap_or_else(PoisonError::into_inner);
                    !state.active && state.waiters == 0
                };
                if idle {
                    table.remove(&self.path);
                }
            }
        }
    }
}

/// Looks up or inserts the [`PathGate`] for `path` without holding the global table lock afterward.
fn get_or_insert_gate(path: &Path) -> Arc<PathGate> {
    let mut table = FILE_GATES.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(table.entry(path.to_path_buf()).or_insert_with(|| {
        Arc::new(PathGate { state: Mutex::new(GateState { active: false, waiters: 0, writer: None }), cv: Condvar::new() })
    }))
}

/// Collects all currently registered gates whose cache path lives under `dir`.
fn gates_in_dir(dir: &Path) -> Vec<Arc<PathGate>> {
    let table = FILE_GATES.lock().unwrap_or_else(PoisonError::into_inner);
    table.iter().filter(|(path, _)| path.starts_with(dir)).map(|(_, gate)| Arc::clone(gate)).collect()
}

/// Flushes every active and recently detached [`CacheWriter`] under `dir` and waits until all
/// queued batches have committed to SQLite.
///
/// Called when quitting the app so writes from both the open workspace and any workspace that was
/// just switched away from reach disk safely. Scoped to `dir` so tests in isolated temporary
/// folders never wait on each other.
pub fn flush_all_in(dir: &Path) {
    for gate in gates_in_dir(dir) {
        let writer = {
            let state = gate.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.writer.clone()
        };
        if let Some(writer) = writer {
            let mut queue = writer.0.lock().unwrap_or_else(PoisonError::into_inner);
            let target = queue.queued;
            queue.flush_requested = true;
            writer.1.notify_all();
            if queue.closing {
                // Detached writer: wait until it finishes its final commit and exits.
                while !queue.stopped {
                    queue = writer.1.wait(queue).unwrap_or_else(PoisonError::into_inner);
                }
            } else {
                while queue.written < target && !queue.stopped {
                    queue = writer.1.wait(queue).unwrap_or_else(PoisonError::into_inner);
                }
            }
        }
    }
}

/// Cancels any active or detached writer on `path`, waits for its SQLite connection to close, and
/// removes the `.sqlite`, `-wal`, and `-shm` files on disk.
///
/// Run this off the UI thread (for example inside `Backend::background`).
pub fn wipe_path(path: &Path) {
    let gate = get_or_insert_gate(path);
    let writer = {
        let state = gate.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.writer.clone()
    };
    if let Some(writer) = writer {
        let mut queue = writer.0.lock().unwrap_or_else(PoisonError::into_inner);
        queue.ops.clear();
        queue.wipe = true;
        queue.closing = true;
        writer.1.notify_all();
    }
    let _lease = PathLease::acquire(path.to_path_buf());
    remove_cache_files(path);
}

/// Cancels every active or detached writer under `dir`, waits for every SQLite handle under `dir`
/// to close, and removes the entire directory.
///
/// Used on sign-out so a recently switched-away workspace writer finishing in the background can
/// never recreate a deleted cache file after sign-out completes.
pub fn wipe_dir(dir: &Path) {
    let gates = gates_in_dir(dir);
    for gate in &gates {
        let writer = {
            let state = gate.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.writer.clone()
        };
        if let Some(writer) = writer {
            let mut queue = writer.0.lock().unwrap_or_else(PoisonError::into_inner);
            queue.ops.clear();
            queue.wipe = true;
            queue.closing = true;
            writer.1.notify_all();
        }
    }
    for gate in gates {
        let mut state = gate.state.lock().unwrap_or_else(PoisonError::into_inner);
        while state.active {
            state = gate.cv.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// Shared queue state synchronized between UI callers and the background writer thread.
pub(crate) struct Queue {
    /// Queued operations awaiting the next batched SQLite transaction.
    ops: Vec<CacheOp>,
    /// Monotonic counter incremented every time [`CacheWriter::push`] adds an operation.
    queued: u64,
    /// Highest `queued` counter committed to SQLite so far.
    written: u64,
    /// Set by [`CacheWriter::flush`] to skip the debounce delay for the current batch.
    flush_requested: bool,
    /// Tells the writer thread to commit remaining work and exit cleanly.
    closing: bool,
    /// Tells the writer thread to discard queued writes, close SQLite, and delete the cache files.
    wipe: bool,
    /// Set once the writer thread has exited (or failed to start) so waiters never hang.
    stopped: bool,
}

/// Drop guard that marks [`Queue::stopped`] even if the writer thread unwinds unexpectedly.
struct StopGuard {
    /// Shared queue and condition variable shared with [`CacheWriter`].
    shared: SharedQueue,
}

impl Drop for StopGuard {
    fn drop(&mut self) {
        let mut queue = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
        queue.stopped = true;
        self.shared.1.notify_all();
    }
}

/// Writes workspace cache updates on one background thread without blocking drawing.
///
/// Dropping a `CacheWriter` signals the worker to flush remaining writes in the background and
/// returns immediately, so switching workspaces never freezes the UI thread. Call
/// [`CacheWriter::flush`] (or [`flush_all_in`] on quit) when you need to wait for disk commits,
/// and [`CacheWriter::wipe_and_wait`] on a background thread when signing out or losing a
/// workspace.
pub struct CacheWriter {
    /// Shared queue and condition variable coordinating callers with the worker thread.
    shared: SharedQueue,
    /// Background thread handle, joined only by [`Self::wipe_and_wait`] (never in [`Drop`]).
    worker: Option<thread::JoinHandle<()>>,
}

// Custom `Debug` reports only whether the worker is still running, never queued message contents.
impl fmt::Debug for CacheWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CacheWriter").field("running", &self.worker.is_some()).finish()
    }
}

impl CacheWriter {
    /// Spawns a background writer that owns `db` and coalesces bursts over `debounce`.
    #[must_use]
    pub fn start(db: CacheDb, debounce: Duration) -> Self {
        Self::start_inner(db, debounce, None)
    }

    /// Spawns a background writer with a test hook run right before each SQLite batch commit.
    #[cfg(test)]
    pub(crate) fn start_with_before_batch(db: CacheDb, debounce: Duration, before_batch: Box<dyn FnMut() + Send + 'static>) -> Self {
        Self::start_inner(db, debounce, Some(before_batch))
    }

    /// Shared worker-thread startup used by [`Self::start`] and tests.
    fn start_inner(db: CacheDb, debounce: Duration, before_batch: Option<Box<dyn FnMut() + Send + 'static>>) -> Self {
        let shared: SharedQueue = Arc::new((
            Mutex::new(Queue {
                ops: Vec::new(),
                queued: 0,
                written: 0,
                flush_requested: false,
                closing: false,
                wipe: false,
                stopped: false,
            }),
            Condvar::new(),
        ));
        // Register the queue on `db`'s path lease before spawning so `flush_all_in`, `wipe_dir`,
        // and rapid reopens can immediately coordinate with this worker.
        db.attach_writer(Arc::clone(&shared));
        let worker_shared = Arc::clone(&shared);
        let worker = match thread::Builder::new().name("rivet-cache".into()).spawn(move || {
            run_worker(db, debounce, worker_shared, before_batch);
        }) {
            Ok(handle) => Some(handle),
            Err(error) => {
                tracing::warn!(%error, "couldn't start the background cache writer thread");
                let mut queue = shared.0.lock().unwrap_or_else(PoisonError::into_inner);
                queue.stopped = true;
                None
            }
        };
        Self { shared, worker }
    }

    /// Queues one cache operation to be committed off the UI thread. Never waits on disk IO.
    pub fn push(&self, op: CacheOp) {
        let mut queue = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
        if queue.wipe || queue.closing || queue.stopped {
            return;
        }
        queue.ops.push(op);
        queue.queued = queue.queued.wrapping_add(1);
        self.shared.1.notify_one();
    }

    /// Waits until every operation passed to [`Self::push`] so far has committed to SQLite.
    pub fn flush(&self) {
        let mut queue = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
        let target = queue.queued;
        if queue.written >= target || queue.stopped {
            return;
        }
        queue.flush_requested = true;
        self.shared.1.notify_all();
        while queue.written < target && !queue.stopped {
            queue = self.shared.1.wait(queue).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Cancels any unwritten updates, closes SQLite, deletes the cache files on disk, and waits
    /// for the writer thread to finish.
    ///
    /// Call this off the UI thread (for example inside `Backend::background`) so deleting the
    /// cache never blocks drawing.
    pub fn wipe_and_wait(mut self) {
        {
            let mut queue = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
            queue.ops.clear();
            queue.wipe = true;
            queue.closing = true;
            self.shared.1.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for CacheWriter {
    fn drop(&mut self) {
        // Signal the worker to commit remaining ops and exit on its own thread without joining,
        // so dropping a writer on workspace switch never blocks the UI thread.
        let mut queue = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
        queue.closing = true;
        self.shared.1.notify_all();
    }
}

/// Runs the background writer loop until closed or wiped.
fn run_worker(mut db: CacheDb, debounce: Duration, shared: SharedQueue, mut before_batch: Option<Box<dyn FnMut() + Send + 'static>>) {
    let _guard = StopGuard { shared: Arc::clone(&shared) };
    loop {
        let (batch, version, wipe) = {
            let mut queue = shared.0.lock().unwrap_or_else(PoisonError::into_inner);
            while queue.ops.is_empty() && !queue.closing && !queue.wipe {
                queue = shared.1.wait(queue).unwrap_or_else(PoisonError::into_inner);
            }
            if queue.wipe {
                (Vec::new(), queue.queued, true)
            } else if queue.ops.is_empty() && queue.closing {
                break;
            } else {
                // Wait briefly for any follow-up events in the same burst before opening SQLite.
                if !debounce.is_zero() && !queue.closing && !queue.flush_requested {
                    let deadline = Instant::now() + debounce;
                    while !queue.closing && !queue.wipe && !queue.flush_requested {
                        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                            break;
                        };
                        let (next, timeout) = shared.1.wait_timeout(queue, remaining).unwrap_or_else(PoisonError::into_inner);
                        queue = next;
                        if timeout.timed_out() {
                            break;
                        }
                    }
                }
                if queue.wipe {
                    (Vec::new(), queue.queued, true)
                } else {
                    let ops = std::mem::take(&mut queue.ops);
                    let version = queue.queued;
                    queue.flush_requested = false;
                    (ops, version, false)
                }
            }
        };

        if wipe {
            db.wipe();
            return;
        }

        if let Some(hook) = before_batch.as_mut() {
            hook();
            // Re-check `wipe` in case sign-out requested deletion while this batch was waiting.
            let should_wipe = shared.0.lock().unwrap_or_else(PoisonError::into_inner).wipe;
            if should_wipe {
                db.wipe();
                return;
            }
        }

        let compacted = compact_batch(batch);
        if let Err(error) = db.apply_batch(&compacted) {
            tracing::warn!(%error, "couldn't write workspace cache batch");
        }

        let mut queue = shared.0.lock().unwrap_or_else(PoisonError::into_inner);
        queue.written = queue.written.max(version);
        shared.1.notify_all();
    }
    // Close SQLite and release `PathLease` explicitly before `_guard` marks `stopped = true`, so
    // `flush_all_in` only returns once the file handle is fully closed and idle.
    drop(db);
}

/// Drops redundant superseded operations inside a single batch while preserving order of effects.
///
/// For example, if a burst emits five `SaveBoot` snapshots without clearing timelines, only the
/// newest snapshot needs to be encrypted and written.
fn compact_batch(ops: Vec<CacheOp>) -> Vec<CacheOp> {
    if ops.len() <= 1 {
        return ops;
    }
    let last_plain_boot = ops.iter().rposition(|op| matches!(op, CacheOp::SaveBoot { clear_timelines: false, .. }));
    let last_clear_boot = ops.iter().rposition(|op| matches!(op, CacheOp::SaveBoot { clear_timelines: true, .. }));

    let mut out = Vec::with_capacity(ops.len());
    for (idx, op) in ops.into_iter().enumerate() {
        // Any operation before a `clear_timelines: true` boot that writes timelines/messages is
        // immediately wiped by that boot, so skip it unless it's a pending send.
        if let Some(clear_idx) = last_clear_boot
            && idx < clear_idx
            && matches!(
                op,
                CacheOp::SaveBoot { .. }
                    | CacheOp::SaveBookmarks { .. }
                    | CacheOp::SaveTimeline { .. }
                    | CacheOp::SaveThread { .. }
                    | CacheOp::UpsertMessage { .. }
                    | CacheOp::ApplyMessageUpdated { .. }
                    | CacheOp::ApplyReaction { .. }
                    | CacheOp::ApplyLinkPreviews { .. }
                    | CacheOp::RemoveMessage { .. }
                    | CacheOp::PurgeMessages { .. }
            )
        {
            continue;
        }
        // Keep only the newest plain `SaveBoot` after the last `clear_timelines` boot.
        if matches!(op, CacheOp::SaveBoot { clear_timelines: false, .. }) && Some(idx) != last_plain_boot {
            continue;
        }
        out.push(op);
    }
    out
}
