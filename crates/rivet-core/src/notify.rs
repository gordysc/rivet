//! Notification preferences, channel overrides, and the pure decision function.
//!
//! Each member owns private workspace-wide [`Preferences`] and per-channel [`ChannelOverride`]
//! values. Neither is visible to anyone else in the workspace, including admins.
//!
//! [`decide`] is the single pure rule that determines whether a message should notify a reader. It
//! does no IO and reads no clock, so desktop apps call it on live events and servers can reuse the
//! exact same rule later for push or email delivery.

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::channel::{ChannelKind, Membership};
use crate::event::Mentions;
use crate::markup::{self, Block, Inline};
use crate::message::Message;
use crate::{ApiError, ChannelId, MemberId, MessageId, method};

/// Maximum number of keywords a member may store for one workspace.
pub const MAX_KEYWORDS: usize = 50;

/// Maximum length of a single keyword or phrase, in Unicode scalar values (`char`s).
pub const MAX_KEYWORD_LEN: usize = 80;

/// Helper for serde `#[serde(default = "default_true")]` attributes.
const fn default_true() -> bool {
    true
}

/// Workspace-wide default notification level for a member.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum Level {
    /// Notify about every new text message posted to channels the member is in.
    All,
    /// Notify about direct messages, mentions, keywords, and followed thread replies.
    #[default]
    Mentions,
    /// Stay quiet across the workspace unless a channel sets its own override.
    Nothing,
}

/// Per-channel override for which messages notify a member.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum ChannelLevel {
    /// Follow the member's workspace-wide [`Level`].
    #[default]
    Default,
    /// Notify about every new text message posted to this channel.
    All,
    /// Notify about direct messages, mentions, keywords, and followed thread replies in this channel.
    Mentions,
    /// Stay quiet for every message in this channel, including direct mentions.
    Nothing,
}

/// Per-channel notification overrides for one member.
///
/// Combines with [`Membership::muted`] as follows:
///
/// 1. When [`level`](Self::level) resolves to [`Level::Nothing`] (either [`ChannelLevel::Nothing`]
///    or [`ChannelLevel::Default`] with workspace [`Level::Nothing`]), nothing in the channel
///    notifies, not even direct mentions.
/// 2. Otherwise, when the channel is muted, only a direct `@member` mention in the message's own
///    text notifies. User-group mentions (`@group`), channel-wide mentions (`@channel`, `@here`,
///    `@everyone`), keywords, followed thread replies, direct messages, and [`Level::All`] stay
///    silent, matching Slack.
/// 3. Otherwise, [`mention_everyone`](Self::mention_everyone) controls whether `@channel`,
///    `@here`, and `@everyone` count as mentions in this channel.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ChannelOverride {
    /// Whether this channel inherits the workspace [`Level`] or overrides it.
    #[serde(default)]
    pub level: ChannelLevel,
    /// Whether `@channel`, `@here`, and `@everyone` notify the member in this channel.
    #[serde(default = "default_true")]
    pub mention_everyone: bool,
}

impl Default for ChannelOverride {
    fn default() -> Self {
        Self { level: ChannelLevel::Default, mention_everyone: true }
    }
}

/// One member's private notification preferences for a workspace.
///
/// Defaults match Slack: notify for mentions and direct messages, followed thread replies on,
/// message previews on, notification sound on, and no keywords.
///
/// [`fmt::Debug`] prints only the number of keywords so keyword text never reaches logs.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preferences {
    /// Workspace-wide default level for channels without an override.
    #[serde(default)]
    pub level: Level,
    /// Whether replies in threads the member follows trigger notifications.
    #[serde(default = "default_true")]
    pub thread_replies: bool,
    /// Words or phrases that notify the member when matched in readable message text.
    #[serde(default)]
    pub keywords: Vec<String>,
    /// Whether notifications may show the message's text.
    #[serde(default = "default_true")]
    pub show_preview: bool,
    /// Whether notifications play a sound.
    #[serde(default = "default_true")]
    pub sound: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self { level: Level::Mentions, thread_replies: true, keywords: Vec::new(), show_preview: true, sound: true }
    }
}

impl fmt::Debug for Preferences {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Hide keyword text so debug logs can never expose a member's private keywords.
        f.debug_struct("Preferences")
            .field("level", &self.level)
            .field("thread_replies", &self.thread_replies)
            .field("keywords_count", &self.keywords.len())
            .field("show_preview", &self.show_preview)
            .field("sound", &self.sound)
            .finish()
    }
}

/// What the reader is looking at right now, so messages already on screen stay silent.
///
/// Leave both fields `None` when the window is unfocused or showing another view (such as search).
/// Set both when a channel is open with a thread pane beside it, or set only [`thread`](Self::thread)
/// when reading a thread on its own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Viewing {
    /// The channel whose main timeline is currently visible to the reader, if any.
    pub channel: Option<ChannelId>,
    /// The thread whose replies are currently visible to the reader, if any.
    pub thread: Option<MessageId>,
}

impl Viewing {
    /// The reader is not looking at any channel or thread.
    #[must_use]
    pub const fn none() -> Self {
        Self { channel: None, thread: None }
    }

    /// The reader is looking at `channel`'s main timeline, with no thread pane open.
    #[must_use]
    pub const fn channel(channel: ChannelId) -> Self {
        Self { channel: Some(channel), thread: None }
    }

    /// The reader is looking at `thread` on its own (without its parent channel timeline visible).
    #[must_use]
    pub const fn thread(thread: MessageId) -> Self {
        Self { channel: None, thread: Some(thread) }
    }
}

/// Every input [`decide`] needs to tell whether a message should notify one reader.
///
/// The lifetime `'a` borrows the caller's existing [`Preferences`], [`Message`], and [`Mentions`]
/// so [`decide`] runs without cloning any strings or vectors.
#[derive(Clone, Copy, Debug)]
pub struct Context<'a> {
    /// The member who might be notified.
    pub reader: MemberId,
    /// The reader's workspace-wide notification preferences.
    pub preferences: &'a Preferences,
    /// The reader's per-channel notification override.
    pub channel_override: ChannelOverride,
    /// Whether the channel is public, private, a direct message, or a group message.
    pub channel_kind: ChannelKind,
    /// Whether the reader muted this channel.
    pub muted: bool,
    /// The newly posted message to evaluate.
    pub message: &'a Message,
    /// Whom `message` mentions, as resolved by the server.
    pub mentions: &'a Mentions,
    /// Whether the reader follows the thread `message` replies in. Ignored for top-level messages.
    pub following_thread: bool,
    /// Whether do not disturb is active for the reader right now (from
    /// [`Member::is_paused`](crate::member::Member::is_paused)).
    pub dnd: bool,
    /// What the reader is looking at right now.
    pub viewing: Viewing,
}

/// Whether a message should trigger a notification for a reader, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Decision {
    /// Notify the reader for this reason.
    Notify(NotifyReason),
    /// Do not notify the reader for this reason.
    Silent(SilenceReason),
}

impl Decision {
    /// Returns `true` when this decision calls for a notification.
    #[must_use]
    pub const fn should_notify(self) -> bool {
        matches!(self, Self::Notify(_))
    }
}

/// Why a message notifies the reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NotifyReason {
    /// The message directly mentions the reader, or uses `@channel`/`@here`/`@everyone` where
    /// channel-wide mentions are enabled.
    Mention,
    /// The message appeared in a direct or group message.
    DirectMessage,
    /// The message's readable text matched one of the reader's keywords.
    Keyword,
    /// The message is a reply in a thread the reader follows.
    ThreadReply,
    /// The channel's effective level is [`Level::All`].
    AllMessages,
}

/// Why a message stays silent for the reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SilenceReason {
    /// The reader wrote the message themselves.
    OwnMessage,
    /// The message is a join, leave, or channel notice rather than text someone wrote.
    NotText,
    /// The message has been deleted.
    Deleted,
    /// The reader is already looking at the channel or thread where the message appeared.
    Viewing,
    /// Do not disturb is active for the reader right now.
    DoNotDisturb,
    /// The channel is muted and the message did not directly mention the reader.
    Muted,
    /// Notifications are turned off for this channel or for the workspace.
    Disabled,
    /// The message did not match any active notification rule.
    NoMatch,
}

/// Decides whether `ctx.message` should notify `ctx.reader`, and gives the reason.
///
/// This function is pure: it does no IO and reads no clock.
///
/// # Rules
///
/// 1. Deleted messages, system messages (joins, leaves, notices), and the reader's own messages
///    never notify.
/// 2. Messages the reader is already viewing (a top-level or broadcast message in the viewed
///    channel, or a reply in the viewed thread) stay silent.
/// 3. Do not disturb silences every notification.
/// 4. The channel's effective level is `ctx.channel_override.level`, falling back to
///    `ctx.preferences.level` when set to [`ChannelLevel::Default`]. If it resolves to
///    [`Level::Nothing`], nothing notifies.
/// 5. If `ctx.muted` is true, only a direct `@reader` mention in `ctx.message.text` notifies;
///    user-group mentions, `@channel`/`@here`/`@everyone`, keywords, thread replies, direct
///    messages, and [`Level::All`] stay silent.
/// 6. Otherwise, checks in order of specificity:
///    - direct or user-group mention of `ctx.reader`, or `ctx.mentions.everyone` when
///      `ctx.channel_override.mention_everyone` is true -> [`NotifyReason::Mention`];
///    - top-level or broadcast message in a direct or group message ->
///      [`NotifyReason::DirectMessage`];
///    - whole-word/phrase keyword match in the text the sender wrote (`ctx.message.text`, never
///      in a forwarded snapshot [`Message::forwarded`]) -> [`NotifyReason::Keyword`];
///    - reply in a followed thread when `ctx.preferences.thread_replies` is true ->
///      [`NotifyReason::ThreadReply`];
///    - top-level or broadcast message when the effective level is [`Level::All`] ->
///      [`NotifyReason::AllMessages`].
#[must_use]
pub fn decide(ctx: &Context<'_>) -> Decision {
    if ctx.message.deleted {
        return Decision::Silent(SilenceReason::Deleted);
    }
    if !ctx.message.kind.is_user() {
        return Decision::Silent(SilenceReason::NotText);
    }
    if ctx.message.author == ctx.reader {
        return Decision::Silent(SilenceReason::OwnMessage);
    }

    let in_channel = ctx.message.thread.is_none() || ctx.message.broadcast;
    let is_viewing = match ctx.message.thread {
        None => ctx.viewing.channel == Some(ctx.message.channel),
        Some(root) => ctx.viewing.thread == Some(root) || (ctx.message.broadcast && ctx.viewing.channel == Some(ctx.message.channel)),
    };
    if is_viewing {
        return Decision::Silent(SilenceReason::Viewing);
    }
    if ctx.dnd {
        return Decision::Silent(SilenceReason::DoNotDisturb);
    }

    let effective_level = match ctx.channel_override.level {
        ChannelLevel::Default => ctx.preferences.level,
        ChannelLevel::All => Level::All,
        ChannelLevel::Mentions => Level::Mentions,
        ChannelLevel::Nothing => Level::Nothing,
    };
    if effective_level == Level::Nothing {
        return Decision::Silent(SilenceReason::Disabled);
    }

    let member_mention = ctx.mentions.members.contains(&ctx.reader);
    if ctx.muted {
        // `mentions.members` includes people reached through an enabled user group. When no group
        // was mentioned, membership in `mentions.members` proves a direct mention; otherwise parse
        // the message text so group-only mentions stay silent while muted.
        let direct_mention =
            member_mention && (ctx.mentions.groups.is_empty() || markup::mentions(&ctx.message.text).members.contains(&ctx.reader));
        return if direct_mention { Decision::Notify(NotifyReason::Mention) } else { Decision::Silent(SilenceReason::Muted) };
    }

    let everyone_mention = ctx.mentions.everyone && ctx.channel_override.mention_everyone;
    if member_mention || everyone_mention {
        return Decision::Notify(NotifyReason::Mention);
    }
    if ctx.channel_kind.is_direct() && in_channel {
        return Decision::Notify(NotifyReason::DirectMessage);
    }
    // Forwarded messages carry a snapshot in `ctx.message.forwarded`; keywords inspect only the
    // text the sender wrote in `ctx.message.text`.
    if matching_keyword(&ctx.message.text, &ctx.preferences.keywords).is_some() {
        return Decision::Notify(NotifyReason::Keyword);
    }
    if ctx.message.thread.is_some() && ctx.following_thread && ctx.preferences.thread_replies {
        return Decision::Notify(NotifyReason::ThreadReply);
    }
    if effective_level == Level::All && in_channel {
        return Decision::Notify(NotifyReason::AllMessages);
    }
    Decision::Silent(SilenceReason::NoMatch)
}

/// Validates, trims, and deduplicates a member's keyword list.
///
/// Collapses internal whitespace runs to a single space, preserves the display casing of the first
/// occurrence, and removes case-insensitive duplicates.
///
/// # Errors
///
/// Returns an invalid-input [`ApiError`] (without echoing keyword text) when there are more than
/// [`MAX_KEYWORDS`] entries, or when any entry is empty, contains control characters, or exceeds
/// [`MAX_KEYWORD_LEN`] characters.
pub fn normalize_keywords(raw: &[String]) -> Result<Vec<String>, ApiError> {
    if raw.len() > MAX_KEYWORDS {
        return Err(ApiError::invalid(format!("You can set up to {MAX_KEYWORDS} keywords.")));
    }
    let mut normalized = Vec::with_capacity(raw.len());
    let mut seen: HashSet<String> = HashSet::with_capacity(raw.len());
    for entry in raw {
        if entry.chars().any(char::is_control) {
            return Err(ApiError::invalid("Keywords must be one line."));
        }
        // Join split_whitespace tokens with a single ASCII space so multi-word phrases stay tidy.
        let cleaned = entry.split_whitespace().collect::<Vec<_>>().join(" ");
        if cleaned.is_empty() {
            return Err(ApiError::invalid("Keywords can't be empty."));
        }
        if cleaned.chars().count() > MAX_KEYWORD_LEN {
            return Err(ApiError::invalid(format!("Keywords can be up to {MAX_KEYWORD_LEN} characters.")));
        }
        if seen.insert(cleaned.to_lowercase()) {
            normalized.push(cleaned);
        }
    }
    Ok(normalized)
}

/// Returns the first keyword in `keywords` that matches readable prose in `mrkdwn`, if any.
///
/// Parses `mrkdwn` with [`markup::parse`] and searches only what a person reads: paragraphs,
/// quotes, list items, and link labels. Fenced code blocks, inline code spans, link addresses,
/// mentions, channel links, and emoji short names are skipped and act as phrase boundaries.
///
/// Matching is case-insensitive, Unicode-aware, and requires whole-word boundaries at both ends of
/// each keyword or phrase.
#[must_use]
pub fn matching_keyword<'a>(mrkdwn: &str, keywords: &'a [String]) -> Option<&'a str> {
    if keywords.is_empty() || mrkdwn.is_empty() {
        return None;
    }
    let segments = readable_segments(mrkdwn);
    if segments.is_empty() {
        return None;
    }
    for keyword in keywords {
        let needle = normalize_for_match(keyword);
        if needle.is_empty() {
            continue;
        }
        if segments.iter().any(|segment| segment_contains_keyword(segment, &needle)) {
            return Some(keyword.as_str());
        }
    }
    None
}

/// Extracts lowercase, whitespace-normalized prose segments from `mrkdwn`.
///
/// Skips fenced code blocks, inline code spans, link URLs, mentions, channel references, and emoji
/// short names. Every block boundary and skipped element starts a fresh segment so words across a
/// break never merge into a false phrase match.
fn readable_segments(mrkdwn: &str) -> Vec<String> {
    let mut segments = Vec::new();
    for block in markup::parse(mrkdwn) {
        match block {
            Block::Paragraph(inlines) | Block::Quote(inlines) => {
                collect_inline_segments(&inlines, &mut segments);
            }
            Block::List(items) => {
                for item in items {
                    collect_inline_segments(&item.content, &mut segments);
                }
            }
            Block::Code { .. } => {}
        }
    }
    segments
}

/// Walks one block's inline tokens, flushing a segment whenever a non-prose element interrupts it.
fn collect_inline_segments(inlines: &[Inline], segments: &mut Vec<String>) {
    let mut current = String::new();
    for inline in inlines {
        match inline {
            Inline::Text { text, style } if !style.code => current.push_str(text),
            Inline::Link { label: Some(label), style, .. } if !style.code => current.push_str(label),
            Inline::Text { .. }
            | Inline::Link { .. }
            | Inline::Member(_)
            | Inline::Channel(_)
            | Inline::Group(_)
            | Inline::Everyone(_)
            | Inline::Emoji(_) => {
                flush_segment(&mut current, segments);
            }
        }
    }
    flush_segment(&mut current, segments);
}

/// Splits `current` on blank lines, normalizes each paragraph segment, and appends non-empty ones
/// to `segments`, then clears `current`.
///
/// `markup::parse` keeps blank-line-separated paragraphs inside one [`Block::Paragraph`], so
/// splitting here ensures multi-word phrases never match across a blank line while still matching
/// across single soft line breaks (including when formatting starts on the next line).
fn flush_segment(current: &mut String, segments: &mut Vec<String>) {
    if current.is_empty() {
        return;
    }
    let mut part = String::new();
    for line in current.split('\n') {
        if line.trim().is_empty() {
            if !part.is_empty() {
                segments.push(normalize_for_match(&part));
                part.clear();
            }
        } else {
            if !part.is_empty() {
                part.push(' ');
            }
            part.push_str(line);
        }
    }
    if !part.is_empty() {
        segments.push(normalize_for_match(&part));
    }
    current.clear();
}

/// Collapses whitespace runs to single ASCII spaces and maps every word to Unicode lowercase.
fn normalize_for_match(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        // `str::to_lowercase` applies context-sensitive Unicode rules such as Greek final sigma.
        out.push_str(&word.to_lowercase());
    }
    out
}

/// Whether `c` is part of a word for whole-word boundary checks.
///
/// Includes all Unicode letters and numbers, underscores (so keywords do not match inside
/// `snake_case` identifiers), and combining diacritical marks (so `cafe` does not match NFD
/// `cafe\u{0301}`).
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric()
        || c == '_'
        || matches!(
            c,
            '\u{0300}'..='\u{036F}'
                | '\u{1AB0}'..='\u{1AFF}'
                | '\u{1DC0}'..='\u{1DFF}'
                | '\u{20D0}'..='\u{20FF}'
                | '\u{FE20}'..='\u{FE2F}'
        )
}

/// Reports whether normalized lowercase `haystack` contains `needle` with whole-word boundaries.
///
/// When `needle` begins or ends with a word character, the adjacent character outside the match
/// must not be a word character. When `needle` begins or ends with punctuation (such as `C++` or
/// `#1`), the adjacent character outside the match must not be a word character or a repeat of
/// that same punctuation character (so `C++` matches `C++,` and `(C++)`, but not `C++20` or
/// `C+++`).
fn segment_contains_keyword(haystack: &str, needle: &str) -> bool {
    let (Some(first), Some(last)) = (needle.chars().next(), needle.chars().next_back()) else {
        return false;
    };
    let mut offset = 0;
    while let Some(rel) = haystack[offset..].find(needle) {
        let start = offset + rel;
        let end = start + needle.len();
        let before = haystack[..start].chars().next_back();
        let after = haystack[end..].chars().next();
        let left_ok = before.is_none_or(|b| !is_word_char(b) && (is_word_char(first) || b != first));
        let right_ok = after.is_none_or(|a| !is_word_char(a) && (is_word_char(last) || a != last));
        if left_ok && right_ok {
            return true;
        }
        // Step past one UTF-8 character so overlapping matches are checked on valid char boundaries.
        let Some(ch) = haystack[start..].chars().next() else {
            break;
        };
        offset = start + ch.len_utf8();
    }
    false
}

/// Reads the caller's private workspace-wide notification preferences.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Get {}
method!(Get, "notifications.get" => Preferences);

/// Updates the caller's private workspace-wide notification preferences.
///
/// Every field left as `None` stays as it is. [`fmt::Debug`] hides keyword values so they never
/// reach logs.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Set {
    /// New workspace-wide default notification level.
    #[serde(default)]
    pub level: Option<Level>,
    /// Whether replies in followed threads notify.
    #[serde(default)]
    pub thread_replies: Option<bool>,
    /// Replaces the member's keyword list. At most [`MAX_KEYWORDS`] entries, each up to
    /// [`MAX_KEYWORD_LEN`] characters.
    #[serde(default)]
    pub keywords: Option<Vec<String>>,
    /// Whether notifications may show message text.
    #[serde(default)]
    pub show_preview: Option<bool>,
    /// Whether notifications play a sound.
    #[serde(default)]
    pub sound: Option<bool>,
}
method!(Set, "notifications.set" => Preferences);

impl fmt::Debug for Set {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Hide keyword text so debug logs can never expose a member's private keywords.
        f.debug_struct("Set")
            .field("level", &self.level)
            .field("thread_replies", &self.thread_replies)
            .field("keywords_count", &self.keywords.as_ref().map(Vec::len))
            .field("show_preview", &self.show_preview)
            .field("sound", &self.sound)
            .finish()
    }
}

/// Updates the caller's notification override for one channel they belong to.
///
/// Every field left as `None` stays as it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetChannel {
    /// The channel to update. The caller must be in it.
    pub channel: ChannelId,
    /// New notification level override for this channel.
    #[serde(default)]
    pub level: Option<ChannelLevel>,
    /// Whether `@channel`, `@here`, and `@everyone` notify in this channel.
    #[serde(default)]
    pub mention_everyone: Option<bool>,
}
method!(SetChannel, "channels.setNotifications" => Membership);

/// Unit tests for notification decisions, keyword matching, validation, and serialization.
#[cfg(test)]
mod tests {
    use jiff::Timestamp;

    use super::*;
    use crate::EventSeq;
    use crate::message::MessageKind;

    /// Builds a text message in `channel` authored by `author` for decision test cases.
    fn make_message(channel: ChannelId, author: MemberId, text: &str) -> Message {
        Message {
            id: MessageId::new(),
            channel,
            seq: EventSeq(10),
            author,
            text: text.into(),
            blocks: Vec::new(),
            kind: MessageKind::Text,
            thread: None,
            broadcast: false,
            replies: None,
            reactions: Vec::new(),
            files: Vec::new(),
            previews: Vec::new(),
            forwarded: None,
            created_at: Timestamp::UNIX_EPOCH,
            edited_at: None,
            deleted: false,
        }
    }

    /// One scenario row in the [`decide`] truth table.
    struct Case {
        /// Human-readable label shown on assertion failure.
        name: &'static str,
        /// Workspace-wide preferences.
        prefs: Preferences,
        /// Per-channel override.
        channel_override: ChannelOverride,
        /// Channel kind.
        channel_kind: ChannelKind,
        /// Whether the channel is muted.
        muted: bool,
        /// Message author (`true` = reader's own message, `false` = someone else).
        own_message: bool,
        /// Message kind.
        kind: MessageKind,
        /// Whether the message is deleted.
        deleted: bool,
        /// Whether the message is a reply in `thread_root`.
        in_thread: bool,
        /// Whether a thread reply is broadcast to the channel.
        broadcast: bool,
        /// Message body text.
        text: &'static str,
        /// Direct mention of the reader.
        direct_mention: bool,
        /// `@channel`, `@here`, or `@everyone` mention.
        everyone: bool,
        /// Whether the reader follows `thread_root`.
        following_thread: bool,
        /// Whether do not disturb is active.
        dnd: bool,
        /// Whether the reader is viewing the channel timeline.
        viewing_channel: bool,
        /// Whether the reader is viewing `thread_root`.
        viewing_thread: bool,
        /// Expected notification decision.
        expected: Decision,
    }

    impl Default for Case {
        fn default() -> Self {
            Self {
                name: "",
                prefs: Preferences::default(),
                channel_override: ChannelOverride::default(),
                channel_kind: ChannelKind::Public,
                muted: false,
                own_message: false,
                kind: MessageKind::Text,
                deleted: false,
                in_thread: false,
                broadcast: false,
                text: "hello there",
                direct_mention: false,
                everyone: false,
                following_thread: false,
                dnd: false,
                viewing_channel: false,
                viewing_thread: false,
                expected: Decision::Silent(SilenceReason::NoMatch),
            }
        }
    }

    /// Runs a comprehensive table of scenarios through [`decide`].
    #[test]
    fn decide_covers_every_reason_and_edge_case() {
        let reader = MemberId::new();
        let bob = MemberId::new();
        let channel = ChannelId::new();
        let thread_root = MessageId::new();

        let prefs_all = Preferences { level: Level::All, ..Preferences::default() };
        let prefs_nothing = Preferences { level: Level::Nothing, ..Preferences::default() };
        let prefs_no_threads = Preferences { thread_replies: false, ..Preferences::default() };
        let prefs_keywords = Preferences { keywords: vec!["deploy".into(), "on-call".into()], ..Preferences::default() };

        let ov_all = ChannelOverride { level: ChannelLevel::All, mention_everyone: true };
        let ov_mentions = ChannelOverride { level: ChannelLevel::Mentions, mention_everyone: true };
        let ov_nothing = ChannelOverride { level: ChannelLevel::Nothing, mention_everyone: true };
        let ov_no_everyone = ChannelOverride { level: ChannelLevel::Default, mention_everyone: false };

        let cases = [
            Case {
                name: "an action in a direct message notifies",
                channel_kind: ChannelKind::Dm,
                kind: MessageKind::Action,
                expected: Decision::Notify(NotifyReason::DirectMessage),
                ..Case::default()
            },
            // Unconditional silence filters.
            Case {
                name: "own message never notifies even with mention and keyword",
                prefs: prefs_keywords.clone(),
                channel_kind: ChannelKind::Dm,
                own_message: true,
                text: "deploy now",
                direct_mention: true,
                everyone: true,
                expected: Decision::Silent(SilenceReason::OwnMessage),
                ..Case::default()
            },
            Case {
                name: "notice never notifies",
                prefs: prefs_all.clone(),
                channel_kind: ChannelKind::Dm,
                kind: MessageKind::Notice,
                direct_mention: true,
                expected: Decision::Silent(SilenceReason::NotText),
                ..Case::default()
            },
            Case {
                name: "joined record never notifies",
                prefs: prefs_all.clone(),
                kind: MessageKind::Joined,
                expected: Decision::Silent(SilenceReason::NotText),
                ..Case::default()
            },
            Case {
                name: "left record never notifies",
                prefs: prefs_all.clone(),
                kind: MessageKind::Left,
                expected: Decision::Silent(SilenceReason::NotText),
                ..Case::default()
            },
            Case {
                name: "deleted message never notifies",
                prefs: prefs_all.clone(),
                channel_kind: ChannelKind::Dm,
                deleted: true,
                direct_mention: true,
                expected: Decision::Silent(SilenceReason::Deleted),
                ..Case::default()
            },
            // Viewing the channel or thread right now.
            Case {
                name: "viewing channel silences top-level direct mention",
                direct_mention: true,
                viewing_channel: true,
                expected: Decision::Silent(SilenceReason::Viewing),
                ..Case::default()
            },
            Case {
                name: "viewing channel silences broadcast thread reply",
                in_thread: true,
                broadcast: true,
                following_thread: true,
                viewing_channel: true,
                expected: Decision::Silent(SilenceReason::Viewing),
                ..Case::default()
            },
            Case {
                name: "viewing channel does not silence non-broadcast followed thread reply",
                in_thread: true,
                broadcast: false,
                following_thread: true,
                viewing_channel: true,
                expected: Decision::Notify(NotifyReason::ThreadReply),
                ..Case::default()
            },
            Case {
                name: "viewing thread silences reply in that thread",
                in_thread: true,
                following_thread: true,
                direct_mention: true,
                viewing_thread: true,
                expected: Decision::Silent(SilenceReason::Viewing),
                ..Case::default()
            },
            Case {
                name: "viewing thread alone does not silence top-level channel mention",
                direct_mention: true,
                viewing_thread: true,
                expected: Decision::Notify(NotifyReason::Mention),
                ..Case::default()
            },
            // Do not disturb.
            Case {
                name: "dnd silences direct mention",
                direct_mention: true,
                dnd: true,
                expected: Decision::Silent(SilenceReason::DoNotDisturb),
                ..Case::default()
            },
            Case {
                name: "dnd silences direct message",
                channel_kind: ChannelKind::Dm,
                dnd: true,
                expected: Decision::Silent(SilenceReason::DoNotDisturb),
                ..Case::default()
            },
            // Workspace and channel Nothing / Disabled.
            Case {
                name: "workspace nothing with default channel silences direct mention",
                prefs: prefs_nothing.clone(),
                direct_mention: true,
                expected: Decision::Silent(SilenceReason::Disabled),
                ..Case::default()
            },
            Case {
                name: "workspace nothing with channel mentions override notifies direct mention",
                prefs: prefs_nothing.clone(),
                channel_override: ov_mentions,
                direct_mention: true,
                expected: Decision::Notify(NotifyReason::Mention),
                ..Case::default()
            },
            Case {
                name: "workspace nothing with channel all override notifies plain message",
                prefs: prefs_nothing,
                channel_override: ov_all,
                expected: Decision::Notify(NotifyReason::AllMessages),
                ..Case::default()
            },
            Case {
                name: "channel nothing silences direct mention even when workspace is all",
                prefs: prefs_all.clone(),
                channel_override: ov_nothing,
                direct_mention: true,
                expected: Decision::Silent(SilenceReason::Disabled),
                ..Case::default()
            },
            Case {
                name: "channel nothing silences muted direct mention too",
                channel_override: ov_nothing,
                muted: true,
                direct_mention: true,
                expected: Decision::Silent(SilenceReason::Disabled),
                ..Case::default()
            },
            // Muted channel rules (notifies only for direct @member mentions).
            Case {
                name: "muted channel notifies on direct mention",
                muted: true,
                direct_mention: true,
                expected: Decision::Notify(NotifyReason::Mention),
                ..Case::default()
            },
            Case {
                name: "muted channel silences @channel/@here/@everyone",
                muted: true,
                everyone: true,
                expected: Decision::Silent(SilenceReason::Muted),
                ..Case::default()
            },
            Case {
                name: "muted channel silences keyword",
                prefs: prefs_keywords.clone(),
                muted: true,
                text: "time to deploy",
                expected: Decision::Silent(SilenceReason::Muted),
                ..Case::default()
            },
            Case {
                name: "muted channel silences followed thread reply without direct mention",
                muted: true,
                in_thread: true,
                following_thread: true,
                expected: Decision::Silent(SilenceReason::Muted),
                ..Case::default()
            },
            Case {
                name: "muted channel silences all-messages level",
                prefs: prefs_all.clone(),
                muted: true,
                expected: Decision::Silent(SilenceReason::Muted),
                ..Case::default()
            },
            Case {
                name: "muted dm silences plain message without direct mention",
                channel_kind: ChannelKind::Dm,
                muted: true,
                expected: Decision::Silent(SilenceReason::Muted),
                ..Case::default()
            },
            Case {
                name: "muted dm still notifies on direct mention",
                channel_kind: ChannelKind::Dm,
                muted: true,
                direct_mention: true,
                expected: Decision::Notify(NotifyReason::Mention),
                ..Case::default()
            },
            // Mentions and channel-wide mention suppression.
            Case {
                name: "direct mention notifies in public channel",
                direct_mention: true,
                expected: Decision::Notify(NotifyReason::Mention),
                ..Case::default()
            },
            Case {
                name: "direct mention notifies in private channel",
                channel_kind: ChannelKind::Private,
                direct_mention: true,
                expected: Decision::Notify(NotifyReason::Mention),
                ..Case::default()
            },
            Case {
                name: "everyone mention notifies by default",
                everyone: true,
                expected: Decision::Notify(NotifyReason::Mention),
                ..Case::default()
            },
            Case {
                name: "everyone mention suppressed when channel mention_everyone is false",
                channel_override: ov_no_everyone,
                everyone: true,
                expected: Decision::Silent(SilenceReason::NoMatch),
                ..Case::default()
            },
            Case {
                name: "direct mention still notifies when channel mention_everyone is false",
                channel_override: ov_no_everyone,
                direct_mention: true,
                everyone: true,
                expected: Decision::Notify(NotifyReason::Mention),
                ..Case::default()
            },
            // Direct and group messages.
            Case {
                name: "dm top-level message notifies",
                channel_kind: ChannelKind::Dm,
                expected: Decision::Notify(NotifyReason::DirectMessage),
                ..Case::default()
            },
            Case {
                name: "group dm top-level message notifies",
                channel_kind: ChannelKind::Group,
                expected: Decision::Notify(NotifyReason::DirectMessage),
                ..Case::default()
            },
            Case {
                name: "dm broadcast reply notifies as direct message",
                channel_kind: ChannelKind::Dm,
                in_thread: true,
                broadcast: true,
                expected: Decision::Notify(NotifyReason::DirectMessage),
                ..Case::default()
            },
            Case {
                name: "dm non-broadcast reply in unfollowed thread stays silent",
                channel_kind: ChannelKind::Group,
                in_thread: true,
                broadcast: false,
                following_thread: false,
                expected: Decision::Silent(SilenceReason::NoMatch),
                ..Case::default()
            },
            // Keywords.
            Case {
                name: "keyword match notifies in mentions-level channel",
                prefs: prefs_keywords.clone(),
                text: "Who is on-call tonight?",
                expected: Decision::Notify(NotifyReason::Keyword),
                ..Case::default()
            },
            Case {
                name: "keyword match in thread reply notifies even without following",
                prefs: prefs_keywords,
                in_thread: true,
                following_thread: false,
                text: "Ready to deploy!",
                expected: Decision::Notify(NotifyReason::Keyword),
                ..Case::default()
            },
            // Followed thread replies.
            Case {
                name: "followed thread reply notifies when thread_replies is on",
                in_thread: true,
                following_thread: true,
                expected: Decision::Notify(NotifyReason::ThreadReply),
                ..Case::default()
            },
            Case {
                name: "followed thread reply stays silent when thread_replies is off",
                prefs: prefs_no_threads,
                in_thread: true,
                following_thread: true,
                expected: Decision::Silent(SilenceReason::NoMatch),
                ..Case::default()
            },
            Case {
                name: "unfollowed thread reply stays silent",
                in_thread: true,
                following_thread: false,
                expected: Decision::Silent(SilenceReason::NoMatch),
                ..Case::default()
            },
            // All messages level.
            Case {
                name: "workspace all notifies plain top-level message",
                prefs: prefs_all.clone(),
                expected: Decision::Notify(NotifyReason::AllMessages),
                ..Case::default()
            },
            Case {
                name: "workspace all does not notify unfollowed non-broadcast thread reply",
                prefs: prefs_all,
                in_thread: true,
                broadcast: false,
                following_thread: false,
                expected: Decision::Silent(SilenceReason::NoMatch),
                ..Case::default()
            },
            Case {
                name: "channel all notifies broadcast thread reply even when unfollowed",
                channel_override: ov_all,
                in_thread: true,
                broadcast: true,
                following_thread: false,
                expected: Decision::Notify(NotifyReason::AllMessages),
                ..Case::default()
            },
            // Default no-match.
            Case {
                name: "plain public message with default mentions prefs stays silent",
                expected: Decision::Silent(SilenceReason::NoMatch),
                ..Case::default()
            },
        ];

        for case in cases {
            let author = if case.own_message { reader } else { bob };
            let mut msg = make_message(channel, author, case.text);
            msg.kind = case.kind;
            msg.deleted = case.deleted;
            if case.in_thread {
                msg.thread = Some(thread_root);
                msg.broadcast = case.broadcast;
            }
            let mentions = Mentions {
                members: if case.direct_mention { vec![reader] } else { Vec::new() },
                groups: Vec::new(),
                everyone: case.everyone,
            };
            let viewing = Viewing { channel: case.viewing_channel.then_some(channel), thread: case.viewing_thread.then_some(thread_root) };
            let ctx = Context {
                reader,
                preferences: &case.prefs,
                channel_override: case.channel_override,
                channel_kind: case.channel_kind,
                muted: case.muted,
                message: &msg,
                mentions: &mentions,
                following_thread: case.following_thread,
                dnd: case.dnd,
                viewing,
            };
            assert_eq!(decide(&ctx), case.expected, "case {:?} failed", case.name);
        }
    }

    /// Checks user-group mentions with and without direct `@member` mentions in muted and unmuted
    /// channels, and confirms keywords inspect only the sender's own text on forwarded messages.
    #[test]
    fn group_mentions_respect_mute_and_forwarded_copies_skip_keywords() {
        use crate::GroupId;
        use crate::message::Forwarded;

        let reader = MemberId::new();
        let bob = MemberId::new();
        let channel = ChannelId::new();
        let group = GroupId::new();
        let prefs = Preferences { keywords: vec!["deploy".into()], ..Preferences::default() };

        let group_only_text = format!("hey <!subteam^{group}> take a look");
        let group_and_direct_text = format!("hey <!subteam^{group}> and <@{reader}> take a look");
        let group_and_code_mention_text = format!("hey <!subteam^{group}> `<@{reader}>`");
        let group_mentions = Mentions { members: vec![reader], groups: vec![group], everyone: false };

        let group_cases: &[(&str, &str, bool, Decision)] = &[
            ("group mention only, unmuted", &group_only_text, false, Decision::Notify(NotifyReason::Mention)),
            ("group mention only, muted", &group_only_text, true, Decision::Silent(SilenceReason::Muted)),
            ("group and direct mention, unmuted", &group_and_direct_text, false, Decision::Notify(NotifyReason::Mention)),
            ("group and direct mention, muted", &group_and_direct_text, true, Decision::Notify(NotifyReason::Mention)),
            ("group and inline-code mention, muted", &group_and_code_mention_text, true, Decision::Silent(SilenceReason::Muted)),
        ];
        for &(label, text, muted, expected) in group_cases {
            let msg = make_message(channel, bob, text);
            let ctx = Context {
                reader,
                preferences: &prefs,
                channel_override: ChannelOverride::default(),
                channel_kind: ChannelKind::Public,
                muted,
                message: &msg,
                mentions: &group_mentions,
                following_thread: false,
                dnd: false,
                viewing: Viewing::none(),
            };
            assert_eq!(decide(&ctx), expected, "case {label:?} failed");
        }

        // Forwarded snapshot containing the keyword does not notify unless the sender wrote it.
        let snapshot = Forwarded {
            message: MessageId::new(),
            channel: ChannelId::new(),
            author: bob,
            created_at: Timestamp::UNIX_EPOCH,
            text: "Time to deploy now!".into(),
            blocks: Vec::new(),
            files: Vec::new(),
        };
        let mut forwarded_only = make_message(channel, bob, "FYI");
        forwarded_only.forwarded = Some(Box::new(snapshot.clone()));
        let mut forwarded_with_sender_kw = make_message(channel, bob, "Please deploy this");
        forwarded_with_sender_kw.forwarded = Some(Box::new(snapshot));

        let no_mentions = Mentions::default();
        let make_ctx = |message| Context {
            reader,
            preferences: &prefs,
            channel_override: ChannelOverride::default(),
            channel_kind: ChannelKind::Public,
            muted: false,
            message,
            mentions: &no_mentions,
            following_thread: false,
            dnd: false,
            viewing: Viewing::none(),
        };
        assert_eq!(decide(&make_ctx(&forwarded_only)), Decision::Silent(SilenceReason::NoMatch));
        assert_eq!(decide(&make_ctx(&forwarded_with_sender_kw)), Decision::Notify(NotifyReason::Keyword));
    }

    /// Checks keyword matching across punctuation, accents, Unicode scripts, phrases, and mrkdwn.
    #[test]
    fn keyword_matching_handles_unicode_punctuation_and_markup() {
        let member = MemberId::new();
        let channel = ChannelId::new();
        let cases: &[(&str, &str, &str, bool)] = &[
            // Whole-word and case-insensitive basics.
            ("exact word", "deploy", "Time to deploy now.", true),
            ("case insensitive", "deploy", "DEPLOY!", true),
            ("no prefix substring", "deploy", "redeploy soon", false),
            ("no suffix substring", "deploy", "deployed yesterday", false),
            ("no snake_case match", "deploy", "run auto_deploy_prod", false),
            ("hyphen separates words", "deploy", "pre-deploy checklist", true),
            ("emoji separates words", "deploy", "deploy🎉", true),
            // Multi-word phrases.
            ("phrase exact", "prod deploy", "Ready for prod deploy?", true),
            ("phrase collapses extra spaces and newline", "prod deploy", "Ready for prod\n  deploy now", true),
            ("phrase requires boundaries at both ends", "prod deploy", "preprod deployed", false),
            ("phrase does not cross paragraph break", "prod deploy", "prod\n\ndeploy", false),
            ("phrase crosses soft newline into styled text", "prod deploy", "prod\n*deploy*", true),
            ("phrase does not cross list items", "first second", "- first\n- second", false),
            ("phrase matches across inline bold/italic", "hot fix", "Ship a *hot* _fix_ today", true),
            // Punctuation inside and at the edges of keywords.
            ("hyphenated keyword", "on-call", "Who is On-Call?", true),
            ("hyphenated keyword rejects prefix", "on-call", "non-call shift", false),
            ("dotted version keyword", "v2.0", "Shipping (v2.0) today.", true),
            ("dotted version rejects longer number", "v2.0", "Shipping v2.01 today.", false),
            ("apostrophe keyword", "don't", "DON'T push yet", true),
            ("trailing punctuation C++", "C++", "We write C++, Rust, and Go.", true),
            ("trailing punctuation C++ in parens", "C++", "Try (C++) here", true),
            ("trailing punctuation C++ rejects C++20", "C++", "Upgrade to C++20", false),
            ("trailing punctuation C++ rejects C+++", "C++", "Not C+++", false),
            ("trailing punctuation C++ rejects ObjC++", "C++", "Uses ObjC++", false),
            ("trailing punctuation C#", "C#", "Learn C#.", true),
            ("leading punctuation #1", "#1", "Priority #1!", true),
            ("leading punctuation #1 rejects #10", "#1", "Priority #10", false),
            ("leading punctuation #1 rejects ##1", "#1", "Heading ##1", false),
            ("leading punctuation .env", ".env", "Check .env file", true),
            ("leading punctuation .env rejects my.env", ".env", "Check my.env file", false),
            ("leading currency $100", "$100", "Costs ($100) total", true),
            // Accents and Unicode scripts.
            ("French acute accent case-insensitive", "café", "Meet at the CAFÉ!", true),
            ("accented word rejects plural", "café", "Two cafés nearby", false),
            ("accented word distinct from unaccented", "cafe", "Meet at the café", false),
            ("decomposed combining accent blocks bare word", "cafe", "Meet at the cafe\u{0301}", false),
            ("German umlaut case-insensitive", "über", "Über everything", true),
            ("diaeresis case-insensitive", "naïve", "That sounds NAÏVE.", true),
            ("German capital sharp s", "straße", "Down the STRAẞE.", true),
            ("Greek context-sensitive final sigma", "οδυσσευς", "ΟΔΥΣΣΕΥΣ, hello", true),
            ("Cyrillic case-insensitive", "привет", "ПРИВЕТ мир", true),
            ("CJK separated by punctuation", "東京", "「東京」での会議", true),
            // Markup: quotes, lists, links, code, mentions, emoji.
            ("matches inside blockquote", "deploy", "> Please deploy now", true),
            ("matches inside list item", "deploy", "- deploy service", true),
            ("matches link label", "status page", "Check <https://example.com/alert|the status page> now", true),
            ("skips link address", "alert", "Check <https://example.com/alert|the status page> now", false),
            ("skips bare URL", "deploy", "See https://deploy.example.com/run for info", false),
            ("bare URL breaks phrase", "see for", "see https://example.com for info", false),
            ("skips inline code", "deploy", "Run `deploy` in staging", false),
            ("inline code breaks phrase", "run in", "Run `deploy` in staging", false),
            ("skips fenced code block", "deploy", "```rust\nlet deploy = true;\n```", false),
            ("skips single-line fence", "deploy", "```deploy```", false),
            ("skips emoji short name", "deploy", "Ship it :deploy:", false),
            ("handles escaped angle brackets as readable text", "a < b", "Check a &lt; b today", true),
        ];

        for &(label, keyword, text, expected) in cases {
            let keywords = vec![keyword.to_owned()];
            let matched = matching_keyword(text, &keywords).is_some();
            assert_eq!(matched, expected, "case {label:?} (keyword={keyword:?}, text={text:?})");
        }

        // Mentions, channel links, and group mentions never leak UUID fragments and break surrounding phrases.
        let with_mention = format!("hello <@{member}> world");
        assert!(matching_keyword(&with_mention, &["hello world".into()]).is_none());
        assert!(matching_keyword(&with_mention, &["world".into()]).is_some());

        let with_channel = format!("see <#{channel}> now");
        assert!(matching_keyword(&with_channel, &["see now".into()]).is_none());

        let group = crate::GroupId::new();
        let with_group = format!("ask <!subteam^{group}> today");
        assert!(matching_keyword(&with_group, &["ask today".into()]).is_none());
        assert!(matching_keyword(&with_group, &["today".into()]).is_some());
    }

    /// Checks keyword normalization, deduplication, limits, and secret-free error messages.
    #[test]
    fn normalize_keywords_tidies_dedups_and_enforces_limits() {
        let normalized =
            normalize_keywords(&["  Deploy  ".into(), "deploy".into(), "prod   outage".into(), "PROD OUTAGE".into(), "C++".into()])
                .unwrap();
        assert_eq!(normalized, vec!["Deploy", "prod outage", "C++"]);

        // Empty keyword is rejected without echoing input.
        assert!(normalize_keywords(&["   ".into()]).is_err());

        // Control characters (newlines, tabs) are rejected without echoing the secret keyword.
        let err = normalize_keywords(&["secret-token\nline2".into()]).unwrap_err();
        assert!(!err.message.contains("secret-token"));

        // Overlong keyword is rejected without echoing the keyword text.
        let too_long = "é".repeat(MAX_KEYWORD_LEN + 1);
        let err = normalize_keywords(std::slice::from_ref(&too_long)).unwrap_err();
        assert!(!err.message.contains(&too_long));

        // Exact length limit succeeds.
        let exact_len = "é".repeat(MAX_KEYWORD_LEN);
        assert_eq!(normalize_keywords(std::slice::from_ref(&exact_len)).unwrap(), vec![exact_len]);

        // Too many keywords are rejected even if duplicates.
        let too_many = vec!["word".into(); MAX_KEYWORDS + 1];
        assert!(normalize_keywords(&too_many).is_err());
    }

    /// Ensures `Debug` formatting of `Preferences` and `Set` never exposes keyword text.
    #[test]
    fn debug_hides_keyword_values() {
        let secret_word = "super-secret-project-codename";
        let prefs = Preferences { keywords: vec![secret_word.into()], ..Preferences::default() };
        let prefs_dbg = format!("{prefs:?}");
        assert!(!prefs_dbg.contains(secret_word), "Preferences Debug leaked keyword: {prefs_dbg}");
        assert!(prefs_dbg.contains("keywords_count: 1"));

        let set = Set { keywords: Some(vec![secret_word.into()]), ..Set::default() };
        let set_dbg = format!("{set:?}");
        assert!(!set_dbg.contains(secret_word), "Set Debug leaked keyword: {set_dbg}");
        assert!(set_dbg.contains("keywords_count: Some(1)"));
    }

    /// Verifies default values and serde backward compatibility for empty JSON objects.
    #[test]
    fn defaults_match_slack_and_deserialize_from_empty_json() {
        let prefs: Preferences = serde_json::from_str("{}").unwrap();
        assert_eq!(prefs, Preferences::default());
        assert_eq!(prefs.level, Level::Mentions);
        assert!(prefs.thread_replies);
        assert!(prefs.keywords.is_empty());
        assert!(prefs.show_preview);
        assert!(prefs.sound);

        let ov: ChannelOverride = serde_json::from_str("{}").unwrap();
        assert_eq!(ov, ChannelOverride::default());
        assert_eq!(ov.level, ChannelLevel::Default);
        assert!(ov.mention_everyone);
    }
}
