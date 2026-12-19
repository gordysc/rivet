//! Plain data the app saves between runs.
//!
//! Tokens never go here: the app keeps them in the system keyring, keyed by server and
//! [`AccountId`]. Reading and writing this state to disk is the app's job.

use std::collections::BTreeMap;

use rivet_core::{AccountId, ChannelId, WorkspaceId};
use serde::{Deserialize, Serialize};
use url::Url;

/// The current format version of [`SavedState`].
pub const VERSION: u32 = 1;

/// Plain data the app saves between runs, without tokens.
///
/// Missing optional fields default to empty values when reading older JSON files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedState {
    /// Format version. Currently [`VERSION`].
    pub version: u32,
    /// Servers the person has signed in to.
    #[serde(default)]
    pub servers: Vec<SavedServer>,
    /// The server that was open last.
    #[serde(default)]
    pub last_server: Option<Url>,
}

impl Default for SavedState {
    fn default() -> Self {
        Self::new()
    }
}

impl SavedState {
    /// An empty saved state at the current [`VERSION`].
    #[must_use]
    pub fn new() -> Self {
        Self { version: VERSION, servers: Vec::new(), last_server: None }
    }
}

/// One server and the accounts signed in to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedServer {
    /// The server's base address.
    pub url: Url,
    /// Accounts on this server. Their tokens live in the keyring, not here.
    #[serde(default)]
    pub accounts: Vec<SavedAccount>,
    /// The account that was open last on this server.
    #[serde(default)]
    pub last_account: Option<AccountId>,
}

/// One account on a server, and where the person left off.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedAccount {
    /// The account's ID, used to look up its token in the keyring.
    pub id: AccountId,
    /// The account's email address, shown before reconnecting.
    pub email: String,
    /// The person's full name, shown before reconnecting.
    pub name: String,
    /// The workspace that was open last.
    #[serde(default)]
    pub last_workspace: Option<WorkspaceId>,
    /// The channel that was open last in each workspace.
    #[serde(default)]
    pub last_channels: BTreeMap<WorkspaceId, ChannelId>,
}

#[cfg(test)]
mod tests {
    //! Unit tests for serializing [`SavedState`].

    use super::*;

    /// Verifies that [`SavedState`] survives a JSON encode and decode unchanged.
    #[test]
    fn saved_state_round_trips_as_json() {
        let workspace = WorkspaceId::new();
        let channel = ChannelId::new();
        let account = AccountId::new();
        let url = Url::parse("https://chat.example.com").unwrap();
        let state = SavedState {
            version: VERSION,
            servers: vec![SavedServer {
                url: url.clone(),
                accounts: vec![SavedAccount {
                    id: account,
                    email: "ada@example.com".into(),
                    name: "Ada Lovelace".into(),
                    last_workspace: Some(workspace),
                    last_channels: BTreeMap::from([(workspace, channel)]),
                }],
                last_account: Some(account),
            }],
            last_server: Some(url),
        };
        let json = serde_json::to_string(&state).unwrap();
        let decoded: SavedState = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, state);
        assert_eq!(decoded.version, VERSION);
    }
}
