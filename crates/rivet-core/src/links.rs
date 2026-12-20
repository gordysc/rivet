//! External link previews, internal `rivet://` links, and what a message link shows.
//!
//! Supported `rivet://` links navigate within a workspace the person is already signed in to:
//!
//! ```text
//! rivet://workspaces/{workspace}
//! rivet://workspaces/{workspace}/channels/{channel}
//! rivet://workspaces/{workspace}/channels/{channel}/messages/{message}?seq={seq}&thread={root}
//! rivet://workspaces/{workspace}/channels/{channel}/threads/{root}?seq={seq}
//! rivet://workspaces/{workspace}/members/{member}
//! ```
//!
//! `seq` is a positive [`EventSeq`]. The app uses it to load history around an older message or
//! thread root. `thread` is the root of the thread when the target message is a reply. Both query
//! parameters are optional.
//!
//! Single sign-on callbacks intentionally do not use `rivet://`; see [`crate::sso`] for why the
//! desktop app uses an RFC 8252 loopback redirect instead.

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

/// Longest raw `rivet://` link accepted by [`RivetLink::parse`], in bytes.
///
/// A full message link with `seq` and `thread` is around 210 bytes; 512 bytes leaves room for
/// valid links while refusing oversized inputs before URL parsing.
pub const MAX_RIVET_LINK_LEN: usize = 512;

/// Prefix that starts every `rivet://` link in message text.
const PREFIX: &str = "rivet://";

/// A strictly validated `rivet://` navigation link.
///
/// Links come from untrusted sources such as browsers and external apps, so every variant names
/// only a read-only navigation target inside a workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RivetLink {
    /// Opens a workspace that the person is already signed in to.
    Workspace {
        /// Target workspace ID.
        workspace: WorkspaceId,
    },
    /// Opens a channel or direct message inside a workspace.
    Channel {
        /// Workspace that owns the channel.
        workspace: WorkspaceId,
        /// Target channel ID.
        channel: ChannelId,
    },
    /// Opens a channel (and thread if set), scrolling to and highlighting one message.
    Message(MessageLink),
    /// Opens a thread pane rooted at `root` inside `channel`.
    Thread {
        /// Workspace that owns the channel.
        workspace: WorkspaceId,
        /// Channel that holds the thread.
        channel: ChannelId,
        /// Root message ID of the thread.
        root: MessageId,
        /// Optional event sequence number of `root`, used to load history around it.
        seq: Option<EventSeq>,
    },
    /// Opens a member's profile pane inside a workspace.
    Member {
        /// Workspace that the member belongs to.
        workspace: WorkspaceId,
        /// Target member ID.
        member: MemberId,
    },
}

impl RivetLink {
    /// Returns the workspace targeted by this link.
    #[must_use]
    pub const fn workspace(self) -> WorkspaceId {
        match self {
            Self::Workspace { workspace }
            | Self::Channel { workspace, .. }
            | Self::Thread { workspace, .. }
            | Self::Member { workspace, .. } => workspace,
            Self::Message(link) => link.workspace,
        }
    }

    /// Formats this link as a canonical `rivet://` URL string that [`Self::parse`] accepts.
    #[must_use]
    pub fn to_url_string(self) -> String {
        match self {
            Self::Workspace { workspace } => format!("{SCHEME}://workspaces/{workspace}"),
            Self::Channel { workspace, channel } => format!("{SCHEME}://workspaces/{workspace}/channels/{channel}"),
            Self::Message(link) => link.to_url_string(),
            Self::Thread { workspace, channel, root, seq } => {
                let mut out = format!("{SCHEME}://workspaces/{workspace}/channels/{channel}/threads/{root}");
                if let Some(seq) = seq {
                    out.push_str(&format!("?seq={seq}"));
                }
                out
            }
            Self::Member { workspace, member } => format!("{SCHEME}://workspaces/{workspace}/members/{member}"),
        }
    }

    /// Strictly parses a `rivet://` link, returning `None` for any malformed or hostile input.
    ///
    /// Enforces [`MAX_RIVET_LINK_LEN`], rejects control characters, whitespace, non-ASCII bytes,
    /// backslashes, percent-encoding, userinfo, ports, fragments, trailing slashes, dot segments,
    /// non-canonical UUIDs, duplicate query keys, unknown query keys, and non-positive `seq`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.is_empty() || raw.len() > MAX_RIVET_LINK_LEN || !raw.is_ascii() {
            return None;
        }
        // Reject whitespace, control bytes, percent-encoding, backslashes, userinfo, and fragments
        // before `Url::parse` can normalize or decode them.
        if raw.bytes().any(|b| b <= 0x20 || b >= 0x7f || matches!(b, b'%' | b'\\' | b'@' | b'#')) {
            return None;
        }
        // Require the `rivet://` scheme prefix (case-insensitive per RFC 3986).
        let after_scheme = raw.get(..PREFIX.len()).filter(|p| p.eq_ignore_ascii_case(PREFIX)).map(|_| &raw[PREFIX.len()..])?;
        let (authority_and_path, raw_query) = match after_scheme.split_once('?') {
            Some((head, query)) => {
                // Reject empty `?` or nested `?` characters in the query string.
                if query.is_empty() || query.contains('?') {
                    return None;
                }
                (head, Some(query))
            }
            None => (after_scheme, None),
        };
        let (host, raw_path) = authority_and_path.split_once('/')?;
        // Only the exact `workspaces` authority is valid; reject ports, empty hosts, and SSO/auth paths.
        if !host.eq_ignore_ascii_case("workspaces") || raw_path.is_empty() || raw_path.ends_with('/') {
            return None;
        }

        // Verify the URL also parses cleanly with `url::Url` with no port, credentials, or fragment.
        let url = Url::parse(raw).ok()?;
        if url.scheme() != SCHEME
            || url.host_str() != Some("workspaces")
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return None;
        }

        let segments: Vec<&str> = raw_path.split('/').collect();
        // Every segment must be non-empty and never a dot segment.
        if segments.iter().any(|seg| seg.is_empty() || matches!(*seg, "." | "..")) {
            return None;
        }

        match segments.as_slice() {
            [ws] => {
                if raw_query.is_some() {
                    return None;
                }
                let workspace = parse_strict_id::<WorkspaceId>(ws)?;
                Some(Self::Workspace { workspace })
            }
            [ws, "channels", ch] => {
                if raw_query.is_some() {
                    return None;
                }
                let workspace = parse_strict_id::<WorkspaceId>(ws)?;
                let channel = parse_strict_id::<ChannelId>(ch)?;
                Some(Self::Channel { workspace, channel })
            }
            [ws, "channels", ch, "messages", msg] => {
                let workspace = parse_strict_id::<WorkspaceId>(ws)?;
                let channel = parse_strict_id::<ChannelId>(ch)?;
                let message = parse_strict_id::<MessageId>(msg)?;
                let (seq, thread) = parse_message_query(raw_query, true)?;
                Some(Self::Message(MessageLink { workspace, channel, message, thread, seq }))
            }
            [ws, "channels", ch, "threads", root] => {
                let workspace = parse_strict_id::<WorkspaceId>(ws)?;
                let channel = parse_strict_id::<ChannelId>(ch)?;
                let root = parse_strict_id::<MessageId>(root)?;
                let (seq, _) = parse_message_query(raw_query, false)?;
                Some(Self::Thread { workspace, channel, root, seq })
            }
            [ws, "members", member] => {
                if raw_query.is_some() {
                    return None;
                }
                let workspace = parse_strict_id::<WorkspaceId>(ws)?;
                let member = parse_strict_id::<MemberId>(member)?;
                Some(Self::Member { workspace, member })
            }
            _ => None,
        }
    }
}

/// Parses a canonical 36-character hyphenated UUID into a typed ID (`WorkspaceId`, `ChannelId`,
/// `MessageId`, or `MemberId`).
///
/// Rejects non-canonical UUID encodings such as braces, URNs, and unhyphenated 32-char hex.
fn parse_strict_id<T: std::str::FromStr>(raw: &str) -> Option<T> {
    let bytes = raw.as_bytes();
    if bytes.len() != 36 {
        return None;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        let is_dash_pos = matches!(idx, 8 | 13 | 18 | 23);
        if is_dash_pos {
            if b != b'-' {
                return None;
            }
        } else if !b.is_ascii_hexdigit() {
            return None;
        }
    }
    raw.parse().ok()
}

/// Strictly parses optional `seq` (and, when `allow_thread` is `true`, `thread`) query parameters.
///
/// Rejects empty pairs, unknown keys, duplicate keys, non-positive `seq`, leading zeros or `+`,
/// and non-canonical thread UUIDs.
fn parse_message_query(raw_query: Option<&str>, allow_thread: bool) -> Option<(Option<EventSeq>, Option<MessageId>)> {
    let Some(query) = raw_query else {
        return Some((None, None));
    };
    let mut seq = None;
    let mut thread = None;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=')?;
        if value.is_empty() {
            return None;
        }
        match key {
            "seq" => {
                if seq.is_some() || value.starts_with('0') || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let parsed: i64 = value.parse().ok()?;
                if parsed <= 0 {
                    return None;
                }
                seq = Some(EventSeq(parsed));
            }
            "thread" if allow_thread => {
                if thread.is_some() {
                    return None;
                }
                thread = Some(parse_strict_id::<MessageId>(value)?);
            }
            _ => return None,
        }
    }
    Some((seq, thread))
}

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

    /// Parses a `rivet://` message link using the canonical strict [`RivetLink::parse`] rules.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match RivetLink::parse(raw.trim()) {
            Some(RivetLink::Message(link)) => Some(link),
            _ => None,
        }
    }
}

/// Finds every valid bare `rivet://` link (workspace, channel, message, thread, or member) inside
/// plain message `text`.
///
/// Returns each match as `(byte_range, parsed_link)` in ascending order. Trailing sentence
/// punctuation such as `.`, `,`, `)`, or `?` is trimmed before parsing so links work inside
/// prose sentences.
#[must_use]
pub fn find_links_in_text(text: &str) -> Vec<(Range<usize>, RivetLink)> {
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
        if let Some(parsed) = RivetLink::parse(candidate) {
            matches.push((start..start + end, parsed));
            cursor = start + end;
        } else {
            cursor = start + PREFIX.len();
        }
    }
    matches
}

/// Finds every valid bare `rivet://` message link inside plain message `text`.
///
/// Returns each match as `(byte_range, parsed_link)` in ascending order. Trailing sentence
/// punctuation such as `.`, `,`, `)`, or `?` is trimmed before parsing so links work inside
/// prose sentences.
#[must_use]
pub fn find_in_text(text: &str) -> Vec<(Range<usize>, MessageLink)> {
    find_links_in_text(text)
        .into_iter()
        .filter_map(|(range, link)| match link {
            RivetLink::Message(message) => Some((range, message)),
            _ => None,
        })
        .collect()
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

    /// Checks that all five `RivetLink` kinds format and parse cleanly.
    #[test]
    fn all_rivet_link_kinds_round_trip() {
        let ws = WorkspaceId::new();
        let ch = ChannelId::new();
        let msg = MessageId::new();
        let root = MessageId::new();
        let member = MemberId::new();

        let links = [
            RivetLink::Workspace { workspace: ws },
            RivetLink::Channel { workspace: ws, channel: ch },
            RivetLink::Message(MessageLink { workspace: ws, channel: ch, message: msg, thread: None, seq: None }),
            RivetLink::Message(MessageLink { workspace: ws, channel: ch, message: msg, thread: Some(root), seq: Some(EventSeq(77)) }),
            RivetLink::Thread { workspace: ws, channel: ch, root, seq: None },
            RivetLink::Thread { workspace: ws, channel: ch, root, seq: Some(EventSeq(12)) },
            RivetLink::Member { workspace: ws, member },
        ];
        for link in links {
            let formatted = link.to_url_string();
            assert_eq!(RivetLink::parse(&formatted), Some(link), "{formatted}");
            assert_eq!(link.workspace(), ws);
        }
    }

    /// Checks that hostile, oversized, obfuscated, or action-like links are strictly refused.
    #[test]
    fn hostile_and_malformed_rivet_links_are_rejected() {
        let ws = WorkspaceId::new();
        let ch = ChannelId::new();
        let msg = MessageId::new();
        let root = MessageId::new();
        let member = MemberId::new();
        let unhyphenated = ws.0.simple().to_string();
        let oversized = format!("rivet://workspaces/{ws}/channels/{ch}/messages/{msg}?seq={}", "9".repeat(MAX_RIVET_LINK_LEN));

        for bad in [
            "",
            "   ",
            "javascript:alert(1)",
            "file:///etc/passwd",
            &format!("https://workspaces/{ws}"),
            "rivet://sso/callback?code=secret",
            "rivet://callback?code=secret",
            "rivet://settings/theme?dark=1",
            &format!("rivet://workspaces/{ws}/join"),
            &format!("rivet://workspaces/{ws}/channels/{ch}/join"),
            &format!("rivet://workspaces/{ws}/channels/{ch}/post?text=hi"),
            &format!("rivet://workspaces/{ws}?server=https://evil.example"),
            &format!("rivet://user:pass@workspaces/{ws}"),
            &format!("rivet://workspaces:8080/{ws}"),
            &format!("rivet://workspaces/{ws}#fragment"),
            &format!("rivet://workspaces/{ws}/"),
            &format!("rivet://workspaces/{ws}//channels/{ch}"),
            &format!("rivet://workspaces/{ws}/../{ws}"),
            &format!("rivet://workspaces/{ws}/%2e%2e/{ws}"),
            &format!("rivet://workspaces/{ws}%2fchannels%2f{ch}"),
            &format!("rivet://workspaces/{ws}\\channels\\{ch}"),
            &format!("rivet://workspaces/{ws}\0"),
            &format!("rivet://workspaces/{ws}\r\n"),
            &format!("rivet://workspaces/{ws} "),
            &format!(" rivet://workspaces/{ws}"),
            &format!("rivet://workspaces/{unhyphenated}"),
            &format!("rivet://workspaces/{{{ws}}}"),
            &format!("rivet://workspaces/{ws}?"),
            &format!("rivet://workspaces/{ws}?extra=1"),
            &format!("rivet://workspaces/{ws}/channels/{ch}?seq=1"),
            &format!("rivet://workspaces/{ws}/members/{member}?foo=bar"),
            &format!("rivet://workspaces/{ws}/channels/{ch}/threads/{root}?thread={root}"),
            &format!("rivet://workspaces/{ws}/channels/{ch}/messages/{msg}?seq=0"),
            &format!("rivet://workspaces/{ws}/channels/{ch}/messages/{msg}?seq=01"),
            &format!("rivet://workspaces/{ws}/channels/{ch}/messages/{msg}?seq=+1"),
            &format!("rivet://workspaces/{ws}/channels/{ch}/messages/{msg}?seq=1&seq=2"),
            &format!("rivet://workspaces/{ws}/channels/{ch}/messages/{msg}?thread={root}&thread={root}"),
            &format!("rivet://workspaces/{ws}/channels/{ch}/messages/{msg}?unknown=1"),
            &format!("rivet://workspaces/{ws}/channels/{ch}/messages/{msg}?seq=1&"),
            &format!("rivet://workspaces/{ws}/channels/{ch}/messages/{msg}?seq=99999999999999999999999"),
            &oversized,
        ] {
            assert_eq!(RivetLink::parse(bad), None, "hostile link must be rejected: {bad:?}");
        }
    }

    /// Checks that `find_links_in_text` finds workspace, channel, thread, member, and message links.
    #[test]
    fn find_links_in_text_finds_all_link_kinds() {
        let ws = WorkspaceId::new();
        let ch = ChannelId::new();
        let member = MemberId::new();
        let ws_link = RivetLink::Workspace { workspace: ws };
        let ch_link = RivetLink::Channel { workspace: ws, channel: ch };
        let member_link = RivetLink::Member { workspace: ws, member };
        let prose = format!("Open {}, then {} or ({}).", ws_link.to_url_string(), ch_link.to_url_string(), member_link.to_url_string());
        let found: Vec<RivetLink> = find_links_in_text(&prose).into_iter().map(|(_, link)| link).collect();
        assert_eq!(found, vec![ws_link, ch_link, member_link]);
    }
}
