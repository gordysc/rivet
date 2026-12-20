//! What's kept between runs: who's signed in and where they left off, in a file, and their tokens,
//! in the system's keychain.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::{env, fs, io, thread};

use rivet_cache::CacheKey;
use rivet_client::session::SavedState;
use rivet_core::account::Secret;
use rivet_core::{AccountId, WorkspaceId};
use rune::credentials::{CredentialError, Credentials};
use url::Url;

use crate::preferences::Preferences;

/// `$XDG_CONFIG_HOME/rivet`, `~/Library/Application Support/Rivet` or `%APPDATA%\Rivet`. `None`
/// when the system doesn't say where home is.
#[must_use]
pub fn folder() -> Option<PathBuf> {
    folder_for_profile(None)
}

/// Configuration folder for an optional named profile (or the default profile when `None`).
///
/// Named profiles live under `<base>/profiles/<name>` so multiple profiles keep separate saved
/// state, caches, preferences, and single-instance channels.
#[must_use]
pub fn folder_for_profile(profile: Option<&str>) -> Option<PathBuf> {
    let var = |name: &str| env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    // `cfg!` evaluates at compile time so all three OS branches still type-check on Linux CI.
    let base = if cfg!(target_os = "windows") {
        var("APPDATA").map(|d| d.join("Rivet"))
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|d| d.join("Library/Application Support/Rivet"))
    } else {
        var("XDG_CONFIG_HOME").or_else(|| var("HOME").map(|d| d.join(".config"))).map(|d| d.join("rivet"))
    }?;
    match profile {
        Some(name) => Some(base.join("profiles").join(name)),
        None => Some(base),
    }
}

/// Folder holding encrypted per-workspace SQLite cache files under [`folder`].
#[must_use]
pub fn cache_folder() -> Option<PathBuf> {
    folder().map(|dir| dir.join("cache"))
}

/// Private folder where downloaded update binaries are staged under `profile_dir`.
#[must_use]
pub fn updates_folder(profile_dir: &Path) -> PathBuf {
    profile_dir.join("updates")
}

/// What was saved, or nothing when there is no file or it can't be read.
#[must_use]
pub fn load(path: &Path) -> SavedState {
    match fs::read(path) {
        Ok(json) => serde_json::from_slice(&json).unwrap_or_else(|error| {
            tracing::warn!(%error, path = %path.display(), "ignoring a file that can't be read");
            SavedState::new()
        }),
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(%error, path = %path.display(), "couldn't read what was saved");
            }
            SavedState::new()
        }
    }
}

/// Saves beside the file and renames over it, so a crash can't leave half a file.
///
/// # Errors
///
/// When the folder or file can't be written.
pub fn save(path: &Path, state: &SavedState) -> io::Result<()> {
    write_json(path, state)
}

/// Reads saved local preferences, falling back to [`Preferences::default`] when the file is
/// missing, older, newer, or damaged.
#[must_use]
pub fn load_preferences(path: &Path) -> Preferences {
    match fs::read(path) {
        Ok(json) => Preferences::from_json(&json).unwrap_or_else(|| {
            tracing::warn!(path = %path.display(), "ignoring a preferences file that can't be used");
            Preferences::default()
        }),
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(%error, path = %path.display(), "couldn't read preferences");
            }
            Preferences::default()
        }
    }
}

/// Writes local preferences atomically so a crash can't leave half a file.
///
/// # Errors
///
/// When the folder or file can't be written.
pub fn save_preferences(path: &Path, preferences: &Preferences) -> io::Result<()> {
    write_json(path, preferences)
}

/// Serializes `value` as pretty JSON into a sibling temp file and renames it onto `path`.
///
/// # Errors
///
/// When the folder, temp file, or rename fails.
fn write_json<T: serde::Serialize>(path: &Path, value: &T) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let temporary = path.with_extension("json.tmp");
    // `?` converts `serde_json::Error` into `io::Error` via its `From` implementation.
    fs::write(&temporary, serde_json::to_vec_pretty(value)?)?;
    fs::rename(&temporary, path)
}

/// Shared state between UI callers and [`Saver`]'s background writer thread.
struct Queue<T> {
    /// Newest snapshot waiting to be written, replacing any older unwritten one.
    pending: Option<T>,
    /// Monotonic counter incremented each time [`Saver::save`] queues a snapshot.
    queued: u64,
    /// Highest `queued` counter whose write has completed on disk.
    written: u64,
    /// Tells the writer thread to exit after writing any remaining `pending` snapshot.
    closing: bool,
    /// Set once the writer thread has stopped (or failed to start), so [`Saver::flush`] never hangs.
    stopped: bool,
}

/// Drop guard that marks [`Queue::stopped`] if the writer thread ever unwinds unexpectedly.
struct StopGuard<T> {
    /// Shared queue and condition variable shared with [`Saver`].
    shared: Arc<(Mutex<Queue<T>>, Condvar)>,
}

impl<T> Drop for StopGuard<T> {
    fn drop(&mut self) {
        let mut queue = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
        queue.stopped = true;
        self.shared.1.notify_all();
    }
}

/// Writes JSON snapshots of type `T` to disk on one background thread, in order.
///
/// Rapid calls to [`Saver::save`] overwrite any unwritten snapshot so the newest state is always
/// written last and two writes never race on the same temporary file. Calling [`Saver::flush`] or
/// dropping the saver waits for the newest queued snapshot to finish writing.
pub struct Saver<T> {
    /// Shared queue holding at most one pending snapshot and its write counters.
    shared: Arc<(Mutex<Queue<T>>, Condvar)>,
    /// Dedicated background writer thread, joined on drop.
    worker: Option<thread::JoinHandle<()>>,
}

impl<T: serde::Serialize + Send + 'static> Saver<T> {
    /// Starts a background writer that saves snapshots to `path`.
    ///
    /// `T` must be `Send + 'static` so each queued snapshot can move onto the writer thread.
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        let shared = Arc::new((Mutex::new(Queue { pending: None, queued: 0, written: 0, closing: false, stopped: false }), Condvar::new()));
        let worker_shared = Arc::clone(&shared);
        let worker = match thread::Builder::new().name("rivet-save".into()).spawn(move || {
            let _guard = StopGuard { shared: Arc::clone(&worker_shared) };
            loop {
                let (snapshot, version) = {
                    let mut queue = worker_shared.0.lock().unwrap_or_else(PoisonError::into_inner);
                    while queue.pending.is_none() && !queue.closing {
                        queue = worker_shared.1.wait(queue).unwrap_or_else(PoisonError::into_inner);
                    }
                    if let Some(snapshot) = queue.pending.take() {
                        (snapshot, queue.queued)
                    } else {
                        break;
                    }
                };
                if let Err(error) = write_json(&path, &snapshot) {
                    tracing::warn!(%error, path = %path.display(), "couldn't save state");
                }
                let mut queue = worker_shared.0.lock().unwrap_or_else(PoisonError::into_inner);
                queue.written = queue.written.max(version);
                worker_shared.1.notify_all();
            }
        }) {
            Ok(handle) => Some(handle),
            Err(error) => {
                tracing::warn!(%error, "couldn't start the background saver thread");
                let mut queue = shared.0.lock().unwrap_or_else(PoisonError::into_inner);
                queue.stopped = true;
                None
            }
        };
        Self { shared, worker }
    }

    /// Queues `state` to be written off the UI thread without blocking on disk IO.
    pub fn save(&self, state: T) {
        let mut queue = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
        queue.pending = Some(state);
        queue.queued = queue.queued.wrapping_add(1);
        self.shared.1.notify_one();
    }

    /// Waits until the newest snapshot passed to [`Self::save`] has finished writing to disk.
    pub fn flush(&self) {
        let mut queue = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
        let target = queue.queued;
        while queue.written < target && !queue.stopped {
            queue = self.shared.1.wait(queue).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl<T> Drop for Saver<T> {
    fn drop(&mut self) {
        {
            let mut queue = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
            queue.closing = true;
            self.shared.1.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// The local proxy port for a temporary developer session without disk or keychain access.
pub(crate) fn diagnostics_port() -> Option<u16> {
    env::var("RIVET_DIAGNOSTICS_PORT").ok()?.parse().ok().filter(|port| *port != 0)
}

/// The keychain keeps one entry for each account on each server.
fn service(server: &Url) -> String {
    format!("dev.rivet.Rivet {server}")
}

/// Keeps an account's token. It can wait for the person to unlock the keychain, so never call it on
/// the UI thread.
///
/// # Errors
///
/// When the system has no keychain, or the person refuses.
pub fn keep_token(server: &Url, account: AccountId, token: &Secret) -> Result<(), CredentialError> {
    if diagnostics_port().is_some() {
        return Ok(());
    }
    Credentials::system().write_account(&service(server), &account.to_string(), token.expose().as_bytes())
}

/// An account's token, if one was kept. The same warning applies as for [`keep_token`].
///
/// # Errors
///
/// When the system has no keychain, or the person refuses.
pub fn token(server: &Url, account: AccountId) -> Result<Option<Secret>, CredentialError> {
    if diagnostics_port().is_some() {
        return Ok(None);
    }
    let found = Credentials::system().read_account(&service(server), &account.to_string())?;
    Ok(found.and_then(|found| String::from_utf8(found.secret().to_vec()).ok()).map(Secret::new))
}

/// Forgets an account's token. The same warning applies as for [`keep_token`].
///
/// # Errors
///
/// When the system has no keychain, or the person refuses.
pub fn forget_token(server: &Url, account: AccountId) -> Result<(), CredentialError> {
    if diagnostics_port().is_some() {
        return Ok(());
    }
    // `.map(drop)` discards the returned inner value to produce `Result<(), CredentialError>`.
    Credentials::system().delete_account(&service(server), &account.to_string()).map(drop)
}

/// The keychain service that holds keys for AI providers. They belong to the person, not to a server.
const PROVIDER_SERVICE: &str = "dev.rivet.Rivet writing help";
/// The keychain account of the Anthropic API key.
const ANTHROPIC_ACCOUNT: &str = "anthropic";

/// Keeps the person's Anthropic API key. The same warning applies as for [`keep_token`].
///
/// # Errors
///
/// When the system has no keychain, or the person refuses.
pub fn keep_anthropic_key(key: &Secret) -> Result<(), CredentialError> {
    Credentials::system().write_account(PROVIDER_SERVICE, ANTHROPIC_ACCOUNT, key.expose().as_bytes())
}

/// The Anthropic API key, if one was kept. The same warning applies as for [`keep_token`].
///
/// # Errors
///
/// When the system has no keychain, or the person refuses.
pub fn anthropic_key() -> Result<Option<Secret>, CredentialError> {
    let found = Credentials::system().read_account(PROVIDER_SERVICE, ANTHROPIC_ACCOUNT)?;
    Ok(found.and_then(|found| String::from_utf8(found.secret().to_vec()).ok()).map(Secret::new))
}

/// Forgets the Anthropic API key. The same warning applies as for [`keep_token`].
///
/// # Errors
///
/// When the system has no keychain, or the person refuses.
pub fn forget_anthropic_key() -> Result<(), CredentialError> {
    Credentials::system().delete_account(PROVIDER_SERVICE, ANTHROPIC_ACCOUNT).map(drop)
}

/// Keychain entry name for one workspace's local cache encryption key, stored beside the account's
/// session token under [`service`].
fn cache_key_account(account: AccountId, workspace: WorkspaceId) -> String {
    format!("cache:{account}:{workspace}")
}

/// Stores the random encryption key for one workspace's on-disk cache in the system keychain.
///
/// Never call this on the UI thread: accessing the keychain can wait for the person to unlock it.
///
/// # Errors
///
/// When the system has no keychain, or the person refuses.
pub fn keep_cache_key(server: &Url, account: AccountId, workspace: WorkspaceId, key: &CacheKey) -> Result<(), CredentialError> {
    Credentials::system().write_account(&service(server), &cache_key_account(account, workspace), key.encode().as_bytes())
}

/// Reads the encryption key for one workspace's on-disk cache from the system keychain.
///
/// Returns `Ok(None)` when no key is stored yet or the stored bytes cannot be decoded as a valid
/// 256-bit key. Never call this on the UI thread.
///
/// # Errors
///
/// When the system has no keychain, or the person refuses.
pub fn cache_key(server: &Url, account: AccountId, workspace: WorkspaceId) -> Result<Option<CacheKey>, CredentialError> {
    let found = Credentials::system().read_account(&service(server), &cache_key_account(account, workspace))?;
    Ok(found.and_then(|found| CacheKey::decode(found.secret())))
}

/// Deletes one workspace's cache encryption key from the system keychain.
///
/// Never call this on the UI thread.
///
/// # Errors
///
/// When the system has no keychain, or the person refuses.
pub fn forget_cache_key(server: &Url, account: AccountId, workspace: WorkspaceId) -> Result<(), CredentialError> {
    Credentials::system().delete_account(&service(server), &cache_key_account(account, workspace)).map(drop)
}

#[cfg(test)]
mod tests {
    //! Unit tests for reading and writing [`SavedState`] on disk.

    use super::*;

    /// Checks missing files, atomic save/load round-trips, and fallback on invalid JSON.
    #[test]
    fn what_is_saved_survives_a_round_trip_and_a_broken_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/state.json");
        assert_eq!(load(&path), SavedState::new());

        let state = SavedState { last_server: Some(Url::parse("https://chat.example.com").unwrap()), ..SavedState::new() };
        save(&path, &state).unwrap();
        assert_eq!(load(&path), state);

        fs::write(&path, "{ not json").unwrap();
        assert_eq!(load(&path), SavedState::new());
    }

    /// Checks that queued background saves write the newest state last and flush on drop.
    #[test]
    fn background_saver_writes_newest_state_last_and_flushes_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let saver = Saver::new(path.clone());

        for i in 1..=20 {
            let state =
                SavedState { last_server: Some(Url::parse(&format!("https://chat-{i}.example.com")).unwrap()), ..SavedState::new() };
            saver.save(state);
        }
        saver.flush();
        assert_eq!(load(&path).last_server.as_ref().map(Url::as_str), Some("https://chat-20.example.com/"));

        let final_state = SavedState { last_server: Some(Url::parse("https://final.example.com").unwrap()), ..SavedState::new() };
        saver.save(final_state);
        drop(saver);
        assert_eq!(load(&path).last_server.as_ref().map(Url::as_str), Some("https://final.example.com/"));
    }

    /// Checks that an unreadable draft inside an otherwise valid state file never blocks startup.
    #[test]
    fn unreadable_draft_does_not_block_loading_saved_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let account = AccountId::new();
        let workspace = rivet_core::WorkspaceId::new();
        let channel = rivet_core::ChannelId::new();
        let json = format!(
            r#"{{
                "version": 1,
                "last_server": "https://chat.example.com/",
                "servers": [{{
                    "url": "https://chat.example.com/",
                    "last_account": "{account}",
                    "accounts": [{{
                        "id": "{account}",
                        "email": "ada@example.com",
                        "name": "Ada",
                        "drafts": {{
                            "{workspace}": [
                                {{"bad": true}},
                                {{"channel": "{channel}", "text": "Still here"}}
                            ]
                        }}
                    }}]
                }}]
            }}"#
        );
        fs::write(&path, json).unwrap();
        let loaded = load(&path);
        assert_eq!(loaded.servers.len(), 1);
        let drafts = &loaded.servers[0].accounts[0].drafts[&workspace];
        assert_eq!(drafts.len(), 1);
        assert_eq!(drafts[0].text, "Still here");
    }

    /// Checks missing, saved, background-saved, older, newer, and damaged preferences files on disk.
    #[test]
    fn preferences_survive_a_round_trip_and_fall_back_when_unusable() {
        use crate::preferences::{Appearance, Density, ThemeId};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/preferences.json");
        assert_eq!(load_preferences(&path), Preferences::default());

        let prefs = Preferences {
            appearance: Appearance::Light,
            theme: ThemeId::Ocean,
            density: Density::Compact,
            text_size: 120,
            reduced_motion: Some(true),
            underline_links: true,
            ..Preferences::default()
        };
        let saver = Saver::new(path.clone());
        saver.save(prefs.clone());
        saver.flush();
        assert_eq!(load_preferences(&path), prefs);

        // Older, newer, and damaged files must never prevent startup.
        for bad in [r#"{"version": 0}"#, r#"{"version": 99}"#, "{ broken"] {
            fs::write(&path, bad).unwrap();
            assert_eq!(load_preferences(&path), Preferences::default(), "{bad}");
        }
    }
}
