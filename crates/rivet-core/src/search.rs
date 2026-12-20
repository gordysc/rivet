//! Finding messages, files, channels and people.
//!
//! [`Query::parse`] reads the search bar's text into words, phrases and filters so clients can
//! show filters as chips and format them back with [`Display`](fmt::Display). Parsing never fails:
//! anything that isn't a recognised filter is searched for as words.

use std::fmt;

use jiff::civil::Date;
use serde::{Deserialize, Serialize};

use crate::canvas::CanvasSummary;
use crate::channel::Channel;
use crate::file::File;
use crate::member::Member;
use crate::message::Message;
use crate::{EventSeq, MessageId, markup, method};

/// The longest search query, in characters.
pub const MAX_QUERY: usize = 500;
/// The most words, phrases and exclusions in one query.
pub const MAX_TERMS: usize = 20;
/// The most filters in one query.
pub const MAX_FILTERS: usize = 20;
/// The default number of messages on one page of search results.
pub const DEFAULT_PAGE: u16 = 20;
/// The most messages one page of search results holds.
pub const MAX_PAGE: u16 = 50;
/// The default number of channels or people returned by [`Quick`].
pub const DEFAULT_QUICK_PAGE: u16 = 10;
/// The most channels or people returned by [`Quick`].
pub const MAX_QUICK_PAGE: u16 = 25;

/// A parsed search query, split into terms and filters so clients can show filters as chips.
///
/// Parsing never fails: anything that isn't a recognised filter is kept in [`words`](Self::words).
/// Formatting a query with [`Display`](fmt::Display) produces text that parses back to the same
/// query.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Query {
    /// Words to match.
    pub words: Vec<String>,
    /// Quoted phrases to match in order.
    pub phrases: Vec<String>,
    /// Words or phrases that must not appear (`-word`, `-"two words"`).
    pub excluded: Vec<String>,
    /// Authors to limit results to (`from:@name`, `from:me`).
    pub from: Vec<AuthorFilter>,
    /// Channels or direct messages to limit results to (`in:#channel`, `in:@name`).
    #[serde(rename = "in")]
    pub r#in: Vec<InFilter>,
    /// Only messages sent before this day (`before:`).
    pub before: Option<Day>,
    /// Only messages sent after this day (`after:`).
    pub after: Option<Day>,
    /// Only messages sent on this day (`on:`).
    pub on: Option<Day>,
    /// Things the message must carry (`has:link`, `has:reaction`, `has:file`, `has::emoji:`).
    pub has: Vec<Has>,
    /// Properties of the message (`is:thread`).
    pub is: Vec<Is>,
}

/// Who sent the message: `from:me` or `from:@name`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthorFilter {
    /// The caller (`from:me`).
    Me,
    /// A member matched by display name (`from:@name`).
    Member {
        /// The display name or prefix, without `@`.
        name: String,
    },
}

/// Where the message was sent: `in:#channel` or `in:@name`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InFilter {
    /// A channel matched by name (`in:#channel`).
    Channel {
        /// The channel name or prefix, without `#`.
        name: String,
    },
    /// The direct message with one person (`in:@name`).
    Direct {
        /// The other person's display name or prefix, without `@`.
        name: String,
    },
}

/// A day in the caller's time zone, for `before:`, `after:` and `on:`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Day {
    /// Today in the caller's time zone.
    Today,
    /// Yesterday in the caller's time zone.
    Yesterday,
    /// A calendar date (`YYYY-MM-DD`).
    Date(Date),
}

/// Something a message must have (`has:`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Has {
    /// At least one web or mail link (`has:link`).
    Link,
    /// At least one reaction of any kind (`has:reaction`).
    Reaction,
    /// At least one attached file (`has:file`).
    File,
    /// A reaction with this emoji's short name (`has::emoji:`).
    Emoji(String),
}

/// A property of a message (`is:`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Is {
    /// A reply in a thread, or a message that has replies (`is:thread`).
    Thread,
}

impl Query {
    /// Parses a search query in linear time. Never fails: anything that isn't a recognised filter
    /// is kept in [`words`](Self::words).
    #[must_use]
    pub fn parse(input: &str) -> Self {
        let mut query = Self::default();
        let mut at = 0;

        while at < input.len() {
            let rest = &input[at..];
            let trimmed = rest.trim_start();
            at += rest.len() - trimmed.len();
            if at >= input.len() {
                break;
            }
            let rest = &input[at..];

            if rest.starts_with('"') {
                let (text, consumed) = read_quoted(rest);
                if !text.is_empty() {
                    query.phrases.push(text);
                }
                at += consumed;
                continue;
            }

            if rest.starts_with("-\"") {
                let (text, consumed) = read_quoted(&rest[1..]);
                if !text.is_empty() {
                    query.excluded.push(text);
                }
                at += 1 + consumed;
                continue;
            }

            if let Some(consumed) = parse_filter(rest, &mut query) {
                at += consumed;
                continue;
            }

            let consumed = token_len(rest);
            let token = &rest[..consumed];
            if let Some(word) = token.strip_prefix('-').filter(|w| !w.is_empty()) {
                query.excluded.push(word.to_owned());
            } else {
                query.words.push(token.to_owned());
            }
            at += consumed;
        }

        query
    }

    /// Whether the query has neither text terms nor filters.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.term_count() == 0 && self.filter_count() == 0
    }

    /// Total number of words, phrases and exclusions.
    #[must_use]
    pub fn term_count(&self) -> usize {
        self.words.len() + self.phrases.len() + self.excluded.len()
    }

    /// Total number of filters across all kinds.
    #[must_use]
    pub fn filter_count(&self) -> usize {
        self.from.len()
            + self.r#in.len()
            + usize::from(self.before.is_some())
            + usize::from(self.after.is_some())
            + usize::from(self.on.is_some())
            + self.has.len()
            + self.is.len()
    }
}

impl fmt::Display for Day {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Today => f.write_str("today"),
            Self::Yesterday => f.write_str("yesterday"),
            Self::Date(date) => write!(f, "{date}"),
        }
    }
}

impl fmt::Display for AuthorFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Me => f.write_str("from:me"),
            Self::Member { name } => {
                f.write_str("from:@")?;
                write_value(f, name)
            }
        }
    }
}

impl fmt::Display for InFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Channel { name } => {
                f.write_str("in:#")?;
                write_value(f, name)
            }
            Self::Direct { name } => {
                f.write_str("in:@")?;
                write_value(f, name)
            }
        }
    }
}

impl fmt::Display for Has {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Link => f.write_str("has:link"),
            Self::Reaction => f.write_str("has:reaction"),
            Self::File => f.write_str("has:file"),
            Self::Emoji(emoji) => write!(f, "has::{emoji}:"),
        }
    }
}

impl fmt::Display for Is {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Thread => f.write_str("is:thread"),
        }
    }
}

impl fmt::Display for Query {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        let mut sep = |f: &mut fmt::Formatter<'_>| -> fmt::Result {
            if first {
                first = false;
                Ok(())
            } else {
                f.write_str(" ")
            }
        };

        for filter in &self.from {
            sep(f)?;
            write!(f, "{filter}")?;
        }
        for filter in &self.r#in {
            sep(f)?;
            write!(f, "{filter}")?;
        }
        if let Some(day) = self.before {
            sep(f)?;
            write!(f, "before:{day}")?;
        }
        if let Some(day) = self.after {
            sep(f)?;
            write!(f, "after:{day}")?;
        }
        if let Some(day) = self.on {
            sep(f)?;
            write!(f, "on:{day}")?;
        }
        for has in &self.has {
            sep(f)?;
            write!(f, "{has}")?;
        }
        for is in &self.is {
            sep(f)?;
            write!(f, "{is}")?;
        }
        for word in &self.words {
            sep(f)?;
            f.write_str(word)?;
        }
        for phrase in &self.phrases {
            sep(f)?;
            write_quoted(f, phrase)?;
        }
        for excluded in &self.excluded {
            sep(f)?;
            f.write_str("-")?;
            write_value(f, excluded)?;
        }
        Ok(())
    }
}

/// Writes `value` quoted when it contains whitespace, quotes or backslashes.
fn write_value(f: &mut fmt::Formatter<'_>, value: &str) -> fmt::Result {
    if value.chars().any(|c| c.is_whitespace() || c == '"' || c == '\\') { write_quoted(f, value) } else { f.write_str(value) }
}

/// Writes `value` inside double quotes, escaping backslashes and quotes.
fn write_quoted(f: &mut fmt::Formatter<'_>, value: &str) -> fmt::Result {
    f.write_str("\"")?;
    for c in value.chars() {
        if c == '\\' || c == '"' {
            f.write_str("\\")?;
        }
        write!(f, "{c}")?;
    }
    f.write_str("\"")
}

/// Reads a `"…"` string starting at byte 0 of `src`, returning its unescaped content and the bytes
/// consumed. An unclosed quote runs to the end of `src`.
fn read_quoted(src: &str) -> (String, usize) {
    let mut out = String::new();
    let mut chars = src.char_indices().skip(1);
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return (out, i + 1),
            '\\' => match chars.next() {
                Some((_, next)) => out.push(next),
                None => out.push('\\'),
            },
            _ => out.push(c),
        }
    }
    (out, src.len())
}

/// Byte length until the next whitespace character.
fn token_len(src: &str) -> usize {
    src.find(char::is_whitespace).unwrap_or(src.len())
}

/// Reads a filter value: either a quoted string or up to the next whitespace.
fn read_filter_value(src: &str) -> (String, usize) {
    if src.starts_with('"') {
        read_quoted(src)
    } else {
        let len = token_len(src);
        (src[..len].to_owned(), len)
    }
}

/// Tries to parse a `key:value` filter at the start of `src`. Returns bytes consumed when a
/// recognised filter was parsed; returns `None` to fall back to a word.
fn parse_filter(src: &str, query: &mut Query) -> Option<usize> {
    let colon = src.find(|c: char| c == ':' || c.is_whitespace())?;
    if !src[colon..].starts_with(':') {
        return None;
    }
    let key = &src[..colon];
    let after = &src[colon + 1..];
    let prefix = colon + 1;

    if key.eq_ignore_ascii_case("from") {
        let (has_at, rest) = match after.strip_prefix('@') {
            Some(r) => (true, r),
            None => (false, after),
        };
        let (value, len) = read_filter_value(rest);
        if value.is_empty() {
            return None;
        }
        let filter = if !has_at && value.eq_ignore_ascii_case("me") { AuthorFilter::Me } else { AuthorFilter::Member { name: value } };
        if !query.from.contains(&filter) {
            query.from.push(filter);
        }
        return Some(prefix + usize::from(has_at) + len);
    }

    if key.eq_ignore_ascii_case("in") {
        let (is_direct, prefix_bytes, rest) = if let Some(r) = after.strip_prefix('#') {
            (false, 1, r)
        } else if let Some(r) = after.strip_prefix('@') {
            (true, 1, r)
        } else {
            (false, 0, after)
        };
        let (value, len) = read_filter_value(rest);
        if value.is_empty() {
            return None;
        }
        let filter = if is_direct { InFilter::Direct { name: value } } else { InFilter::Channel { name: value } };
        if !query.r#in.contains(&filter) {
            query.r#in.push(filter);
        }
        return Some(prefix + prefix_bytes + len);
    }

    if key.eq_ignore_ascii_case("before") || key.eq_ignore_ascii_case("after") || key.eq_ignore_ascii_case("on") {
        let len = token_len(after);
        let day = parse_day(&after[..len])?;
        if key.eq_ignore_ascii_case("before") {
            query.before = Some(day);
        } else if key.eq_ignore_ascii_case("after") {
            query.after = Some(day);
        } else {
            query.on = Some(day);
        }
        return Some(prefix + len);
    }

    if key.eq_ignore_ascii_case("has") {
        let len = token_len(after);
        let has = parse_has(&after[..len])?;
        if !query.has.contains(&has) {
            query.has.push(has);
        }
        return Some(prefix + len);
    }

    if key.eq_ignore_ascii_case("is") {
        let len = token_len(after);
        if after[..len].eq_ignore_ascii_case("thread") {
            if !query.is.contains(&Is::Thread) {
                query.is.push(Is::Thread);
            }
            return Some(prefix + len);
        }
        return None;
    }

    None
}

/// Parses `today`, `yesterday`, or an ISO `YYYY-MM-DD` calendar date.
fn parse_day(raw: &str) -> Option<Day> {
    if raw.eq_ignore_ascii_case("today") {
        return Some(Day::Today);
    }
    if raw.eq_ignore_ascii_case("yesterday") {
        return Some(Day::Yesterday);
    }
    if raw.len() == 10 && raw.as_bytes()[4] == b'-' && raw.as_bytes()[7] == b'-' {
        return raw.parse::<Date>().ok().map(Day::Date);
    }
    None
}

/// Parses the value of a `has:` filter (`link`, `reaction`, `file`, or `:emoji:`).
fn parse_has(raw: &str) -> Option<Has> {
    if raw.eq_ignore_ascii_case("link") {
        return Some(Has::Link);
    }
    if raw.eq_ignore_ascii_case("reaction") {
        return Some(Has::Reaction);
    }
    if raw.eq_ignore_ascii_case("file") {
        return Some(Has::File);
    }
    let inner = raw.strip_prefix(':')?.strip_suffix(':')?;
    let name = inner.to_ascii_lowercase();
    if !name.starts_with(':') && !name.ends_with(':') && markup::is_emoji_name(&name) {
        return Some(Has::Emoji(name));
    }
    None
}

/// How message search results are ordered.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sort {
    /// Best matches first, newest breaking ties.
    #[default]
    Relevance,
    /// Newest messages first.
    Newest,
}

/// Finds messages the caller may read.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Messages {
    /// The search query, read by [`Query::parse`]. Up to [`MAX_QUERY`] characters.
    pub query: String,
    /// An IANA time zone name such as `Europe/London`, used for `today`, `yesterday` and dates.
    /// Defaults to `UTC` when omitted.
    #[serde(default)]
    pub zone: Option<String>,
    /// How to order matches.
    #[serde(default)]
    pub sort: Sort,
    /// Where the last page stopped: [`MessagesOutput::next`] from an earlier call.
    #[serde(default)]
    pub after: Option<String>,
    /// Up to [`MAX_PAGE`]. Defaults to [`DEFAULT_PAGE`] when omitted.
    #[serde(default)]
    pub limit: Option<u16>,
}
method!(Messages, "search.messages", bot: MessagesRead => MessagesOutput);

/// A page of matching messages.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessagesOutput {
    /// The matches on this page.
    pub hits: Vec<MessageHit>,
    /// Ask with this as [`Messages::after`] for the next page. `None` at the end.
    pub next: Option<String>,
}

/// One matching message, with its channel and a plain-text preview.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessageHit {
    /// The message.
    pub message: Message,
    /// The channel it was posted in.
    pub channel: Channel,
    /// Plain text around the match, with byte ranges to highlight.
    pub excerpt: Excerpt,
}

/// Plain text from a message, with the matching parts marked.
///
/// Never contains markup to interpret: render [`text`](Self::text) literally and highlight each
/// [`Highlight`] range.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Excerpt {
    /// Plain text around the match.
    pub text: String,
    /// Sorted, non-overlapping UTF-8 byte ranges in [`text`](Self::text) on character boundaries.
    pub highlights: Vec<Highlight>,
}

/// A UTF-8 byte range in [`Excerpt::text`] to highlight.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Highlight {
    /// First byte, inclusive, on a character boundary.
    pub start: usize,
    /// Last byte, exclusive, on a character boundary.
    pub end: usize,
}

/// Finds shared files by name in channels the caller may read.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Files {
    /// The search query, read by [`Query::parse`]. Up to [`MAX_QUERY`] characters.
    pub query: String,
    /// An IANA time zone name such as `Europe/London`, used for `today`, `yesterday` and dates.
    /// Defaults to `UTC` when omitted.
    #[serde(default)]
    pub zone: Option<String>,
    /// How to order matches.
    #[serde(default)]
    pub sort: Sort,
    /// Where the last page stopped: [`FilesOutput::next`] from an earlier call.
    #[serde(default)]
    pub after: Option<String>,
    /// Up to [`MAX_PAGE`]. Defaults to [`DEFAULT_PAGE`] when omitted.
    #[serde(default)]
    pub limit: Option<u16>,
}
method!(Files, "search.files", bot: FilesRead => FilesOutput);

/// A page of matching shared files.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FilesOutput {
    /// The matching files on this page.
    pub hits: Vec<FileHit>,
    /// Ask with this as [`Files::after`] for the next page. `None` at the end.
    pub next: Option<String>,
}

/// One matching shared file, with the channel and message where it was shared.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileHit {
    /// The file.
    pub file: File,
    /// The channel it was shared in.
    pub channel: Channel,
    /// The message it was attached to.
    pub message: MessageId,
    /// Thread root message ID when the file was shared in a thread reply, or `None` for a channel message.
    #[serde(default)]
    pub thread: Option<MessageId>,
    /// Workspace event sequence of [`message`](Self::message), so clients can jump directly around
    /// older messages instead of loading only the latest page.
    #[serde(default)]
    pub seq: Option<EventSeq>,
    /// Plain filename with byte ranges to highlight.
    pub excerpt: Excerpt,
}

/// Finds channels and people for the quick switcher.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Quick {
    /// What the person typed. Up to [`MAX_QUERY`] characters.
    pub text: String,
    /// Maximum results of each kind (channels and people), up to [`MAX_QUICK_PAGE`]. Defaults to
    /// [`DEFAULT_QUICK_PAGE`].
    #[serde(default)]
    pub limit: Option<u16>,
}
method!(Quick, "search.quick" => QuickOutput);

/// Matches for the quick switcher, best first.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuickOutput {
    /// Matching channels the caller may see, joined ones above others.
    pub channels: Vec<QuickChannel>,
    /// Matching active people the caller may see.
    pub members: Vec<Member>,
}

/// A channel in quick-switcher results.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuickChannel {
    /// The channel.
    pub channel: Channel,
    /// Whether the caller is in it.
    pub joined: bool,
}

/// Finds canvases the caller may read by title and block text.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Canvases {
    /// The search query, read by [`Query::parse`]. Up to [`MAX_QUERY`] characters.
    pub query: String,
    /// An IANA time zone name such as `Europe/London`, used for `today`, `yesterday` and dates.
    /// Defaults to `UTC` when omitted.
    #[serde(default)]
    pub zone: Option<String>,
    /// How to order matches.
    #[serde(default)]
    pub sort: Sort,
    /// Where the last page stopped: [`CanvasesOutput::next`] from an earlier call.
    #[serde(default)]
    pub after: Option<String>,
    /// Up to [`MAX_PAGE`]. Defaults to [`DEFAULT_PAGE`] when omitted.
    #[serde(default)]
    pub limit: Option<u16>,
}
method!(Canvases, "search.canvases" => CanvasesOutput);

/// A page of matching canvases.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasesOutput {
    /// The matching canvases on this page.
    pub hits: Vec<CanvasHit>,
    /// Ask with this as [`Canvases::after`] for the next page. `None` at the end.
    pub next: Option<String>,
}

/// One matching canvas, with a plain-text excerpt around the match.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasHit {
    /// The canvas metadata.
    pub canvas: CanvasSummary,
    /// Plain text from the title or body around the match, with byte ranges to highlight.
    pub excerpt: Excerpt,
}

/// Unit tests for search query parsing and formatting.
#[cfg(test)]
mod tests {
    use super::*;

    /// Every recognised filter kind, phrase and exclusion parses into its structured field.
    #[test]
    fn parses_every_filter_and_term() {
        let q = Query::parse(
            r#"from:@ada from:me in:#design-crit in:@bob before:2026-06-10 after:yesterday on:today has:link has:reaction has:file has::rocket: has::wave::skin-tone-3: is:thread deploy "release notes" -draft -"out of office""#,
        );
        assert_eq!(q.from, [AuthorFilter::Member { name: "ada".into() }, AuthorFilter::Me]);
        assert_eq!(q.r#in, [InFilter::Channel { name: "design-crit".into() }, InFilter::Direct { name: "bob".into() }]);
        assert_eq!(q.before, Some(Day::Date(Date::constant(2026, 6, 10))));
        assert_eq!(q.after, Some(Day::Yesterday));
        assert_eq!(q.on, Some(Day::Today));
        assert_eq!(q.has, [Has::Link, Has::Reaction, Has::File, Has::Emoji("rocket".into()), Has::Emoji("wave::skin-tone-3".into())]);
        assert_eq!(q.is, [Is::Thread]);
        assert_eq!(q.words, ["deploy"]);
        assert_eq!(q.phrases, ["release notes"]);
        assert_eq!(q.excluded, ["draft", "out of office"]);
    }

    /// Empty or unknown filter tokens are kept as plain search words.
    #[test]
    fn unknown_filters_and_edge_tokens_become_words() {
        let q = Query::parse(
            r#"from: from:@ in: in:# in:@ before:soon on:2026-02-30 after:2026-6-1 has:magic has:: has::: is:pinned - "" -"""#,
        );
        assert_eq!(
            q.words,
            [
                "from:",
                "from:@",
                "in:",
                "in:#",
                "in:@",
                "before:soon",
                "on:2026-02-30",
                "after:2026-6-1",
                "has:magic",
                "has::",
                "has:::",
                "is:pinned",
                "-"
            ]
        );
        assert!(q.from.is_empty() && q.r#in.is_empty() && q.before.is_none() && q.after.is_none() && q.on.is_none());
        assert!(q.has.is_empty() && q.is.is_empty() && q.phrases.is_empty() && q.excluded.is_empty());
    }

    /// Quoted names, escapes, dates and mixed-case filters round-trip through `Display`.
    #[test]
    fn quoted_names_and_escapes_round_trip() {
        let samples = [
            "",
            "hello world",
            r#"from:@"Ada Lovelace" in:@bob in:#general "say \"hi\"" -draft -"two words""#,
            "from:me before:2026-06-01 after:yesterday on:today has:link has:reaction has:file has::thumbs_up: is:thread café 東京",
            r#"from: in:# before:nope has:: - "unclosed phrase"#,
            r#""a \\ b" -foo --"#,
            "FROM:ME IN:#General HAS:LINK IS:THREAD BEFORE:TODAY",
            "from:ada in:general",
            "from:@me",
        ];
        for sample in samples {
            let parsed = Query::parse(sample);
            let rendered = parsed.to_string();
            let reparsed = Query::parse(&rendered);
            assert_eq!(reparsed, parsed, "round-trip failed for {sample:?} -> {rendered:?}");
        }
    }

    /// `from:@me` searches a display name `"me"` while `from:me` refers to the caller.
    #[test]
    fn from_at_me_stays_a_display_name() {
        let q = Query::parse("from:@me from:me");
        assert_eq!(q.from, [AuthorFilter::Member { name: "me".into() }, AuthorFilter::Me]);
        assert_eq!(q.to_string(), "from:@me from:me");
    }

    /// Pathological inputs with repeated quotes, escapes or colons parse in linear time.
    #[test]
    fn hostile_queries_parse_in_linear_time() {
        let started = std::time::Instant::now();
        for hostile in ["\"", "-\"", "from:@", "in:#", "has::", "before:", "\\\"", "a:b ", "--- "] {
            let _ = Query::parse(&hostile.repeat(200_000 / hostile.len()));
        }
        let _ = Query::parse(&format!("\"{}", "\\".repeat(200_000)));
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "took {:?}", started.elapsed());
    }

    /// Older servers that omit `thread` and `seq` on [`FileHit`] still deserialize cleanly.
    #[test]
    fn file_hit_deserializes_without_thread_or_seq() {
        let hit = FileHit {
            file: File {
                id: crate::FileId::new(),
                name: "spec.pdf".into(),
                size: 128,
                media_type: "application/pdf".into(),
                kind: crate::file::FileKind::Pdf,
                width: None,
                height: None,
                has_thumbnail: false,
                uploaded_by: crate::samples::member().id,
                created_at: jiff::Timestamp::UNIX_EPOCH,
            },
            channel: crate::samples::channel(),
            message: crate::MessageId::new(),
            thread: None,
            seq: None,
            excerpt: Excerpt { text: "spec.pdf".into(), highlights: Vec::new() },
        };
        let mut value = serde_json::to_value(&hit).unwrap();
        let obj = value.as_object_mut().unwrap();
        obj.remove("thread");
        obj.remove("seq");
        let decoded: FileHit = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, hit);
    }
}
