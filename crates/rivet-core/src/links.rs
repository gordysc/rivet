//! External link previews, links to messages, and what a message link shows.
//!
//! A link to a message looks like this:
//!
//! ```text
//! rivet://workspaces/{workspace}/channels/{channel}/messages/{message}?seq={seq}&thread={root}
//! ```
//!
//! `seq` is the message's positive [`EventSeq`]. The app uses it to load the history around an
//! older message. `thread` is the root of the thread, when the message is a reply. Both are
//! optional.

use std::ops::Range;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::markup::{self, Inline};
use crate::message::Message;
use crate::{ChannelId, Empty, EventSeq, MemberId, MessageId, PreviewImageId, WorkspaceId, method};

/// Maximum number of external link previews attached to one message.
pub const MAX_PREVIEWS_PER_MESSAGE: usize = 3;

/// Maximum number of same-workspace message links expanded for one message.
pub const MAX_EXPANSIONS_PER_MESSAGE: usize = 3;

/// Maximum number of parent messages accepted in one [`Expand`] call.
pub const MAX_EXPAND_MESSAGES: usize = 50;

/// Maximum character length kept for a preview URL.
pub const MAX_URL_LEN: usize = 2_048;

/// Maximum character length kept for a preview's site name.
pub const MAX_SITE_NAME_LEN: usize = 100;

/// Maximum character length kept for a preview's title.
pub const MAX_TITLE_LEN: usize = 200;

/// Maximum character length kept for a preview's description.
pub const MAX_DESCRIPTION_LEN: usize = 500;

/// Metadata fetched from an external web page for one link in a message.
///
/// Every text field is decoded from HTML entities, stripped of control characters, and stored as
/// plain text clamped to its length limit. Images are always served from the Rivet server, never
/// directly from third-party hosts.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkPreview {
    /// The link address as written in the message, clamped to [`MAX_URL_LEN`].
    pub url: String,
    /// Site name from Open Graph metadata, clamped to [`MAX_SITE_NAME_LEN`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_name: Option<String>,
    /// Page title from Open Graph, Twitter Card, or `<title>`, clamped to [`MAX_TITLE_LEN`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Page summary from Open Graph, Twitter Card, or `<meta name="description">`, clamped to
    /// [`MAX_DESCRIPTION_LEN`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Server-relative path to the stored preview image (such as `/links/images/{id}`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Width of the stored preview image in pixels, when [`image`](Self::image) is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_width: Option<i32>,
    /// Height of the stored preview image in pixels, when [`image`](Self::image) is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_height: Option<i32>,
}

/// Server-relative HTTP path that serves a stored preview image with channel access checks.
#[must_use]
pub fn preview_image_path(id: PreviewImageId) -> String {
    format!("/links/images/{id}")
}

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

/// Finds the unique message links in a message's [`markup`], in order, each as it is written.
///
/// Links inside code don't count.
#[must_use]
pub fn message_links(text: &str) -> Vec<(String, MessageLink)> {
    let blocks = markup::parse(text);
    let mut found: Vec<(String, MessageLink)> = Vec::new();
    for inline in blocks.iter().flat_map(markup::inlines) {
        if let Inline::Text { text, style } = inline
            && !style.code
        {
            for (range, link) in find_in_text(text) {
                let url = &text[range];
                if !found.iter().any(|(seen, _)| seen == url) {
                    found.push((url.to_owned(), link));
                }
            }
        }
    }
    found
}

/// A same-workspace message link expanded on read for a reader who may read the target message now.
///
/// Never stored in the database or event log: the server resolves these per reader and silently
/// omits any linked message the caller cannot access.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageExpansion {
    /// The message whose text contains the link.
    pub source: MessageId,
    /// The link URL as written in [`source`](Self::source).
    pub url: String,
    /// ID of the linked message.
    pub message: MessageId,
    /// Channel holding the linked message.
    pub channel: ChannelId,
    /// Name of the channel holding the linked message (empty for direct messages).
    #[serde(default)]
    pub channel_name: String,
    /// Member who posted the linked message.
    pub author: MemberId,
    /// When the linked message was posted.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// Text of the linked message, in [`markup`].
    pub text: String,
}

/// Removes one link preview (or every preview) from a message and prevents it from returning on edit.
///
/// May be called by the message's author or a workspace admin/owner.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemovePreview {
    /// Message whose preview should be removed.
    pub message: MessageId,
    /// Specific link URL to remove and dismiss, or `None` to remove and dismiss all previews on
    /// this message.
    #[serde(default)]
    pub url: Option<String>,
}
method!(RemovePreview, "links.remove" => Empty);

/// Expands links to messages in the same workspace found in the requested messages, checking the
/// caller's read access now.
///
/// Links to messages the caller may not read, deleted messages, and links to other workspaces are
/// omitted silently with no hint that they exist.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Expand {
    /// Parent message IDs whose same-workspace links should be expanded, up to
    /// [`MAX_EXPAND_MESSAGES`].
    pub messages: Vec<MessageId>,
}
method!(Expand, "links.expand" => ExpandOutput);

/// Readable same-workspace message expansions returned by [`Expand`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpandOutput {
    /// Expanded messages the caller may read now, ordered by source message and link appearance.
    pub expansions: Vec<MessageExpansion>,
}

/// Unit tests for the format of message links and for finding them in text.
#[cfg(test)]
mod tests {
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

    /// Links in a message count once, with their `&` unescaped, and not inside code.
    #[test]
    fn message_links_skip_code_and_repeats() {
        let link = |seq| MessageLink {
            workspace: WorkspaceId::new(),
            channel: ChannelId::new(),
            message: MessageId::new(),
            thread: Some(MessageId::new()),
            seq: Some(EventSeq(seq)),
        };
        let (first, second, hidden) = (link(1), link(2), link(3));
        let written = |link: MessageLink| markup::escape(&link.to_url_string());
        let text = format!("See {0} and *{1}*, then {0} again. `{2}`\n```\n{2}\n```", written(first), written(second), written(hidden));
        assert_eq!(message_links(&text), [(first.to_url_string(), first), (second.to_url_string(), second)]);
    }
}
