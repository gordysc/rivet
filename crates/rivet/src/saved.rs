//! What's kept between runs: who's signed in and where they left off, in a file, and their tokens,
//! in the system's keychain.

use std::path::{Path, PathBuf};
use std::{env, fs, io};

use rivet_client::session::SavedState;
use rivet_core::AccountId;
use rivet_core::account::Secret;
use rune::credentials::{CredentialError, Credentials};
use url::Url;

/// `$XDG_CONFIG_HOME/rivet`, `~/Library/Application Support/Rivet` or `%APPDATA%\Rivet`. `None`
/// when the system doesn't say where home is.
#[must_use]
pub fn folder() -> Option<PathBuf> {
    let var = |name: &str| env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    // `cfg!` evaluates at compile time so all three OS branches still type-check on Linux CI.
    if cfg!(target_os = "windows") {
        var("APPDATA").map(|d| d.join("Rivet"))
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|d| d.join("Library/Application Support/Rivet"))
    } else {
        var("XDG_CONFIG_HOME").or_else(|| var("HOME").map(|d| d.join(".config"))).map(|d| d.join("rivet"))
    }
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
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let temporary = path.with_extension("json.tmp");
    // `?` converts `serde_json::Error` into `io::Error` via its `From` implementation.
    fs::write(&temporary, serde_json::to_vec_pretty(state)?)?;
    fs::rename(&temporary, path)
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
    Credentials::system().write_account(&service(server), &account.to_string(), token.expose().as_bytes())
}

/// An account's token, if one was kept. The same warning applies as for [`keep_token`].
///
/// # Errors
///
/// When the system has no keychain, or the person refuses.
pub fn token(server: &Url, account: AccountId) -> Result<Option<Secret>, CredentialError> {
    let found = Credentials::system().read_account(&service(server), &account.to_string())?;
    Ok(found.and_then(|found| String::from_utf8(found.secret().to_vec()).ok()).map(Secret::new))
}

/// Forgets an account's token. The same warning applies as for [`keep_token`].
///
/// # Errors
///
/// When the system has no keychain, or the person refuses.
pub fn forget_token(server: &Url, account: AccountId) -> Result<(), CredentialError> {
    // `.map(drop)` discards the returned inner value to produce `Result<(), CredentialError>`.
    Credentials::system().delete_account(&service(server), &account.to_string()).map(drop)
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
}
