//! Plain data the app saves between runs.
//!
//! Tokens never go here: the app keeps them in the system keyring, keyed by server and
//! [`AccountId`]. Reading and writing this state to disk is the app's job.

use std::collections::BTreeMap;

use rivet_core::{AccountId, ChannelId, MessageId, WorkspaceId};
use serde::{Deserialize, Deserializer, Serialize};
use url::Url;

/// The current format version of [`SavedState`].
pub const VERSION: u32 = 1;
/// The most recent search queries kept locally per workspace.
pub const MAX_RECENT_SEARCHES: usize = 10;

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

/// One unsent message draft kept between runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDraft {
    /// The channel this draft belongs to.
    pub channel: ChannelId,
    /// The message that began the thread, when this draft is a thread reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<MessageId>,
    /// What was written, in [`rivet_core::markup`] form.
    pub text: String,
}

/// Maximum recently used emoji short names remembered per account.
pub const MAX_RECENT_EMOJI: usize = 32;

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
    /// Unsent channel and thread drafts in each workspace.
    ///
    /// Unreadable or malformed draft entries are skipped so a bad draft never stops the app from
    /// starting.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty", deserialize_with = "deserialize_drafts")]
    pub drafts: BTreeMap<WorkspaceId, Vec<SavedDraft>>,
    /// Recent search queries kept locally per workspace, newest first. Never sent to the server.
    ///
    /// Unreadable or malformed entries are skipped so a bad entry never stops the app from
    /// starting.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty", deserialize_with = "deserialize_recent_searches")]
    pub recent_searches: BTreeMap<WorkspaceId, Vec<String>>,
    /// Recently used emoji short names (newest first), kept per account across workspaces.
    ///
    /// Malformed or overlong entries are skipped so a damaged file never stops startup.
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "deserialize_recent_emoji")]
    pub recent_emoji: Vec<String>,
}

/// Reads saved recent searches leniently, skipping malformed workspace keys or entries.
fn deserialize_recent_searches<'de, D>(deserializer: D) -> Result<BTreeMap<WorkspaceId, Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    let Ok(value) = serde_json::Value::deserialize(deserializer) else {
        return Ok(BTreeMap::new());
    };
    let Some(map) = value.as_object() else {
        return Ok(BTreeMap::new());
    };
    let mut out = BTreeMap::new();
    for (workspace_key, entries) in map {
        let Ok(workspace) = workspace_key.parse::<WorkspaceId>() else { continue };
        let Some(items) = entries.as_array() else { continue };
        let mut kept: Vec<String> = Vec::new();
        for item in items {
            let Some(raw) = item.as_str() else { continue };
            let trimmed = raw.trim();
            if trimmed.is_empty() || kept.iter().any(|existing| existing.eq_ignore_ascii_case(trimmed)) {
                continue;
            }
            kept.push(trimmed.to_owned());
            if kept.len() >= MAX_RECENT_SEARCHES {
                break;
            }
        }
        if !kept.is_empty() {
            out.insert(workspace, kept);
        }
    }
    Ok(out)
}

/// Reads saved recent emoji short names leniently, deduplicating and capping to
/// [`MAX_RECENT_EMOJI`] so malformed data never blocks startup.
fn deserialize_recent_emoji<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let Ok(value) = serde_json::Value::deserialize(deserializer) else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(items.len().min(MAX_RECENT_EMOJI));
    for item in items {
        if out.len() >= MAX_RECENT_EMOJI {
            break;
        }
        let Some(raw) = item.as_str() else { continue };
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > 140 || out.iter().any(|existing| existing == trimmed) {
            continue;
        }
        out.push(trimmed.to_owned());
    }
    Ok(out)
}

/// Reads saved drafts leniently, skipping any malformed workspace key or draft entry.
///
/// Never returns an error for bad draft shapes, so a corrupted draft cannot break startup or discard
/// the rest of [`SavedState`].
fn deserialize_drafts<'de, D>(deserializer: D) -> Result<BTreeMap<WorkspaceId, Vec<SavedDraft>>, D::Error>
where
    D: Deserializer<'de>,
{
    // Read into a dynamic JSON value first so a malformed entry only skips itself instead of failing
    // the outer `SavedAccount` deserialization.
    let Ok(value) = serde_json::Value::deserialize(deserializer) else {
        return Ok(BTreeMap::new());
    };
    let Some(map) = value.as_object() else {
        return Ok(BTreeMap::new());
    };
    let mut out = BTreeMap::new();
    for (workspace_key, entries) in map {
        let Ok(workspace) = workspace_key.parse::<WorkspaceId>() else { continue };
        let Some(items) = entries.as_array() else { continue };
        let mut drafts = Vec::new();
        for item in items {
            let Ok(draft) = serde_json::from_value::<SavedDraft>(item.clone()) else { continue };
            if !draft.text.trim().is_empty() {
                drafts.push(draft);
            }
        }
        if !drafts.is_empty() {
            out.insert(workspace, drafts);
        }
    }
    Ok(out)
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
        let thread = MessageId::new();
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
                    drafts: BTreeMap::from([(
                        workspace,
                        vec![
                            SavedDraft { channel, thread: None, text: "Channel draft".into() },
                            SavedDraft { channel, thread: Some(thread), text: "Thread draft".into() },
                        ],
                    )]),
                    recent_searches: BTreeMap::from([(workspace, vec!["thermal results".into(), "from:me has:link".into()])]),
                    recent_emoji: vec!["tada".into(), "party_parrot".into()],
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

    /// Verifies that malformed or unreadable drafts are skipped without losing valid drafts or
    /// breaking [`SavedState`] loading.
    #[test]
    fn broken_drafts_are_skipped_without_failing_load() {
        let workspace = WorkspaceId::new();
        let channel = ChannelId::new();
        let account = AccountId::new();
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
                            "not-a-workspace-id": [{{"channel": "{channel}", "text": "skip"}}],
                            "{workspace}": [
                                {{"channel": "bad-id", "text": "skip"}},
                                {{"channel": "{channel}", "text": 42}},
                                {{"channel": "{channel}", "text": "   "}},
                                {{"channel": "{channel}", "text": "Kept draft"}}
                            ]
                        }}
                    }}]
                }}]
            }}"#
        );
        let decoded: SavedState = serde_json::from_str(&json).unwrap();
        let kept = &decoded.servers[0].accounts[0].drafts;
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[&workspace], vec![SavedDraft { channel, thread: None, text: "Kept draft".into() }]);

        // A drafts field with a completely wrong JSON type still loads the account cleanly.
        let wrong_type = format!(
            r#"{{
                "version": 1,
                "servers": [{{
                    "url": "https://chat.example.com/",
                    "accounts": [{{
                        "id": "{account}",
                        "email": "ada@example.com",
                        "name": "Ada",
                        "drafts": "corrupt"
                    }}]
                }}]
            }}"#
        );
        let decoded: SavedState = serde_json::from_str(&wrong_type).unwrap();
        assert!(decoded.servers[0].accounts[0].drafts.is_empty());
    }

    /// Verifies malformed recent search entries are skipped, blank or duplicate queries dropped,
    /// and valid entries capped at [`MAX_RECENT_SEARCHES`].
    #[test]
    fn broken_recent_searches_are_skipped_without_failing_load() {
        let workspace = WorkspaceId::new();
        let account = AccountId::new();
        let json = format!(
            r#"{{
                "version": 1,
                "servers": [{{
                    "url": "https://chat.example.com/",
                    "accounts": [{{
                        "id": "{account}",
                        "email": "ada@example.com",
                        "name": "Ada",
                        "recent_searches": {{
                            "bad-workspace": ["ignored"],
                            "{workspace}": [42, "   ", "deploy", "DEPLOY", "from:me has:file"]
                        }}
                    }}]
                }}]
            }}"#
        );
        let decoded: SavedState = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.servers[0].accounts[0].recent_searches[&workspace], vec!["deploy", "from:me has:file"]);
    }
}
