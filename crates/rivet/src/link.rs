//! Internal `rivet://` links that point to a specific message.
//!
//! Format:
//!
//! ```text
//! rivet://workspaces/{workspace_id}/channels/{channel_id}/messages/{message_id}?seq={seq}
//! rivet://workspaces/{workspace_id}/channels/{channel_id}/messages/{message_id}?seq={seq}&thread={root_id}
//! ```
//!
//! - `workspace_id`, `channel_id`, and `message_id` are UUIDs matching [`WorkspaceId`],
//!   [`ChannelId`], and [`MessageId`].
//! - `seq` is the message's positive [`EventSeq`] in the workspace log. The app uses it with
//!   [`Anchor::Around`](rivet_core::message::Anchor::Around) to load history around an older
//!   message. A link without `seq` still parses and opens the channel or thread.
//! - `thread` is the root [`MessageId`] when the linked message is a reply inside a thread.
//!
//! Registering the `rivet://` scheme with the operating system belongs to issue #41. This module
//! defines only the link format, its parser, and detection inside message text.

use std::ops::Range;

use rivet_core::message::Message;
use rivet_core::{ChannelId, EventSeq, MessageId, WorkspaceId};
use url::Url;

/// URI scheme for internal Rivet links.
pub const SCHEME: &str = "rivet";

/// Prefix that starts every `rivet://` link in message text.
const PREFIX: &str = "rivet://";

/// A parsed `rivet://` link pointing to one message in a workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MessageLink {
    /// Workspace that owns the message.
    pub workspace: WorkspaceId,
    /// Channel that holds the message.
    pub channel: ChannelId,
    /// Target message to scroll to and highlight.
    pub message: MessageId,
    /// Thread root message when the target is a reply inside a thread.
    pub thread: Option<MessageId>,
    /// Workspace event position of the target message, used with `Anchor::Around`.
    pub seq: Option<EventSeq>,
}

impl MessageLink {
    /// Builds a [`MessageLink`] from an open workspace ID and a [`Message`].
    #[must_use]
    pub fn for_message(workspace: WorkspaceId, message: &Message) -> Self {
        Self {
            workspace,
            channel: message.channel,
            message: message.id,
            thread: message.thread,
            seq: (message.seq.0 > 0).then_some(message.seq),
        }
    }

    /// Formats this link as a canonical `rivet://` URL string.
    #[must_use]
    pub fn to_url_string(self) -> String {
        let mut out = format!("{SCHEME}://workspaces/{}/channels/{}/messages/{}", self.workspace, self.channel, self.message);
        let mut sep = '?';
        if let Some(seq) = self.seq {
            out.push_str(&format!("{sep}seq={seq}"));
            sep = '&';
        }
        if let Some(thread) = self.thread {
            out.push_str(&format!("{sep}thread={thread}"));
        }
        out
    }

    /// Parses a `rivet://` message link, returning `None` if the scheme, path, or IDs are invalid.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let url = Url::parse(raw.trim()).ok()?;
        if url.scheme() != SCHEME || url.host_str() != Some("workspaces") {
            return None;
        }
        let mut segments = url.path_segments()?;
        let workspace: WorkspaceId = segments.next()?.parse().ok()?;
        if segments.next()? != "channels" {
            return None;
        }
        let channel: ChannelId = segments.next()?.parse().ok()?;
        if segments.next()? != "messages" {
            return None;
        }
        let message: MessageId = segments.next()?.parse().ok()?;
        // Reject trailing extra path segments so malformed URLs do not match silently.
        if segments.next().is_some() {
            return None;
        }

        let mut seq = None;
        let mut thread = None;
        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "seq" => {
                    let parsed: i64 = value.parse().ok()?;
                    if parsed <= 0 {
                        return None;
                    }
                    seq = Some(EventSeq(parsed));
                }
                "thread" => {
                    thread = Some(value.parse().ok()?);
                }
                _ => {}
            }
        }
        Some(Self { workspace, channel, message, thread, seq })
    }
}

/// Finds every valid bare `rivet://` message link inside plain message `text`.
///
/// Returns each match as `(byte_range, parsed_link)` in ascending order. Trailing sentence
/// punctuation such as `.`, `,`, `)`, or `?` is trimmed before parsing so links work inside
/// prose sentences.
#[must_use]
pub fn find_in_text(text: &str) -> Vec<(Range<usize>, MessageLink)> {
    let mut matches = Vec::new();
    let mut cursor = 0;
    while let Some(offset) = text[cursor..].find(PREFIX) {
        let start = cursor + offset;
        let before = text[..start].chars().next_back();
        if before.is_some_and(char::is_alphanumeric) {
            cursor = start + PREFIX.len();
            continue;
        }
        let rest = &text[start..];
        let mut end = rest.find(|c: char| c.is_whitespace() || "<>\"'".contains(c)).unwrap_or(rest.len());
        // Strip trailing prose punctuation that is never part of a UUID or numeric query value.
        while end > PREFIX.len() && matches!(rest.as_bytes()[end - 1], b'.' | b',' | b';' | b':' | b'!' | b'?' | b')' | b']') {
            end -= 1;
        }
        let candidate = &rest[..end];
        if let Some(parsed) = MessageLink::parse(candidate) {
            matches.push((start..start + end, parsed));
            cursor = start + end;
        } else {
            cursor = start + PREFIX.len();
        }
    }
    matches
}

#[cfg(test)]
mod tests {
    //! Unit tests for `rivet://` message link formatting, parsing, and text scanning.

    use super::*;

    /// Checks that top-level and thread-reply links round-trip through formatting and parsing.
    #[test]
    fn message_links_round_trip_for_channel_and_thread_messages() {
        let ws = WorkspaceId::new();
        let ch = ChannelId::new();
        let msg = MessageId::new();
        let root = MessageId::new();

        let channel_link = MessageLink { workspace: ws, channel: ch, message: msg, thread: None, seq: Some(EventSeq(42)) };
        let url = channel_link.to_url_string();
        assert!(url.starts_with("rivet://workspaces/"));
        assert_eq!(MessageLink::parse(&url), Some(channel_link));

        let reply_link = MessageLink { workspace: ws, channel: ch, message: msg, thread: Some(root), seq: Some(EventSeq(99)) };
        let reply_url = reply_link.to_url_string();
        assert_eq!(MessageLink::parse(&reply_url), Some(reply_link));

        // Optional `seq` still parses cleanly.
        let no_seq = format!("rivet://workspaces/{ws}/channels/{ch}/messages/{msg}");
        assert_eq!(MessageLink::parse(&no_seq), Some(MessageLink { workspace: ws, channel: ch, message: msg, thread: None, seq: None }));
    }

    /// Checks that malformed schemes, hosts, paths, UUIDs, and non-positive sequence numbers are rejected.
    #[test]
    fn malformed_links_are_rejected() {
        let ws = WorkspaceId::new();
        let ch = ChannelId::new();
        let msg = MessageId::new();
        for bad in [
            "https://workspaces/1/channels/2/messages/3",
            "rivet://other/1/channels/2/messages/3",
            &format!("rivet://workspaces/{ws}/channels/{ch}/messages/not-a-uuid"),
            &format!("rivet://workspaces/{ws}/channels/{ch}/messages/{msg}/extra"),
            &format!("rivet://workspaces/{ws}/channels/{ch}/messages/{msg}?seq=0"),
            &format!("rivet://workspaces/{ws}/channels/{ch}/messages/{msg}?seq=-5"),
            &format!("rivet://workspaces/{ws}/channels/{ch}/messages/{msg}?thread=bad"),
        ] {
            assert_eq!(MessageLink::parse(bad), None, "{bad} should not parse");
        }
    }

    /// Checks that prose scanning extracts links cleanly without absorbing surrounding punctuation.
    #[test]
    fn find_in_text_extracts_links_from_prose() {
        let link = MessageLink {
            workspace: WorkspaceId::new(),
            channel: ChannelId::new(),
            message: MessageId::new(),
            thread: Some(MessageId::new()),
            seq: Some(EventSeq(123)),
        };
        let url = link.to_url_string();
        let sentence = format!("Check this note ({url}). Also ignore rivet://bad/link here.");
        let found = find_in_text(&sentence);
        assert_eq!(found.len(), 1);
        assert_eq!(&sentence[found[0].0.clone()], url);
        assert_eq!(found[0].1, link);
    }
}
