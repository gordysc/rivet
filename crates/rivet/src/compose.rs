//! Message composition logic without UI: formatting, list continuation, suggestions and markup.
//!
//! Everything here operates on plain text, [`TextEdit`] values and [`Store`] lookups so unit tests
//! can cover formatting toggles, character-boundary safety, suggestion ranking and `mrkdwn`
//! round-trips without opening a window.

use std::ops::Range;
use std::sync::OnceLock;

use rivet_client::store::{ResolvedEmoji, Store};
use rivet_core::channel::ChannelKind;
use rivet_core::markup::Reach;
use rivet_core::{ChannelId, EmojiId, GroupId, MemberId, MessageId};
use rune::{Chord, Color, KeyEvent, KeyPlatform, Span, TextEdit, Tx};
use tokio::sync::oneshot;

use crate::app::Place;
use crate::link;
use crate::preferences::EmojiSkinTone;
use crate::providers::Provider;
use crate::refine::Masked;
use crate::ui::emoji;
use crate::ui::markup::Names;

/// Maximum number of suggestions shown in the popup at once.
pub const MAX_SUGGESTIONS: usize = 20;
/// Maximum character length of a `@` mention query before the popup stops matching.
const MAX_MENTION_QUERY: usize = 32;

/// One formatting action on the composer toolbar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    /// `*bold*`
    Bold,
    /// `_italic_`
    Italic,
    /// `~strikethrough~`
    Strike,
    /// `<https://example.com|label>`
    Link,
    /// `1. item`
    OrderedList,
    /// `- item`
    BulletedList,
    /// `> quote`
    Quote,
    /// `` `code` ``
    Code,
    /// Fenced code block.
    CodeBlock,
}

impl Format {
    /// Every formatting action in toolbar order.
    pub const ALL: [Self; 9] = [
        Self::Bold,
        Self::Italic,
        Self::Strike,
        Self::Link,
        Self::OrderedList,
        Self::BulletedList,
        Self::Quote,
        Self::Code,
        Self::CodeBlock,
    ];

    /// Short stable identifier used in element keys.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Bold => "bold",
            Self::Italic => "italic",
            Self::Strike => "strike",
            Self::Link => "link",
            Self::OrderedList => "ordered",
            Self::BulletedList => "bulleted",
            Self::Quote => "quote",
            Self::Code => "code",
            Self::CodeBlock => "code-block",
        }
    }

    /// Plain accessible name shown in tooltips.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Bold => "Bold",
            Self::Italic => "Italic",
            Self::Strike => "Strikethrough",
            Self::Link => "Link",
            Self::OrderedList => "Ordered list",
            Self::BulletedList => "Bulleted list",
            Self::Quote => "Blockquote",
            Self::Code => "Code",
            Self::CodeBlock => "Code block",
        }
    }

    /// Slack keyboard shortcut for this format, taken from [`crate::shortcuts::SHORTCUTS`].
    #[must_use]
    pub const fn shortcut(self) -> Chord {
        crate::shortcuts::format_chord(self)
    }

    /// Tooltip showing the action name and the current platform's shortcut.
    #[must_use]
    pub fn tooltip(self) -> String {
        format!("{} ({})", self.label(), self.shortcut().label())
    }

    /// Matches a live keyboard event against all formatting shortcuts using the active keyboard
    /// layout.
    #[must_use]
    pub fn from_key_event(event: &KeyEvent, tx: &Tx) -> Option<Self> {
        Self::ALL.into_iter().find(|format| format.shortcut().matches_tx(event, tx))
    }

    /// Matches a keyboard event on an explicit `platform`, used in platform-independent unit tests.
    #[must_use]
    pub fn from_key_event_on(event: &KeyEvent, platform: KeyPlatform) -> Option<Self> {
        Self::ALL.into_iter().find(|format| format.shortcut().matches_on(event, platform))
    }

    /// Single-character inline marker for inline formats, or `None` for block formats and links.
    const fn inline_marker(self) -> Option<char> {
        match self {
            Self::Bold => Some('*'),
            Self::Italic => Some('_'),
            Self::Strike => Some('~'),
            Self::Code => Some('`'),
            Self::Link | Self::OrderedList | Self::BulletedList | Self::Quote | Self::CodeBlock => None,
        }
    }
}

/// Which formatting controls apply at the composer's current selection or caret.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActiveFormats {
    /// Caret or selection is inside `*...*`.
    pub bold: bool,
    /// Caret or selection is inside `_..._`.
    pub italic: bool,
    /// Caret or selection is inside `~...~`.
    pub strike: bool,
    /// Caret or selection is inside `<url>` or `<url|label>`.
    pub link: bool,
    /// All selected lines are ordered list items.
    pub ordered_list: bool,
    /// All selected lines are bulleted list items.
    pub bulleted_list: bool,
    /// All selected lines are quoted.
    pub quote: bool,
    /// Caret or selection is inside `` `...` ``.
    pub code: bool,
    /// Caret or selection is inside a fenced code block.
    pub code_block: bool,
}

impl ActiveFormats {
    /// Whether `format` is currently active.
    #[must_use]
    pub const fn is_active(self, format: Format) -> bool {
        match format {
            Format::Bold => self.bold,
            Format::Italic => self.italic,
            Format::Strike => self.strike,
            Format::Link => self.link,
            Format::OrderedList => self.ordered_list,
            Format::BulletedList => self.bulleted_list,
            Format::Quote => self.quote,
            Format::Code => self.code,
            Format::CodeBlock => self.code_block,
        }
    }
}

/// A parsed `<url>` or `<url|label>` link inside a composer's text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkSpan {
    /// Byte range covering the whole `<...>` entity in `edit.text`.
    pub range: Range<usize>,
    /// The link target address.
    pub url: String,
    /// Optional display label after `|`.
    pub label: Option<String>,
}

/// Which composer a UI action targets: a channel or thread draft, or the inline message editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ComposerTarget {
    /// A channel or thread composer.
    Place(Place),
    /// The inline editor over an existing message.
    Edit,
}

/// State of the inline link form inside a composer.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkEditor {
    /// Byte range in the composer's text to replace when the link is applied.
    pub range: Range<usize>,
    /// Composer text when the link form opened, used to detect stale ranges before applying.
    pub snapshot: String,
    /// Optional display label for the link.
    pub label: TextEdit,
    /// Target URL (`https://`, `http://`, or `mailto:`).
    pub url: TextEdit,
    /// Validation error when the entered address is empty or unsafe.
    pub error: Option<String>,
}

/// Interactive state for the `@`, `#`, and `:` suggestion popup.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SuggestionState {
    /// Index of the highlighted suggestion in the current candidate list.
    pub active: usize,
    /// Trigger start byte that the user explicitly dismissed with Escape.
    pub dismissed_at: Option<usize>,
    /// Last seen `(trigger_start, query)` so `active` resets to 0 when the query changes.
    pub last_query: Option<(usize, String)>,
}

impl SuggestionState {
    /// Synchronizes highlight and dismissal state with the latest detected `trigger`.
    pub fn sync(&mut self, trigger: Option<&Trigger>, count: usize) {
        let Some(trigger) = trigger else {
            self.active = 0;
            self.dismissed_at = None;
            self.last_query = None;
            return;
        };
        if self.dismissed_at.is_some_and(|start| start != trigger.range.start) {
            self.dismissed_at = None;
        }
        let current = (trigger.range.start, trigger.query.clone());
        if self.last_query.as_ref() != Some(&current) {
            self.active = 0;
            self.last_query = Some(current);
        }
        if count == 0 {
            self.active = 0;
        } else if self.active >= count {
            self.active = count - 1;
        }
    }

    /// Whether the popup is suppressed for `trigger` because the user closed it with Escape.
    #[must_use]
    pub fn is_dismissed(&self, trigger: &Trigger) -> bool {
        self.dismissed_at == Some(trigger.range.start)
    }

    /// Closes the popup for the active trigger without modifying the draft text.
    pub fn dismiss(&mut self, trigger: &Trigger) {
        self.dismissed_at = Some(trigger.range.start);
    }

    /// Moves the highlight up or down across `count` items, wrapping around the ends.
    pub fn step(&mut self, delta: isize, count: usize) {
        if count == 0 {
            self.active = 0;
            return;
        }
        let len = isize::try_from(count).unwrap_or(1);
        let cur = isize::try_from(self.active.min(count - 1)).unwrap_or(0);
        self.active = usize::try_from((cur + delta).rem_euclid(len)).unwrap_or(0);
    }
}

/// Per-composer UI state kept alongside each draft or inline editor.
///
/// It isn't `Clone`, because it can own a request to a provider that stops when it's dropped.
#[derive(Debug, Default)]
pub struct ComposerState {
    /// Suggestion popup navigation and dismissal state.
    pub suggestions: SuggestionState,
    /// Open inline link editor, if the user clicked Link or pressed its shortcut.
    pub link: Option<LinkEditor>,
    /// The request that is refining this draft, while one is running.
    pub refining: Option<Refining>,
    /// Who refined this draft, until it changes again or the person undoes it.
    pub refined: Option<Provider>,
}

/// How tall the parts of a composer were when they were last laid out, in points. 0 before that.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ComposerLayout {
    /// The formatting toolbar and the link form.
    pub top: f32,
    /// The writing area.
    pub field: f32,
    /// The attached files, and the row with the Send button.
    pub bottom: f32,
}

/// The sizes of the composers on the page.
///
/// They belong to the box on the page and not to a conversation. Another conversation in the same
/// box with the same sizes isn't laid out again, so nothing would measure it.
#[derive(Clone, Copy, Debug, Default)]
pub struct ComposerLayouts {
    /// The channel's composer.
    channel: ComposerLayout,
    /// The thread's composer.
    thread: ComposerLayout,
}

impl ComposerLayouts {
    /// The sizes of the box that shows `place`.
    #[must_use]
    pub const fn of(&self, place: Place) -> ComposerLayout {
        if place.thread.is_some() { self.thread } else { self.channel }
    }

    /// The sizes of the box that shows `place`, to change them.
    pub const fn of_mut(&mut self, place: Place) -> &mut ComposerLayout {
        if place.thread.is_some() { &mut self.thread } else { &mut self.channel }
    }
}

/// A drag on the edge of a composer, from its press to its release.
///
/// [`App`](crate::app::App) holds it and not [`ComposerState`], because sending the message during
/// the drag removes that state.
#[derive(Clone, Copy, Debug)]
pub struct Resizing {
    /// The conversation whose composer is dragged.
    pub place: Place,
    /// The writing area's height in points when the drag began.
    pub from: f32,
    /// The saved height before the drag, put back if the drag is cancelled.
    pub before: Option<u16>,
    /// Whether the pointer has gone far enough to be a drag and not a click.
    pub moved: bool,
}

/// A request to a provider to refine a draft. Dropping it stops the request.
#[derive(Debug)]
pub struct Refining {
    /// Tells its answer from the answer to an earlier request.
    pub id: u64,
    /// Who was asked.
    pub provider: Provider,
    /// What the provider's answer is turned back into a draft with.
    pub masked: Masked,
    /// The draft's markup when the request started. The answer is used only while it's the same.
    pub before: String,
    /// Never sends anything. The request watches the other end, and stops when this is dropped.
    pub cancel: oneshot::Sender<()>,
}

/// State of a message being edited in place.
#[derive(Debug)]
pub struct Editing {
    /// Monotonic identifier for this edit session, distinguishing it from earlier saves.
    pub session: u64,
    /// The message being edited.
    pub message: MessageId,
    /// The channel or thread where the message lives, so focus returns there on finish or cancel.
    pub place: Place,
    /// The editable text and mention pills.
    pub edit: TextEdit,
    /// Canonical trimmed `mrkdwn` currently saved on the server, so an unchanged save sends nothing.
    pub original_markup: String,
    /// Raw `mrkdwn` snapshot submitted by the in-flight `messages.edit` call, if one is running.
    pub submitted: Option<String>,
    /// Whether a `messages.edit` request is currently in flight.
    pub saving: bool,
    /// Why the last save attempt failed, displayed while keeping the edited text.
    pub error: Option<String>,
    /// Toolbar link form and suggestion popup state for this inline editor.
    pub ui: ComposerState,
}

/// What kind of autocomplete trigger the caret is currently typing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerKind {
    /// A slash at the start of a draft.
    Command,
    /// `@` for members, `@channel`, and `@here`.
    Mention,
    /// `#` for channels.
    Channel,
    /// `:` for emoji shortcodes.
    Emoji,
}

/// An active suggestion trigger at the caret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trigger {
    /// Which popup kind is active.
    pub kind: TriggerKind,
    /// Byte range from the trigger character through the caret.
    pub range: Range<usize>,
    /// Text typed after the trigger character.
    pub query: String,
}

/// One candidate row in the composer's suggestion popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Suggestion {
    /// A local or workspace app command.
    Command(rivet_core::commands::AvailableCommand),
    /// A workspace member mentioned with `@`.
    Member {
        /// Member ID written into `<@id>` on send.
        id: MemberId,
        /// Primary name shown in the popup and pill.
        display_name: String,
        /// Secondary full name or title shown in muted ink.
        detail: String,
        /// Whether the member is currently active.
        active: bool,
        /// Whether this member is a workspace app's bot user.
        bot: bool,
    },
    /// An enabled user group mentioned with `@`.
    Group {
        /// Group ID written into `<!subteam^id>` on send.
        id: GroupId,
        /// Mention handle without `@`.
        handle: String,
        /// Display name shown alongside the handle.
        name: String,
        /// Number of members in the group.
        member_count: i64,
    },
    /// A broadcast mention (`@channel` or `@here`).
    Special {
        /// Broadcast scope written into `<!channel>` or `<!here>`.
        reach: Reach,
        /// Visible label without `@`.
        label: &'static str,
        /// Short explanation of who gets notified.
        detail: &'static str,
    },
    /// A joined channel linked with `#`.
    Channel {
        /// Channel ID written into `<#id>` on send.
        id: ChannelId,
        /// Channel name without `#`.
        name: String,
        /// Public or private channel icon selector.
        kind: ChannelKind,
        /// Channel topic or purpose, if any.
        detail: String,
    },
    /// A built-in or workspace custom emoji inserted as `:shortcode:`.
    Emoji {
        /// Canonical shortcode without colons (including any skin-tone suffix).
        shortcode: String,
        /// Unicode emoji glyph when built-in (or alias to built-in), or `None` for custom images.
        glyph: Option<&'static str>,
        /// Backing custom emoji ID when resolved to a workspace picture.
        custom_id: Option<EmojiId>,
        /// Secondary label for custom emoji or aliases, when applicable.
        detail: Option<String>,
    },
}

impl Suggestion {
    /// Stable unique identifier used as the popup row ID and test key suffix.
    #[must_use]
    pub fn id(&self) -> String {
        match self {
            Self::Command(cmd) => format!("command-{}", cmd.name),
            Self::Member { id, .. } => format!("member-{id}"),
            Self::Group { id, .. } => format!("group-{id}"),
            Self::Special { label, .. } => format!("special-{label}"),
            Self::Channel { id, .. } => format!("channel-{id}"),
            Self::Emoji { shortcode, .. } => format!("emoji-{shortcode}"),
        }
    }
}

/// Colours used when highlighting `mrkdwn` syntax inside the composer field.
#[derive(Clone, Copy, Debug)]
pub struct HighlightColors {
    /// Muted ink for syntax delimiters such as `*`, `_`, `~`, `` ` ``, and `> `.
    pub marker: Color,
    /// Accent ink for links and block markers.
    pub accent: Color,
    /// Subtle tint behind inline code spans.
    pub code_bg: Color,
}

/// Clamps `idx` downward to a valid UTF-8 character boundary in `s`.
fn clamp_boundary(s: &str, idx: usize) -> usize {
    s.floor_char_boundary(idx.min(s.len()))
}

/// Returns the `(start, end)` byte range of the line (excluding `\n`) containing `byte`.
fn line_bounds(s: &str, byte: usize) -> (usize, usize) {
    let at = clamp_boundary(s, byte);
    let start = s[..at].rfind('\n').map_or(0, |nl| nl + 1);
    let end = s[at..].find('\n').map_or(s.len(), |nl| at + nl);
    (start, end)
}

/// Returns the `(start, end)` byte ranges of every line overlapping `a..b`.
fn selected_line_ranges(s: &str, a: usize, b: usize) -> Vec<(usize, usize)> {
    let a = clamp_boundary(s, a);
    let b = clamp_boundary(s, b);
    let first_start = line_bounds(s, a).0;
    // A selection ending right after a newline excludes the empty line following that newline.
    let end_probe = if b > a && s.as_bytes().get(b - 1) == Some(&b'\n') { b - 1 } else { b };
    let last_end = line_bounds(s, end_probe).1;
    let mut lines = Vec::new();
    let mut pos = first_start;
    loop {
        let end = s[pos..].find('\n').map_or(s.len(), |nl| pos + nl);
        lines.push((pos, end));
        if end >= last_end || end >= s.len() {
            break;
        }
        pos = end + 1;
    }
    lines
}

/// Replaces `range` in `edit` with `replacement` using `TextEdit` operations so pills outside
/// `range` shift cleanly and undo history stays consistent.
fn splice(edit: &mut TextEdit, range: Range<usize>, replacement: &str) {
    let a = clamp_boundary(&edit.text, range.start);
    let b = clamp_boundary(&edit.text, range.end).max(a);
    edit.set_selection(a, b);
    edit.insert(replacement);
}

/// Detects the leading block prefix on a single line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinePrefix {
    /// No list or quote prefix.
    None {
        /// Leading spaces before text.
        indent: usize,
    },
    /// `- `, `* `, or `• ` bullet list prefix.
    Bullet {
        /// Leading spaces before the bullet.
        indent: usize,
        /// Byte length of the bullet marker including its trailing space.
        marker_len: usize,
    },
    /// `1. ` ordered list prefix.
    Ordered {
        /// Leading spaces before the number.
        indent: usize,
        /// Parsed list item number.
        number: u32,
        /// Byte length of `N. `.
        marker_len: usize,
    },
    /// `> ` or `>` quote prefix.
    Quote {
        /// Leading spaces before `>`.
        indent: usize,
        /// Byte length of `> ` or `>`.
        marker_len: usize,
    },
}

impl LinePrefix {
    /// Byte length of leading indentation plus prefix marker.
    const fn total_len(self) -> usize {
        match self {
            Self::None { indent } => indent,
            Self::Bullet { indent, marker_len } | Self::Ordered { indent, marker_len, .. } | Self::Quote { indent, marker_len } => {
                indent + marker_len
            }
        }
    }

    /// Leading space count before the prefix marker.
    const fn indent(self) -> usize {
        match self {
            Self::None { indent } | Self::Bullet { indent, .. } | Self::Ordered { indent, .. } | Self::Quote { indent, .. } => indent,
        }
    }
}

/// Parses any bullet, ordered-list, or quote prefix at the start of `line`.
fn parse_line_prefix(line: &str) -> LinePrefix {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    let rest = &line[indent..];
    if let Some(after_gt) = rest.strip_prefix('>') {
        let marker_len = if after_gt.starts_with(' ') { 2 } else { 1 };
        return LinePrefix::Quote { indent, marker_len };
    }
    if rest.starts_with("- ") || rest.starts_with("* ") {
        return LinePrefix::Bullet { indent, marker_len: 2 };
    }
    if rest.starts_with("• ") {
        return LinePrefix::Bullet { indent, marker_len: "• ".len() };
    }
    if let Some((num, _)) = rest.split_once(". ")
        && !num.is_empty()
        && num.len() <= 3
        && num.bytes().all(|b| b.is_ascii_digit())
        && let Ok(number) = num.parse::<u32>()
    {
        return LinePrefix::Ordered { indent, number, marker_len: num.len() + 2 };
    }
    LinePrefix::None { indent }
}

/// Returns whether `byte` falls inside a fenced code block (between an opening ` ``` ` line and
/// its closing ` ``` ` line or the end of the text), using the parser's own fence rule.
fn fenced_block_at(text: &str, byte: usize) -> Option<(usize, usize)> {
    let at = clamp_boundary(text, byte);
    let mut open_start: Option<usize> = None;
    let mut in_fence = false;
    let mut pos = 0;
    loop {
        let end = text[pos..].find('\n').map_or(text.len(), |nl| pos + nl);
        let line = &text[pos..end];
        let was_in = in_fence;
        let is_fenced = rivet_core::markup::advance_fence(line, &mut in_fence);
        if !was_in && is_fenced {
            if in_fence {
                open_start = Some(pos);
            } else if at >= pos && at <= end {
                return Some((pos, end));
            }
        } else if was_in
            && !in_fence
            && let Some(start) = open_start.take()
            && at >= start
            && at <= end
        {
            return Some((start, end));
        }
        if end >= text.len() {
            break;
        }
        pos = end + 1;
    }
    open_start.filter(|&start| at >= start).map(|start| (start, text.len()))
}

/// Byte ranges of the code and links in `text`, in order and without overlaps: fenced blocks, inline
/// code spans, `<url>` or `<url|label>` links, and web addresses and `rivet://` message links on their
/// own.
///
/// Uses the parser's own rules, so these cover what a message shows as code or as a link. A fence that
/// isn't closed runs to the end of the text. A range never includes the line break after it.
pub(crate) fn literal_ranges(text: &str) -> Vec<Range<usize>> {
    let mut ranges: Vec<Range<usize>> = Vec::new();
    let mut in_fence = false;
    let mut start = 0;
    for line in text.split('\n') {
        let end = start + line.len();
        let continues = in_fence;
        if rivet_core::markup::advance_fence(line, &mut in_fence) {
            match ranges.last_mut() {
                // Grow the block that an earlier line opened instead of adding a range for each line.
                Some(block) if continues => block.end = end,
                _ => ranges.push(start..end),
            }
        } else {
            let messages = link::find_in_text(line);
            let mut at = 0;
            while let Some(found) = line[at..].find(['`', '<', 'h', 'r']) {
                let rest = &line[at + found..];
                // Each helper checks the first character, so at most one of them can match.
                let len = rivet_core::markup::inline_code_len(rest)
                    .or_else(|| parse_link_entity(rest).map(|(len, _, _)| len))
                    .or_else(|| rivet_core::markup::bare_url_len(rest))
                    .or_else(|| messages.iter().find(|(range, _)| range.start == at + found).map(|(range, _)| range.len()));
                if let Some(len) = len {
                    ranges.push(start + at + found..start + at + found + len);
                }
                // All four characters are one byte long, so stepping over one stays on a boundary.
                at += found + len.unwrap_or(1);
            }
        }
        start = end + 1;
    }
    ranges
}

/// Finds an enclosing inline `marker...marker` span on the current line containing `pos`, returning
/// `(open_byte, close_byte)`.
fn enclosing_inline(text: &str, pos: usize, marker: char) -> Option<(usize, usize)> {
    let pos = clamp_boundary(text, pos);
    let (line_start, line_end) = line_bounds(text, pos);
    let line = &text[line_start..line_end];
    let rel = pos - line_start;
    let m_len = marker.len_utf8();

    if marker == '`' {
        let mut i = 0;
        while i < line.len() {
            if let Some(len) = rivet_core::markup::inline_code_len(&line[i..]) {
                let close = i + len - 1;
                if rel >= i && rel <= i + len {
                    return Some((line_start + i, line_start + close));
                }
                i += len;
                continue;
            }
            let Some(c) = line[i..].chars().next() else { break };
            i += c.len_utf8();
        }
        return None;
    }

    // Scan left-to-right for matched pairs of `marker`, skipping real inline-code spans so
    // delimiters inside `` `...` `` never pair with outer text.
    let mut i = 0;
    while i < line.len() {
        let rest = &line[i..];
        let Some(c) = rest.chars().next() else { break };
        if c == '`'
            && let Some(len) = rivet_core::markup::inline_code_len(rest)
        {
            i += len;
            continue;
        }
        if c == marker {
            let before = line[..i].chars().next_back();
            let opens = rest[m_len..].chars().next().is_some_and(|n| !n.is_whitespace() && n != marker);
            if before.is_none_or(|b| !b.is_alphanumeric())
                && opens
                && let Some(close_rel) = find_inline_close(rest, marker)
            {
                let close = i + close_rel;
                if rel >= i && rel <= close + m_len {
                    return Some((line_start + i, line_start + close));
                }
                i = close + m_len;
                continue;
            }
        }
        i += c.len_utf8();
    }
    None
}

/// Expands `start..end` within `limit_start..line_end` to word boundaries required by
/// `rivet_core::markup` for `*`, `_`, and `~`, without crossing any pill boundary.
fn expand_word_bounds(
    text: &str,
    limit_start: usize,
    line_end: usize,
    mut start: usize,
    mut end: usize,
    marker: char,
    pills: &[Range<usize>],
) -> (usize, usize) {
    if marker == '`' {
        return (start, end);
    }
    while start > limit_start && !pills.iter().any(|p| p.end == start) {
        let Some(prev) = text[limit_start..start].chars().next_back() else { break };
        let prev_start = start - prev.len_utf8();
        let same_marker_in_word = prev == marker && text[limit_start..prev_start].chars().next_back().is_some_and(char::is_alphanumeric);
        if prev.is_alphanumeric() || same_marker_in_word {
            start = prev_start;
        } else {
            break;
        }
    }
    while end < line_end && !pills.iter().any(|p| p.start == end) {
        let Some(next) = text[end..line_end].chars().next() else { break };
        let next_end = end + next.len_utf8();
        let same_marker_in_word = next == marker && text[next_end..line_end].chars().next().is_some_and(char::is_alphanumeric);
        if next.is_alphanumeric() || same_marker_in_word {
            end = next_end;
        } else {
            break;
        }
    }
    (start, end)
}

/// Returns byte offsets of matched `marker` delimiters inside `start..end` (outside pills and
/// inline code) so wrapping `start..end` with `marker` does not leave broken nested markers.
fn inner_marker_offsets(text: &str, start: usize, end: usize, marker: char, pills: &[Range<usize>]) -> Vec<usize> {
    if marker == '`' || start >= end {
        return Vec::new();
    }
    let slice = &text[start..end];
    let m_len = marker.len_utf8();
    let in_pill = |pos: usize| pills.iter().any(|p| p.start <= pos && pos < p.end);
    let mut offsets = Vec::new();
    let mut i = 0;
    while i < slice.len() {
        let rest = &slice[i..];
        let Some(c) = rest.chars().next() else { break };
        if c == '`'
            && let Some(len) = rivet_core::markup::inline_code_len(rest)
        {
            i += len;
            continue;
        }
        if c == marker {
            let before = slice[..i].chars().next_back();
            let opens = rest[m_len..].chars().next().is_some_and(|n| !n.is_whitespace() && n != marker);
            if before.is_none_or(|b| !b.is_alphanumeric())
                && opens
                && let Some(close_rel) = find_inline_close(rest, marker)
            {
                let open_abs = start + i;
                let close_abs = start + i + close_rel;
                if !in_pill(open_abs) && !in_pill(close_abs) {
                    offsets.push(open_abs);
                    offsets.push(close_abs);
                }
                i += close_rel + m_len;
                continue;
            }
        }
        i += c.len_utf8();
    }
    offsets
}

/// Returns whether `start..end` is one complete `marker...marker` span (including its delimiters).
fn is_wrapped_inside(text: &str, start: usize, end: usize, marker: char) -> bool {
    let m_len = marker.len_utf8();
    end >= start + 2 * m_len
        && text[start..end].starts_with(marker)
        && text[start..end].ends_with(marker)
        && enclosing_inline(text, start, marker) == Some((start, end - m_len))
}

/// Returns whether `start..end` sits strictly inside one valid `marker...marker` span immediately
/// outside its endpoints.
fn is_wrapped_outside(text: &str, start: usize, end: usize, marker: char) -> bool {
    let m_len = marker.len_utf8();
    start >= m_len
        && text[..start].ends_with(marker)
        && text[end..].starts_with(marker)
        && enclosing_inline(text, start, marker) == Some((start - m_len, end))
}

/// Shifts a tracked byte offset after removing `len` bytes starting at `at`.
const fn shift_after_remove(pos: usize, at: usize, len: usize) -> usize {
    if pos >= at + len {
        pos - len
    } else if pos > at {
        at
    } else {
        pos
    }
}

/// Toggles an inline `mrkdwn` delimiter (`*`, `_`, `~`, or `` ` ``) around the current selection or
/// caret, expanding partial words to word boundaries when `rivet_core::markup` requires them.
fn toggle_inline(edit: &mut TextEdit, marker: char) {
    let m_str = marker.to_string();
    let m_len = m_str.len();
    let (a, b) = edit.range();
    let pills: Vec<Range<usize>> = edit.pills().map(|(r, _)| r).collect();

    if a == b {
        // Caret between empty delimiters like `*|*`: remove both.
        if a >= m_len && edit.text[..a].ends_with(marker) && edit.text[a..].starts_with(marker) {
            edit.undo_group(|e| {
                splice(e, a - m_len..a + m_len, "");
                e.set_caret(a - m_len);
            });
            return;
        }
        // Caret inside an existing `*word*` span: unwrap it.
        if let Some((open, close)) = enclosing_inline(&edit.text, a, marker) {
            edit.undo_group(|e| {
                splice(e, close..close + m_len, "");
                splice(e, open..open + m_len, "");
                let next = if a > close {
                    a.saturating_sub(2 * m_len)
                } else if a > open {
                    a.saturating_sub(m_len)
                } else {
                    a
                };
                e.set_caret(next);
            });
            return;
        }
        // Caret touching a word for `*`, `_`, or `~`: format that whole word instead of inserting
        // unparseable mid-word markers.
        if marker != '`' {
            let (line_start, line_end) = line_bounds(&edit.text, a);
            let prefix_end = line_start + parse_line_prefix(&edit.text[line_start..line_end]).total_len();
            let limit_start = if a >= prefix_end { prefix_end } else { line_start };
            let (word_a, word_b) = expand_word_bounds(&edit.text, limit_start, line_end, a, a, marker, &pills);
            if word_a < word_b {
                edit.undo_group(|e| {
                    splice(e, word_b..word_b, &m_str);
                    splice(e, word_a..word_a, &m_str);
                    e.set_caret(a + m_len);
                });
                return;
            }
        }
        // Otherwise insert a pair of delimiters and place the caret between them.
        edit.undo_group(|e| {
            let pair = format!("{marker}{marker}");
            splice(e, a..a, &pair);
            e.set_caret(a + m_len);
        });
        return;
    }

    // Multi-line selection: apply per non-empty line because inline mrkdwn never crosses `\n`.
    if edit.text[a..b].contains('\n') {
        toggle_inline_multiline(edit, a, b, marker);
        return;
    }

    // Keep list and quote prefixes outside inline markers when the selection covers line start.
    let (line_start, line_end) = line_bounds(&edit.text, a);
    let prefix_end = line_start + parse_line_prefix(&edit.text[line_start..line_end]).total_len();
    let sel_a = if a < prefix_end && b > prefix_end { prefix_end } else { a };

    // Trim surrounding whitespace so markers hug visible text as `rivet_core::markup` requires.
    let slice = &edit.text[sel_a..b];
    let lead_ws = slice.len() - slice.trim_start().len();
    let trail_ws = slice.len() - slice.trim_end().len();
    let trimmed_a = sel_a + lead_ws;
    let trimmed_b = b.saturating_sub(trail_ws);

    if trimmed_a >= trimmed_b {
        edit.undo_group(|e| {
            let pair = format!("{marker}{marker}");
            splice(e, a..b, &pair);
            e.set_caret(a + m_len);
        });
        return;
    }

    let limit_start = if trimmed_a >= prefix_end { prefix_end } else { line_start };
    let (inner_a, inner_b) = expand_word_bounds(&edit.text, limit_start, line_end, trimmed_a, trimmed_b, marker, &pills);

    if is_wrapped_inside(&edit.text, inner_a, inner_b, marker) {
        edit.undo_group(|e| {
            splice(e, inner_b - m_len..inner_b, "");
            splice(e, inner_a..inner_a + m_len, "");
            e.set_selection(inner_a, inner_b - 2 * m_len);
        });
    } else if is_wrapped_outside(&edit.text, inner_a, inner_b, marker) {
        edit.undo_group(|e| {
            splice(e, inner_b..inner_b + m_len, "");
            splice(e, inner_a - m_len..inner_a, "");
            e.set_selection(inner_a - m_len, inner_b - m_len);
        });
    } else {
        let selected = &edit.text[inner_a..inner_b];
        if marker != '`' && selected.chars().all(|c| c == marker) {
            return;
        }
        let inner_markers = inner_marker_offsets(&edit.text, inner_a, inner_b, marker, &pills);
        let removed_len = inner_markers.len() * m_len;
        let need_open = marker == '`' || !selected.starts_with(marker) || inner_markers.contains(&inner_a);
        let need_close = marker == '`' || !selected.ends_with(marker) || inner_markers.contains(&(inner_b - m_len));
        edit.undo_group(|e| {
            // Apply edits from right to left so earlier byte offsets remain valid.
            if need_close {
                splice(e, inner_b..inner_b, &m_str);
            }
            for &pos in inner_markers.iter().rev() {
                splice(e, pos..pos + m_len, "");
            }
            if need_open {
                splice(e, inner_a..inner_a, &m_str);
            }
            let open_shift = usize::from(need_open) * m_len;
            e.set_selection(inner_a + open_shift, inner_b - removed_len + open_shift);
        });
    }
}

/// Wraps or unwraps each non-empty line slice within a multi-line selection `a..b`.
fn toggle_inline_multiline(edit: &mut TextEdit, a: usize, b: usize, marker: char) {
    let m_str = marker.to_string();
    let m_len = m_str.len();
    let pills: Vec<Range<usize>> = edit.pills().map(|(r, _)| r).collect();
    let mut segments: Vec<(usize, usize)> = Vec::new();
    let mut cursor = a;
    for part in edit.text[a..b].split('\n') {
        let raw_start = cursor;
        let raw_end = cursor + part.len();
        let (line_start, line_end) = line_bounds(&edit.text, raw_start);
        let prefix_end = line_start + parse_line_prefix(&edit.text[line_start..line_end]).total_len();
        let seg_start = if raw_start < prefix_end && raw_end > prefix_end { prefix_end } else { raw_start };
        let seg = &edit.text[seg_start..raw_end];
        if !seg.trim().is_empty() {
            let lead = seg.len() - seg.trim_start().len();
            let trail = seg.len() - seg.trim_end().len();
            let trimmed_s = seg_start + lead;
            let trimmed_e = raw_end.saturating_sub(trail);
            let limit_start = if trimmed_s >= prefix_end { prefix_end } else { line_start };
            let (s, e) = expand_word_bounds(&edit.text, limit_start, line_end, trimmed_s, trimmed_e, marker, &pills);
            if s < e && (marker == '`' || !edit.text[s..e].chars().all(|c| c == marker)) {
                segments.push((s, e));
            }
        }
        cursor = raw_end + 1;
    }
    if segments.is_empty() {
        return;
    }
    let all_wrapped =
        segments.iter().all(|&(s, e)| is_wrapped_inside(&edit.text, s, e, marker) || is_wrapped_outside(&edit.text, s, e, marker));
    let mut new_a = a.min(segments[0].0);
    let mut new_b = b.max(segments.last().map_or(b, |&(_, e)| e));
    edit.undo_group(|e| {
        // Edit from bottom to top so earlier byte offsets remain valid.
        for &(s, end) in segments.iter().rev() {
            if all_wrapped {
                if is_wrapped_inside(&e.text, s, end, marker) {
                    splice(e, end - m_len..end, "");
                    new_a = shift_after_remove(new_a, end - m_len, m_len);
                    new_b = shift_after_remove(new_b, end - m_len, m_len);
                    splice(e, s..s + m_len, "");
                    new_a = shift_after_remove(new_a, s, m_len);
                    new_b = shift_after_remove(new_b, s, m_len);
                } else if is_wrapped_outside(&e.text, s, end, marker) {
                    splice(e, end..end + m_len, "");
                    new_a = shift_after_remove(new_a, end, m_len);
                    new_b = shift_after_remove(new_b, end, m_len);
                    splice(e, s - m_len..s, "");
                    new_a = shift_after_remove(new_a, s - m_len, m_len);
                    new_b = shift_after_remove(new_b, s - m_len, m_len);
                }
            } else if !is_wrapped_inside(&e.text, s, end, marker) && !is_wrapped_outside(&e.text, s, end, marker) {
                let inner_markers = inner_marker_offsets(&e.text, s, end, marker, &pills);
                let slice = &e.text[s..end];
                let need_open = marker == '`' || !slice.starts_with(marker) || inner_markers.contains(&s);
                let need_close = marker == '`' || !slice.ends_with(marker) || inner_markers.contains(&(end - m_len));
                if need_close {
                    splice(e, end..end, &m_str);
                    if end < new_a {
                        new_a += m_len;
                    }
                    if end <= new_b {
                        new_b += m_len;
                    }
                }
                for &pos in inner_markers.iter().rev() {
                    splice(e, pos..pos + m_len, "");
                    new_a = shift_after_remove(new_a, pos, m_len);
                    new_b = shift_after_remove(new_b, pos, m_len);
                }
                if need_open {
                    splice(e, s..s, &m_str);
                    if s < new_a {
                        new_a += m_len;
                    }
                    if s <= new_b {
                        new_b += m_len;
                    }
                }
            }
        }
        e.set_selection(new_a, new_b);
    });
}

/// Which line-prefix block style [`toggle_line_block`] applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineBlockKind {
    /// `1. `, `2. `, …
    Ordered,
    /// `- `
    Bulleted,
    /// `> `
    Quote,
}

/// Toggles ordered list, bulleted list, or blockquote prefixes across all selected lines.
fn toggle_line_block(edit: &mut TextEdit, kind: LineBlockKind) {
    let (a, b) = edit.range();
    let lines = selected_line_ranges(&edit.text, a, b);
    let prefixes: Vec<LinePrefix> = lines.iter().map(|&(s, e)| parse_line_prefix(&edit.text[s..e])).collect();

    let matches_kind = |p: LinePrefix| match kind {
        LineBlockKind::Ordered => matches!(p, LinePrefix::Ordered { .. }),
        LineBlockKind::Bulleted => matches!(p, LinePrefix::Bullet { .. }),
        LineBlockKind::Quote => matches!(p, LinePrefix::Quote { .. }),
    };
    let all_active = !prefixes.is_empty() && prefixes.iter().copied().all(matches_kind);

    // Continue numbering when toggling an ordered list directly below an existing ordered item.
    let mut start_num = 1u32;
    if kind == LineBlockKind::Ordered && !all_active && lines[0].0 > 0 {
        let (prev_s, prev_e) = line_bounds(&edit.text, lines[0].0 - 1);
        if let LinePrefix::Ordered { number, .. } = parse_line_prefix(&edit.text[prev_s..prev_e]) {
            start_num = number.saturating_add(1).min(999);
        }
    }

    let mut new_a = a;
    let mut new_b = b;
    edit.undo_group(|e| {
        for (idx, (&(line_start, _), &prefix)) in lines.iter().zip(prefixes.iter()).enumerate().rev() {
            let indent = prefix.indent();
            let old_len = prefix.total_len() - indent;
            let replace_start = line_start + indent;
            let replace_end = replace_start + old_len;
            let replacement = if all_active {
                String::new()
            } else {
                match kind {
                    LineBlockKind::Ordered => {
                        let n = start_num.saturating_add(u32::try_from(idx).unwrap_or(0)).min(999);
                        format!("{n}. ")
                    }
                    LineBlockKind::Bulleted => "- ".to_owned(),
                    LineBlockKind::Quote => "> ".to_owned(),
                }
            };
            let delta_add = replacement.len();
            splice(e, replace_start..replace_end, &replacement);

            // Shift both selection endpoints by this line's byte length change.
            let adjust = |pos: usize| -> usize {
                if pos <= replace_start {
                    pos
                } else if pos <= replace_end {
                    replace_start + delta_add
                } else {
                    pos - old_len + delta_add
                }
            };
            new_a = adjust(new_a);
            new_b = adjust(new_b);
        }
        e.set_selection(new_a, new_b);
    });
}

/// Toggles a fenced ` ``` ` code block around the current selection, line, or enclosing fence.
fn toggle_code_block(edit: &mut TextEdit) {
    let (a, b) = edit.range();

    // Unwrap if the caret or selection is already inside a fenced code block.
    if let Some((block_start, block_end)) = fenced_block_at(&edit.text, a)
        && b <= block_end
    {
        let open_end = edit.text[block_start..].find('\n').map_or(block_end, |nl| block_start + nl);
        let close_start = edit.text[..block_end].rfind('\n').map_or(block_start, |nl| nl + 1);
        if close_start == block_start {
            // Single-line fence ```code```: strip both fences.
            let line = &edit.text[block_start..block_end];
            let trimmed_lead = line.len() - line.trim_start().len();
            let open_fence = block_start + trimmed_lead;
            if let Some(inner) = edit.text[open_fence..block_end].strip_prefix("```").and_then(|r| r.trim_end().strip_suffix("```")) {
                let inner_owned = inner.to_owned();
                edit.undo_group(|e| {
                    splice(e, open_fence..block_end, &inner_owned);
                    e.set_selection(open_fence, open_fence + inner_owned.len());
                });
                return;
            }
        } else {
            let has_closing = edit.text[close_start..block_end].trim_start().starts_with("```");
            let inner_start = (open_end + 1).min(edit.text.len());
            let inner_end = if has_closing { close_start.saturating_sub(1).max(inner_start) } else { block_end };
            let inner = edit.text[inner_start..inner_end].to_owned();
            edit.undo_group(|e| {
                splice(e, block_start..block_end, &inner);
                if a == b {
                    let caret = a.saturating_sub(inner_start - block_start).min(block_start + inner.len());
                    e.set_caret(caret);
                } else {
                    e.set_selection(block_start, block_start + inner.len());
                }
            });
            return;
        }
    }

    if a == b {
        let (line_start, line_end) = line_bounds(&edit.text, a);
        if line_start == line_end {
            // Empty line: insert fences and place the caret on the blank line inside.
            edit.undo_group(|e| {
                splice(e, a..a, "```\n\n```");
                e.set_caret(a + 4);
            });
        } else {
            // Non-empty line with no selection: fence the current line, keeping the caret in place.
            let caret_in_line = a - line_start;
            edit.undo_group(|e| {
                splice(e, line_end..line_end, "\n```");
                splice(e, line_start..line_start, "```\n");
                e.set_caret(line_start + 4 + caret_in_line);
            });
        }
        return;
    }

    // Wrap the selection on its own fenced lines.
    let prefix = if a == 0 || edit.text.as_bytes().get(a - 1) == Some(&b'\n') { "```\n" } else { "\n```\n" };
    let suffix = if b == edit.text.len() || edit.text.as_bytes().get(b) == Some(&b'\n') { "\n```" } else { "\n```\n" };
    edit.undo_group(|e| {
        splice(e, b..b, suffix);
        splice(e, a..a, prefix);
        e.set_selection(a + prefix.len(), b + prefix.len());
    });
}

/// Applies or removes `format` on `edit`.
///
/// For [`Format::Link`], calling this removes an enclosing link if one is present; creating a new
/// link uses [`apply_link`] after collecting the URL.
pub fn toggle_format(edit: &mut TextEdit, format: Format) {
    if let Some(marker) = format.inline_marker() {
        toggle_inline(edit, marker);
        return;
    }
    match format {
        Format::OrderedList => toggle_line_block(edit, LineBlockKind::Ordered),
        Format::BulletedList => toggle_line_block(edit, LineBlockKind::Bulleted),
        Format::Quote => toggle_line_block(edit, LineBlockKind::Quote),
        Format::CodeBlock => toggle_code_block(edit),
        Format::Link => {
            let _ = remove_link(edit);
        }
        Format::Bold | Format::Italic | Format::Strike | Format::Code => {}
    }
}

/// Inspects `edit` to report which toolbar formats are currently active at the selection or caret.
#[must_use]
pub fn active_formats(edit: &TextEdit) -> ActiveFormats {
    let (a, b) = edit.range();
    let lines = selected_line_ranges(&edit.text, a, b);
    let prefixes: Vec<LinePrefix> = lines.iter().map(|&(s, e)| parse_line_prefix(&edit.text[s..e])).collect();
    let inline_active = |marker: char| -> bool {
        if a == b {
            enclosing_inline(&edit.text, a, marker).is_some()
        } else {
            let slice = &edit.text[a..b];
            let lead = slice.len() - slice.trim_start().len();
            let trail = slice.len() - slice.trim_end().len();
            let inner_a = a + lead;
            let inner_b = b.saturating_sub(trail);
            let m_len = marker.len_utf8();
            (inner_a < inner_b
                && (is_wrapped_inside(&edit.text, inner_a, inner_b, marker) || is_wrapped_outside(&edit.text, inner_a, inner_b, marker)))
                || enclosing_inline(&edit.text, a, marker).is_some_and(|(o, c)| b <= c + m_len && a >= o)
        }
    };
    ActiveFormats {
        bold: inline_active('*'),
        italic: inline_active('_'),
        strike: inline_active('~'),
        link: link_at(edit).is_some(),
        ordered_list: !prefixes.is_empty() && prefixes.iter().all(|p| matches!(p, LinePrefix::Ordered { .. })),
        bulleted_list: !prefixes.is_empty() && prefixes.iter().all(|p| matches!(p, LinePrefix::Bullet { .. })),
        quote: !prefixes.is_empty() && prefixes.iter().all(|p| matches!(p, LinePrefix::Quote { .. })),
        code: inline_active('`'),
        code_block: fenced_block_at(&edit.text, a).is_some_and(|(_, end)| b <= end),
    }
}

/// Checks whether `target` starts with one of the safe link schemes `rivet_core::markup` accepts.
fn has_safe_scheme(target: &str) -> bool {
    ["https://", "http://", "mailto:"].iter().any(|scheme| target.starts_with(scheme))
}

/// Parses a `<url>` or `<url|label>` link starting at `0` in `src`, returning its byte length and
/// `(url, label)`.
fn parse_link_entity(src: &str) -> Option<(usize, &str, Option<&str>)> {
    if !src.starts_with('<') {
        return None;
    }
    let end = src[1..].find(['>', '<', '\n'])? + 1;
    if !src[end..].starts_with('>') {
        return None;
    }
    let inside = src[1..end].trim();
    if inside.is_empty() {
        return None;
    }
    let (target, label) = inside.split_once('|').map_or((inside, None), |(t, l)| (t, Some(l)));
    if !has_safe_scheme(target) {
        return None;
    }
    Some((end + 1, target, label.filter(|l| !l.is_empty())))
}

/// Finds a `<url>` or `<url|label>` link covering or enclosing the current caret or selection.
#[must_use]
pub fn link_at(edit: &TextEdit) -> Option<LinkSpan> {
    let (a, b) = edit.range();
    let (line_start, line_end) = line_bounds(&edit.text, a);
    if b > line_end {
        return None;
    }
    let line = &edit.text[line_start..line_end];
    let mut i = 0;
    while let Some(rel) = line[i..].find('<') {
        let start = i + rel;
        if let Some((len, url, label)) = parse_link_entity(&line[start..]) {
            let abs_start = line_start + start;
            let abs_end = abs_start + len;
            if a >= abs_start && b <= abs_end {
                return Some(LinkSpan { range: abs_start..abs_end, url: url.to_owned(), label: label.map(str::to_owned) });
            }
            i = start + len;
        } else {
            i = start + 1;
        }
    }
    None
}

/// Unwraps the link at the caret or selection back to its visible label or URL. Returns `true` if a
/// link was removed.
pub fn remove_link(edit: &mut TextEdit) -> bool {
    let Some(link) = link_at(edit) else { return false };
    let plain = rivet_core::markup::unescape(&link.label.unwrap_or(link.url));
    let start = link.range.start;
    edit.undo_group(|e| {
        splice(e, link.range, &plain);
        e.set_selection(start, start + plain.len());
    });
    true
}

/// Validates and normalizes a URL typed into the link bar so `rivet_core::markup` accepts it.
///
/// Bare hostnames such as `example.com/docs` gain an `https://` prefix. Unsafe schemes such as
/// `javascript:` or `file:` are rejected.
///
/// # Errors
///
/// Returns a short user-facing error message when the address is empty, contains whitespace, or
/// uses a scheme other than `http`, `https`, or `mailto`.
pub fn normalize_link_url(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter a web or mail address.");
    }
    if trimmed.chars().any(char::is_whitespace) || trimmed.contains(['<', '>', '|']) {
        return Err("Remove spaces and brackets from the address.");
    }
    if has_safe_scheme(trimmed) {
        let scheme_len = if trimmed.starts_with("https://") { 8 } else { 7 };
        if trimmed.len() <= scheme_len {
            return Err("Finish the web or mail address.");
        }
        return Ok(trimmed.to_owned());
    }
    if trimmed.contains(':') {
        return Err("Use an http, https, or mailto address.");
    }
    if !trimmed.contains('.') {
        return Err("Enter a full address like example.com.");
    }
    Ok(format!("https://{trimmed}"))
}

/// Replaces `range` in `edit` with a formatted `<url|label>` (or `<url>`) link.
///
/// Escapes `<` and `>` inside `label` so the resulting `<url|label>` entity stays intact when
/// edited or parsed. Out-of-bounds or mid-character ranges are clamped safely to UTF-8 boundaries.
pub fn apply_link(edit: &mut TextEdit, range: Range<usize>, url: &str, label: &str) {
    let label = label.trim().replace(['|', '\n', '\r'], " ").replace('<', "&lt;").replace('>', "&gt;");
    let formatted = if label.is_empty() || label == url { format!("<{url}>") } else { format!("<{url}|{label}>") };
    let start = clamp_boundary(&edit.text, range.start);
    let end = clamp_boundary(&edit.text, range.end).max(start);
    edit.undo_group(|e| {
        splice(e, start..end, &formatted);
        e.set_caret(start + formatted.len());
    });
}

/// Handles `Enter` inside a list item, blockquote, or fenced code block.
///
/// Returns `true` when the key was handled (continuing a list/quote, ending an empty item, or
/// adding a line inside a fenced code block) so the caller does not submit the message.
pub fn continue_on_enter(edit: &mut TextEdit) -> bool {
    let (a, b) = edit.range();
    if a != b {
        return false;
    }

    // Inside a fenced code block, Enter adds a newline instead of sending half a fence.
    if let Some((block_start, block_end)) = fenced_block_at(&edit.text, a) {
        let open_end = edit.text[block_start..].find('\n').map_or(block_end, |nl| block_start + nl);
        let close_start = edit.text[..block_end].rfind('\n').map_or(block_start, |nl| nl + 1);
        let on_closing_fence =
            close_start > block_start && a >= close_start && edit.text[close_start..block_end].trim_start().starts_with("```");
        // Pressing Enter at the very end of the closing fence sends the finished message.
        if !on_closing_fence && a >= open_end {
            edit.undo_group(|e| {
                splice(e, a..a, "\n");
                e.set_caret(a + 1);
            });
            return true;
        }
    }

    let (line_start, line_end) = line_bounds(&edit.text, a);
    let line = &edit.text[line_start..line_end];
    let prefix = parse_line_prefix(line);
    if matches!(prefix, LinePrefix::None { .. }) {
        return false;
    }
    let content_start = line_start + prefix.total_len();
    if a < content_start {
        return false;
    }

    // A second Enter on an empty list item or empty quote line ends the list or quote.
    if edit.text[content_start..line_end].trim().is_empty() {
        edit.undo_group(|e| {
            splice(e, line_start..line_end, "");
            e.set_caret(line_start);
        });
        return true;
    }

    let indent = &line[..prefix.indent()];
    let next_prefix = match prefix {
        LinePrefix::Bullet { indent: ind, marker_len } => {
            let bullet = &line[ind..ind + marker_len];
            format!("\n{indent}{bullet}")
        }
        LinePrefix::Quote { .. } => format!("\n{indent}> "),
        LinePrefix::Ordered { number, .. } => format!("\n{indent}{}. ", number.saturating_add(1).min(999)),
        LinePrefix::None { .. } => return false,
    };

    edit.undo_group(|e| {
        splice(e, a..a, &next_prefix);
        let caret = a + next_prefix.len();
        if let LinePrefix::Ordered { indent: base_indent, number, .. } = prefix {
            renumber_following_ordered(e, caret, base_indent, number.saturating_add(2));
        }
        e.set_caret(caret);
    });
    true
}

/// Increments consecutive ordered list items immediately following the line containing `after_byte`
/// at `base_indent` so inserting an item mid-list keeps numbering sequential.
fn renumber_following_ordered(edit: &mut TextEdit, after_byte: usize, base_indent: usize, mut next_num: u32) {
    let (_, cur_end) = line_bounds(&edit.text, after_byte);
    let mut updates: Vec<(Range<usize>, String)> = Vec::new();
    let mut pos = cur_end + 1;
    while pos <= edit.text.len() {
        let end = edit.text[pos..].find('\n').map_or(edit.text.len(), |nl| pos + nl);
        let line = &edit.text[pos..end];
        let LinePrefix::Ordered { indent, marker_len, .. } = parse_line_prefix(line) else { break };
        if indent != base_indent {
            break;
        }
        let want = format!("{}. ", next_num.min(999));
        let start = pos + indent;
        if edit.text[start..start + marker_len] != want {
            updates.push((start..start + marker_len, want));
        }
        next_num = next_num.saturating_add(1);
        if end >= edit.text.len() {
            break;
        }
        pos = end + 1;
    }
    for (range, replacement) in updates.into_iter().rev() {
        splice(edit, range, &replacement);
    }
}

/// Normalizes pasted plain text, keeping line breaks and converting CRLF, CR, and Unicode line
/// separators to `\n`.
#[must_use]
pub fn clean_paste(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\u{2028}' | '\u{2029}' => out.push('\n'),
            other => out.push(other),
        }
    }
    out
}

/// Returns whether `c` is a valid boundary before a `@`, `#`, or `:` autocomplete trigger.
fn is_trigger_boundary(c: Option<char>) -> bool {
    c.is_none_or(|ch| ch.is_whitespace() || matches!(ch, '(' | '[' | '{' | '*' | '_' | '~' | '>'))
}

/// Returns whether `c` can appear inside an emoji shortcode.
fn is_emoji_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | '+' | '\'')
}

/// Detects an active `@`, `#`, or `:` suggestion trigger immediately before the caret.
#[must_use]
pub fn detect_trigger(edit: &TextEdit) -> Option<Trigger> {
    let (a, b) = edit.range();
    if a != b {
        return None;
    }
    let caret = a;
    if fenced_block_at(&edit.text, caret).is_some() || enclosing_inline(&edit.text, caret, '`').is_some() {
        return None;
    }
    if caret == edit.text.len()
        && let Some(query) = edit.text.strip_prefix('/')
        && query.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Some(Trigger { kind: TriggerKind::Command, range: 0..caret, query: query.to_ascii_lowercase() });
    }
    // Never trigger inside or across an existing mention pill.
    let pills: Vec<Range<usize>> = edit.pills().map(|(r, _)| r).collect();
    if pills.iter().any(|r| r.start < caret && caret < r.end) {
        return None;
    }

    let (line_start, _) = line_bounds(&edit.text, caret);
    let floor = pills.iter().filter(|r| r.end <= caret).map(|r| r.end).max().unwrap_or(0).max(line_start);
    let before_caret = &edit.text[floor..caret];

    // Scan backward by character boundaries for the nearest valid trigger.
    for (rel_idx, ch) in before_caret.char_indices().rev() {
        let abs_idx = floor + rel_idx;
        let query = &before_caret[rel_idx + ch.len_utf8()..];
        let prev = edit.text[..abs_idx].chars().next_back();
        match ch {
            '@' if is_trigger_boundary(prev) => {
                if query.chars().count() <= MAX_MENTION_QUERY && !query.contains('@') {
                    return Some(Trigger { kind: TriggerKind::Mention, range: abs_idx..caret, query: query.to_owned() });
                }
                return None;
            }
            '#' if is_trigger_boundary(prev) => {
                if !query.chars().any(char::is_whitespace) && !query.contains('#') {
                    return Some(Trigger { kind: TriggerKind::Channel, range: abs_idx..caret, query: query.to_owned() });
                }
                return None;
            }
            ':' if is_trigger_boundary(prev) => {
                if !query.is_empty() && query.chars().all(is_emoji_char) {
                    return Some(Trigger { kind: TriggerKind::Emoji, range: abs_idx..caret, query: query.to_owned() });
                }
                return None;
            }
            _ => {}
        }
    }
    None
}

/// Scores how well `candidate` matches `query`, ranking prefix matches on any word ahead of
/// mid-word substring matches.
///
/// Lower numbers rank higher: `0` exact match, `1` prefix of full name, `2` prefix of any word,
/// `3` substring match anywhere. Returns `None` when `candidate` does not match.
#[must_use]
pub fn match_rank(candidate: &str, query: &str) -> Option<u8> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Some(0);
    }
    let hay = candidate.to_lowercase();
    if hay == q {
        return Some(0);
    }
    if hay.starts_with(&q) {
        return Some(1);
    }
    if hay.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).any(|word| word.starts_with(&q)) {
        return Some(2);
    }
    hay.contains(&q).then_some(3)
}

/// Builds the ranked suggestion list for `trigger` from `store` and the bundled emoji catalog.
#[must_use]
pub fn suggestions_for(store: &Store, trigger: &Trigger) -> Vec<Suggestion> {
    suggestions_for_with_recent(store, trigger, &[], EmojiSkinTone::Default)
}

/// Builds the ranked suggestion list for `trigger`, placing matching recently used emoji first
/// and applying `tone` to skin-tone-capable built-in emoji.
#[must_use]
pub fn suggestions_for_with_recent(store: &Store, trigger: &Trigger, recent: &[String], tone: EmojiSkinTone) -> Vec<Suggestion> {
    match trigger.kind {
        TriggerKind::Command => crate::slash::builtins().filter(|c| c.name.starts_with(&trigger.query)).map(Suggestion::Command).collect(),
        TriggerKind::Mention => mention_suggestions(store, &trigger.query),
        TriggerKind::Channel => channel_suggestions(store, &trigger.query),
        TriggerKind::Emoji => emoji_suggestions(store, &trigger.query, recent, tone),
    }
}

/// Collects and ranks `@` member, enabled user group, `@channel`, and `@here` suggestions.
///
/// Groups rank below people that match equally well so typing `@de` puts `Dev` ahead of `@design`.
fn mention_suggestions(store: &Store, query: &str) -> Vec<Suggestion> {
    let empty_query = query.trim().is_empty();
    let mut ranked: Vec<(u8, u8, String, Suggestion)> = Vec::new();

    for member in store.members().filter(|m| !m.deactivated) {
        let rank = match_rank(&member.display_name, query).into_iter().chain(match_rank(&member.full_name, query)).min();
        let Some(rank) = rank else { continue };
        let full = Some(member.full_name.as_str()).filter(|name| *name != member.display_name);
        let detail =
            [full, Some(member.title.as_str())].into_iter().flatten().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" · ");
        let active = store.is_active(member.id);
        let sort_name = member.display_name.to_lowercase();
        ranked.push((
            rank,
            // When query is empty, show active members first, then groups, then @channel/@here, then away members.
            if empty_query { if active { 0 } else { 3 } } else { 0 },
            sort_name,
            Suggestion::Member { id: member.id, display_name: member.display_name.clone(), detail, active, bot: member.bot },
        ));
    }

    for group in store.groups().filter(|g| !g.disabled) {
        let rank = match_rank(&group.handle, query).into_iter().chain(match_rank(&group.name, query)).min();
        let Some(rank) = rank else { continue };
        let sort_name = group.handle.to_lowercase();
        ranked.push((
            rank,
            1,
            sort_name,
            Suggestion::Group { id: group.id, handle: group.handle.clone(), name: group.name.clone(), member_count: group.member_count },
        ));
    }

    for (reach, label, detail) in
        [(Reach::Channel, "channel", "Notify everyone in this channel"), (Reach::Here, "here", "Notify active members here")]
    {
        let Some(rank) = match_rank(label, query) else { continue };
        ranked.push((rank, 2, label.to_owned(), Suggestion::Special { reach, label, detail }));
    }

    ranked.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    ranked.into_iter().take(MAX_SUGGESTIONS).map(|(_, _, _, s)| s).collect()
}

/// Collects and ranks `#` channel suggestions.
fn channel_suggestions(store: &Store, query: &str) -> Vec<Suggestion> {
    let mut ranked: Vec<(u8, String, Suggestion)> = Vec::new();
    for entry in store.channels().filter(|e| !e.channel.archived && !e.channel.kind.is_direct()) {
        let Some(rank) = match_rank(&entry.channel.name, query) else { continue };
        let detail = if !entry.channel.topic.is_empty() { entry.channel.topic.clone() } else { entry.channel.purpose.clone() };
        let sort_name = entry.channel.name.to_lowercase();
        ranked.push((
            rank,
            sort_name,
            Suggestion::Channel { id: entry.channel.id, name: entry.channel.name.clone(), kind: entry.channel.kind, detail },
        ));
    }
    ranked.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    ranked.into_iter().take(MAX_SUGGESTIONS).map(|(_, _, s)| s).collect()
}

/// Records which lowercase English letters occur in a shortcode, with one bit per letter.
/// Other characters still participate in the full match.
fn shortcode_letters(text: &str) -> u32 {
    text.bytes().filter(u8::is_ascii_lowercase).fold(0, |letters, byte| letters | (1 << (byte - b'a')))
}

/// Narrows the built-in catalog to emoji that could match the query through any alias.
fn emoji_candidates(query: &str) -> impl Iterator<Item = &'static emojis::Emoji> {
    /// Built-in names never change. Keep only the letters and a reference to each emoji in catalog order.
    static CATALOG: OnceLock<Vec<(&'static emojis::Emoji, u32)>> = OnceLock::new();
    let catalog = CATALOG.get_or_init(|| {
        emojis::iter()
            .map(|item| {
                let letters = item.shortcodes().fold(0, |all, code| all | shortcode_letters(&code.to_lowercase()));
                (item, letters)
            })
            .collect()
    });

    // Missing letters rule out a match. The ranker still checks order, repetitions and word boundaries.
    let required = shortcode_letters(&query.to_lowercase());
    catalog.iter().filter_map(move |&(item, letters)| (letters & required == required).then_some(item))
}

/// Collects and ranks `:` emoji suggestions across workspace custom emoji and the built-in
/// `emojis` catalog, placing recently used matches first.
fn emoji_suggestions(store: &Store, query: &str, recent: &[String], tone: EmojiSkinTone) -> Vec<Suggestion> {
    // Map each recent shortcode (and its untoned base) to its recency rank (0 = most recent).
    let recent_rank = |code: &str| -> Option<usize> {
        recent.iter().position(|entry| {
            let base = entry.split_once("::skin-tone-").map_or(entry.as_str(), |(b, _)| b);
            entry == code || base == code
        })
    };

    // Tuple order: (not_recent, recent_idx, match_rank, is_builtin, len, shortcode, suggestion).
    let mut ranked: Vec<(bool, usize, u8, u8, usize, String, Suggestion)> = Vec::new();

    for custom in store.custom_emojis() {
        let Some(rank) = match_rank(&custom.name, query) else { continue };
        let (glyph, custom_id, detail) = match store.resolve_emoji(&custom.name) {
            Some(ResolvedEmoji::Custom(backing)) => {
                let note = custom.alias_target().map_or_else(|| "Custom".to_owned(), |target| format!("Alias for :{target}:"));
                (None, Some(backing.id), Some(note))
            }
            Some(ResolvedEmoji::Builtin(builtin)) => {
                let note = custom.alias_target().map(|target| format!("Alias for :{target}:"));
                (emoji::glyph(builtin), None, note)
            }
            None => continue,
        };
        let rec = recent_rank(&custom.name);
        let shortcode = custom.name.clone();
        let len = shortcode.len();
        ranked.push((
            rec.is_none(),
            rec.unwrap_or(usize::MAX),
            rank,
            0,
            len,
            shortcode.clone(),
            Suggestion::Emoji { shortcode, glyph, custom_id, detail },
        ));
    }

    for item in emoji_candidates(query) {
        let best = item.shortcodes().filter_map(|code| match_rank(code, query).map(|rank| (rank, code.len(), code))).min();
        let Some((rank, len, code)) = best else { continue };
        let rec = item.shortcodes().filter_map(&recent_rank).min();
        let shortcode = tone.format_shortcode(code, item);
        let glyph = Some(tone.glyph_for(item));
        ranked.push((
            rec.is_none(),
            rec.unwrap_or(usize::MAX),
            rank,
            1,
            len,
            shortcode.clone(),
            Suggestion::Emoji { shortcode, glyph, custom_id: None, detail: None },
        ));
    }

    ranked.sort_by(|a, b| (a.0, a.1, a.2, a.3, a.4, &a.5).cmp(&(b.0, b.1, b.2, b.3, b.4, &b.5)));
    ranked.into_iter().take(MAX_SUGGESTIONS).map(|(_, _, _, _, _, _, s)| s).collect()
}

/// Replaces `trigger.range` in `edit` with the accepted `suggestion`.
///
/// Mentions and channel links become atomic [`rune::Mark::Pill`] chips carrying their wire IDs so
/// people see display names while [`to_markup`] sends `<@id>`, `<!channel>`, `<!here>`, or `<#id>`.
pub fn accept_suggestion(edit: &mut TextEdit, trigger: &Trigger, suggestion: &Suggestion) {
    let start = clamp_boundary(&edit.text, trigger.range.start);
    let end = clamp_boundary(&edit.text, trigger.range.end).max(start);
    let needs_space = edit.text[end..].chars().next().is_none_or(|c| !c.is_whitespace());

    edit.undo_group(|e| match suggestion {
        Suggestion::Command(cmd) => {
            let replacement = format!("/{} ", cmd.name);
            splice(e, start..end, &replacement);
            e.set_caret(start + replacement.len());
        }
        Suggestion::Member { id, display_name, .. } => {
            e.replace_with_pill(start..end, format!("@{id}"), &format!("@{display_name}"));
            if needs_space {
                e.insert(" ");
            }
        }
        Suggestion::Group { id, handle, .. } => {
            e.replace_with_pill(start..end, format!("!{GROUP_PREFIX}{id}"), &format!("@{handle}"));
            if needs_space {
                e.insert(" ");
            }
        }
        Suggestion::Special { reach, label, .. } => {
            e.replace_with_pill(start..end, format!("!{}", reach.as_str()), &format!("@{label}"));
            if needs_space {
                e.insert(" ");
            }
        }
        Suggestion::Channel { id, name, .. } => {
            e.replace_with_pill(start..end, format!("#{id}"), &format!("#{name}"));
            if needs_space {
                e.insert(" ");
            }
        }
        Suggestion::Emoji { shortcode, .. } => {
            let text = if needs_space { format!(":{shortcode}: ") } else { format!(":{shortcode}:") };
            splice(e, start..end, &text);
            e.set_caret(start + text.len());
        }
    });
}

/// Converts a composer's text and mention pills into `rivet_core::markup` wire format.
///
/// Pills become `<@id>`, `<#id>`, `<!subteam^id>`, or `<!reach>`. Explicit safe links `<https://...|label>` stay
/// intact with `&` escaped inside; all other `<`, `>`, and `&` characters are escaped so plain text
/// cannot be mistaken for markup.
#[must_use]
pub fn to_markup(edit: &TextEdit) -> String {
    let text = &edit.text;
    let pills: Vec<(Range<usize>, String)> = edit.pills().map(|(r, id)| (r, id.to_owned())).collect();
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    let mut in_fence = false;

    for (range, id) in pills {
        if range.start > pos {
            escape_segment(&text[pos..range.start], &mut in_fence, &mut out);
        }
        if id.starts_with(['@', '#', '!']) {
            out.push('<');
            out.push_str(&id);
            out.push('>');
        } else {
            out.push_str(&rivet_core::markup::escape(&text[range.clone()]));
        }
        pos = range.end;
    }
    if pos < text.len() {
        escape_segment(&text[pos..], &mut in_fence, &mut out);
    }
    out
}

/// Decodes `&amp;` inside a stored link's URL or label while keeping `&lt;`, `&gt;`, and
/// already-escaped entity sequences intact so editing never splits `<url|label>`.
fn unescape_link_part(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        if let Some(after) = rest.strip_prefix("&amp;") {
            if after.starts_with("lt;") || after.starts_with("gt;") || after.starts_with("amp;") {
                out.push_str("&amp;");
            } else {
                out.push('&');
            }
            i += 5;
            continue;
        }
        let Some(c) = rest.chars().next() else { break };
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// Encodes a link's URL or label back to `mrkdwn` wire format without double-escaping `&lt;`,
/// `&gt;`, or preserved `&amp;` entity sequences.
fn escape_link_part(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        if rest.starts_with("&lt;") {
            out.push_str("&lt;");
            i += 4;
            continue;
        }
        if rest.starts_with("&gt;") {
            out.push_str("&gt;");
            i += 4;
            continue;
        }
        if let Some(after) = rest.strip_prefix("&amp;")
            && (after.starts_with("lt;") || after.starts_with("gt;") || after.starts_with("amp;"))
        {
            out.push_str("&amp;");
            i += 5;
            continue;
        }
        let Some(c) = rest.chars().next() else { break };
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
        i += c.len_utf8();
    }
    out
}

/// Escapes `seg` into `out`, preserving valid `<http(s)://...>` / `<mailto:...>` links outside
/// matched inline code and fenced code blocks using the parser's own code rules.
fn escape_segment(seg: &str, in_fence: &mut bool, out: &mut String) {
    let mut parts = seg.split('\n').peekable();
    while let Some(line) = parts.next() {
        if rivet_core::markup::advance_fence(line, in_fence) {
            out.push_str(&rivet_core::markup::escape(line));
        } else {
            escape_inline_line(line, out);
        }
        if parts.peek().is_some() {
            out.push('\n');
        }
    }
}

/// Escapes one non-fenced line, preserving explicit `<url>` / `<url|label>` links outside matched
/// inline code spans.
fn escape_inline_line(line: &str, out: &mut String) {
    let mut i = 0;
    while i < line.len() {
        let rest = &line[i..];
        let Some(c) = rest.chars().next() else { break };
        if c == '`'
            && let Some(len) = rivet_core::markup::inline_code_len(rest)
        {
            out.push_str(&rivet_core::markup::escape(&rest[..len]));
            i += len;
            continue;
        }
        if c == '<'
            && let Some((len, url, label)) = parse_link_entity(rest)
        {
            out.push('<');
            out.push_str(&escape_link_part(url));
            if let Some(label) = label {
                out.push('|');
                out.push_str(&escape_link_part(label));
            }
            out.push('>');
            i += len;
            continue;
        }
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
        i += c.len_utf8();
    }
}

/// Loads `rivet_core::markup` wire text back into a [`TextEdit`] with mention and channel pills
/// restored using display names from `names`.
#[must_use]
pub fn from_markup(source: &str, names: &dyn Names) -> TextEdit {
    let mut edit = TextEdit::default();
    let mut in_fence = false;
    let mut plain = String::new();
    let mut lines = source.split('\n').peekable();

    let flush = |plain: &mut String, edit: &mut TextEdit| {
        if !plain.is_empty() {
            edit.insert(plain);
            plain.clear();
        }
    };

    while let Some(line) = lines.next() {
        if rivet_core::markup::advance_fence(line, &mut in_fence) {
            plain.push_str(&rivet_core::markup::unescape(line));
        } else {
            let mut i = 0;
            while i < line.len() {
                let rest = &line[i..];
                let Some(c) = rest.chars().next() else { break };
                if c == '`'
                    && let Some(len) = rivet_core::markup::inline_code_len(rest)
                {
                    plain.push_str(&rivet_core::markup::unescape(&rest[..len]));
                    i += len;
                    continue;
                }
                if c == '<'
                    && let Some((len, entity)) = parse_wire_entity(rest)
                {
                    match entity {
                        WireEntity::Member(id) => {
                            flush(&mut plain, &mut edit);
                            let name = names.member(id).unwrap_or_else(|| "someone".to_owned());
                            edit.insert_pill(format!("@{id}"), &format!("@{name}"));
                        }
                        WireEntity::Channel(id) => {
                            flush(&mut plain, &mut edit);
                            let name = names.channel(id).unwrap_or_else(|| "private channel".to_owned());
                            edit.insert_pill(format!("#{id}"), &format!("#{name}"));
                        }
                        WireEntity::Group(id) => {
                            flush(&mut plain, &mut edit);
                            let handle = names.group(id).unwrap_or_else(|| "group".to_owned());
                            edit.insert_pill(format!("!{GROUP_PREFIX}{id}"), &format!("@{handle}"));
                        }
                        WireEntity::Everyone(reach) => {
                            flush(&mut plain, &mut edit);
                            let word = reach.as_str();
                            edit.insert_pill(format!("!{word}"), &format!("@{word}"));
                        }
                        WireEntity::Link { url, label } => {
                            plain.push('<');
                            plain.push_str(&unescape_link_part(url));
                            if let Some(label) = label {
                                plain.push('|');
                                plain.push_str(&unescape_link_part(label));
                            }
                            plain.push('>');
                        }
                    }
                    i += len;
                    continue;
                }
                if c == '&' {
                    if rest.starts_with("&amp;") {
                        plain.push('&');
                        i += 5;
                        continue;
                    }
                    if rest.starts_with("&lt;") {
                        plain.push('<');
                        i += 4;
                        continue;
                    }
                    if rest.starts_with("&gt;") {
                        plain.push('>');
                        i += 4;
                        continue;
                    }
                }
                plain.push(c);
                i += c.len_utf8();
            }
        }
        if lines.peek().is_some() {
            plain.push('\n');
        }
    }
    flush(&mut plain, &mut edit);
    edit.clear_history();
    edit
}

/// What stands before a user group's ID in `<!subteam^group-id>`.
const GROUP_PREFIX: &str = "subteam^";

/// Entity recognized inside `<...>` when restoring stored `mrkdwn`.
enum WireEntity<'a> {
    /// `<@member-id>`
    Member(MemberId),
    /// `<#channel-id>`
    Channel(ChannelId),
    /// `<!subteam^group-id>`, with or without a `|label`
    Group(GroupId),
    /// `<!channel>`, `<!here>`, or `<!everyone>`
    Everyone(Reach),
    /// `<https://...>` or `<https://...|label>`
    Link {
        /// Escaped URL string.
        url: &'a str,
        /// Optional escaped label string.
        label: Option<&'a str>,
    },
}

/// Parses one `<...>` entity starting at index 0 of `src`.
fn parse_wire_entity(src: &str) -> Option<(usize, WireEntity<'_>)> {
    let end = src[1..].find(['>', '<', '\n'])? + 1;
    if !src[end..].starts_with('>') {
        return None;
    }
    let inside = src[1..end].trim();
    if inside.is_empty() {
        return None;
    }
    let (target, label) = inside.split_once('|').map_or((inside, None), |(t, l)| (t, Some(l)));
    let entity = if let Some(id) = target.strip_prefix('@') {
        WireEntity::Member(id.parse().ok()?)
    } else if let Some(id) = target.strip_prefix('#') {
        WireEntity::Channel(id.parse().ok()?)
    } else if let Some(id) = target.strip_prefix('!').and_then(|word| word.strip_prefix(GROUP_PREFIX)) {
        WireEntity::Group(id.parse().ok()?)
    } else if let Some(word) = target.strip_prefix('!') {
        let reach = [Reach::Here, Reach::Channel, Reach::Everyone].into_iter().find(|r| r.as_str() == word)?;
        WireEntity::Everyone(reach)
    } else if has_safe_scheme(target) {
        WireEntity::Link { url: target, label: label.filter(|l| !l.is_empty()) }
    } else {
        return None;
    };
    Some((end + 1, entity))
}

/// Produces subtle syntax-highlight [`Span`]s for `mrkdwn` inside the composer, never overlapping
/// pill ranges.
#[must_use]
pub fn highlight_spans(edit: &TextEdit, colors: HighlightColors) -> Vec<Span> {
    let text = &edit.text;
    let pills: Vec<Range<usize>> = edit.pills().map(|(r, _)| r).collect();
    let overlaps_pill = |start: usize, end: usize| pills.iter().any(|p| p.start < end && start < p.end);

    let mut spans = Vec::new();
    let mut in_fence = false;
    let mut pos = 0;

    while pos <= text.len() {
        let end = text[pos..].find('\n').map_or(text.len(), |nl| pos + nl);
        let line = &text[pos..end];
        let was_in = in_fence;
        if rivet_core::markup::advance_fence(line, &mut in_fence) {
            if !overlaps_pill(pos, end) && pos < end {
                let is_delimiter = !was_in || !in_fence;
                let span = if is_delimiter { Span::new(pos, end).mono().color(colors.marker) } else { Span::new(pos, end).mono() };
                spans.push(span);
            }
        } else {
            let prefix = parse_line_prefix(line);
            let marker_start = pos + prefix.indent();
            let marker_end = pos + prefix.total_len();
            if marker_end > marker_start && !overlaps_pill(marker_start, marker_end) {
                spans.push(Span::new(marker_start, marker_end).color(colors.accent));
            }
            highlight_inline_line(text, pos, end, &pills, colors, &mut spans);
        }
        if end >= text.len() {
            break;
        }
        pos = end + 1;
    }
    spans
}

/// Appends inline syntax spans (`*bold*`, `_italic_`, `~strike~`, `` `code` ``, `<url|label>`) for
/// one line.
fn highlight_inline_line(
    text: &str,
    line_start: usize,
    line_end: usize,
    pills: &[Range<usize>],
    colors: HighlightColors,
    spans: &mut Vec<Span>,
) {
    let overlaps_pill = |start: usize, end: usize| pills.iter().any(|p| p.start < end && start < p.end);
    let line = &text[line_start..line_end];
    let mut i = 0;
    while i < line.len() {
        let rest = &line[i..];
        let Some(c) = rest.chars().next() else { break };
        let abs = line_start + i;
        if c == '`'
            && let Some(len) = rivet_core::markup::inline_code_len(rest)
        {
            let close = abs + len - 1;
            if !overlaps_pill(abs, abs + len) {
                spans.push(Span::new(abs, abs + 1).color(colors.marker).mono());
                let mut inner = Span::new(abs + 1, close).mono();
                inner.bg = Some(colors.code_bg);
                inner.bg_pad = 1.5;
                spans.push(inner);
                spans.push(Span::new(close, close + 1).color(colors.marker).mono());
            }
            i += len;
            continue;
        }
        if c == '<'
            && let Some((len, _, _)) = parse_link_entity(rest)
        {
            if !overlaps_pill(abs, abs + len) {
                spans.push(Span::new(abs, abs + len).color(colors.accent));
            }
            i += len;
            continue;
        }
        if matches!(c, '*' | '_' | '~') {
            let before = line[..i].chars().next_back();
            let opens = rest[1..].chars().next().is_some_and(|n| !n.is_whitespace() && n != c);
            if before.is_none_or(|b| !b.is_alphanumeric())
                && opens
                && let Some(close_rel) = find_inline_close(rest, c)
            {
                let close = abs + close_rel;
                if !overlaps_pill(abs, abs + 1) && !overlaps_pill(close, close + 1) {
                    spans.push(Span::new(abs, abs + 1).color(colors.marker));
                    if !overlaps_pill(abs + 1, close) {
                        let styled = match c {
                            '*' => Span::new(abs + 1, close).weight(650.0),
                            '_' => Span::new(abs + 1, close).italic(),
                            _ => Span::new(abs + 1, close).color(colors.marker),
                        };
                        spans.push(styled);
                    }
                    spans.push(Span::new(close, close + 1).color(colors.marker));
                }
                i += close_rel + 1;
                continue;
            }
        }
        i += c.len_utf8();
    }
}

/// Finds the matching closing offset for inline `marker` opening `src`, matching
/// `rivet_core::markup` rules.
fn find_inline_close(src: &str, marker: char) -> Option<usize> {
    let mut prev = marker;
    let mut i = marker.len_utf8();
    while i < src.len() {
        let rest = &src[i..];
        let Some(c) = rest.chars().next() else { break };
        if c == '\n' {
            return None;
        }
        if c == '`'
            && let Some(len) = rivet_core::markup::inline_code_len(rest)
        {
            prev = '`';
            i += len;
            continue;
        }
        if c == marker && i > 1 && !prev.is_whitespace() {
            let after = src[i + c.len_utf8()..].chars().next();
            if after.is_none_or(|a| !a.is_alphanumeric()) {
                return Some(i);
            }
        }
        prev = c;
        i += c.len_utf8();
    }
    None
}

#[cfg(test)]
mod tests {
    //! Unit tests for formatting, list continuation, suggestions, paste cleanup and markup
    //! round-trips.

    use std::collections::HashMap;

    use rivet_core::channel::{Channel, ChannelKind};
    use rivet_core::markup::{Block, Inline, Style, parse};
    use rivet_core::member::Member;
    use rivet_core::workspace::BootOutput;
    use rivet_core::{EventSeq, samples};
    use rune::{Key, Mods};

    use super::*;

    /// Simple in-memory name map used to verify `from_markup` and `to_markup` round-trips.
    struct TestNames {
        /// Member ID to display name.
        members: HashMap<MemberId, String>,
        /// Channel ID to channel name.
        channels: HashMap<ChannelId, String>,
    }

    impl Names for TestNames {
        fn member(&self, id: MemberId) -> Option<String> {
            self.members.get(&id).cloned()
        }

        fn channel(&self, id: ChannelId) -> Option<String> {
            self.channels.get(&id).cloned()
        }

        fn is_me(&self, _id: MemberId) -> bool {
            false
        }
    }

    /// Builds a minimal [`Store`] with members and channels for suggestion ranking tests.
    fn sample_store() -> (Store, MemberId, MemberId, MemberId, ChannelId, ChannelId) {
        let maya = MemberId::new();
        let tomas = MemberId::new();
        let yuki = MemberId::new();
        let general = ChannelId::new();
        let launch = ChannelId::new();
        let dm = ChannelId::new();
        let member = |id, display: &str, full: &str, title: &str| Member {
            id,
            display_name: display.into(),
            full_name: full.into(),
            title: title.into(),
            deactivated: false,
            ..samples::member()
        };
        let chan = |id, kind, name: &str| {
            samples::channel_entry(Channel {
                id,
                kind,
                name: name.into(),
                created_by: Some(maya),
                archived: false,
                is_default: id == general,
                member_count: 3,
                ..samples::channel()
            })
        };
        let boot = BootOutput {
            me: maya,
            members: vec![
                member(maya, "Maya", "Maya Okafor", "Product"),
                member(tomas, "Tomás", "Tomás Rivera", "Hardware"),
                member(yuki, "Yuki", "Yuki Tanaka", "Design"),
            ],
            channels: vec![
                chan(general, ChannelKind::Public, "general"),
                chan(launch, ChannelKind::Public, "launch-mk2"),
                chan(dm, ChannelKind::Dm, ""),
            ],
            groups: Vec::new(),
            unread_threads: 0,
            seq: EventSeq(1),
            ..samples::boot()
        };
        let store = Store::new(boot).expect("valid boot");
        (store, maya, tomas, yuki, general, launch)
    }

    /// Checks inline formatting toggles on selections, whitespace trimming, and empty carets.
    #[test]
    fn inline_formats_toggle_on_and_off_and_parse_as_markup() {
        let cases = [
            (Format::Bold, "*world*", Style { bold: true, ..Style::default() }),
            (Format::Italic, "_world_", Style { italic: true, ..Style::default() }),
            (Format::Strike, "~world~", Style { strike: true, ..Style::default() }),
            (Format::Code, "`world`", Style { code: true, ..Style::default() }),
        ];
        for (format, want_part, want_style) in cases {
            let mut edit = TextEdit::new("hello world!");
            edit.set_selection(6, 11);
            toggle_format(&mut edit, format);
            assert_eq!(edit.text, format!("hello {want_part}!"));
            assert!(active_formats(&edit).is_active(format));
            let blocks = parse(&to_markup(&edit));
            assert_eq!(
                blocks,
                vec![Block::Paragraph(vec![
                    Inline::Text { text: "hello ".into(), style: Style::default() },
                    Inline::Text { text: "world".into(), style: want_style },
                    Inline::Text { text: "!".into(), style: Style::default() },
                ])]
            );
            // Toggling a second time restores plain text cleanly.
            toggle_format(&mut edit, format);
            assert_eq!(edit.text, "hello world!");
            assert!(!active_formats(&edit).is_active(format));
        }

        // Empty selection inserts pair and toggles back off on second press.
        let mut empty = TextEdit::new("hi ");
        empty.set_caret(3);
        toggle_format(&mut empty, Format::Bold);
        assert_eq!(empty.text, "hi **");
        assert_eq!(empty.range(), (4, 4));
        toggle_format(&mut empty, Format::Bold);
        assert_eq!(empty.text, "hi ");
        assert_eq!(empty.range(), (3, 3));
    }

    /// Checks ordered lists, bulleted lists, quotes, and code blocks toggle cleanly and parse.
    #[test]
    fn block_formats_toggle_and_produce_valid_markup() {
        let mut edit = TextEdit::new("first\nsecond");
        edit.set_selection(0, edit.text.len());
        toggle_format(&mut edit, Format::BulletedList);
        assert_eq!(edit.text, "- first\n- second");
        assert!(active_formats(&edit).bulleted_list);
        assert!(matches!(parse(&to_markup(&edit)).as_slice(), [Block::List(items)] if items.len() == 2));

        // Switching directly from bulleted to ordered replaces prefixes cleanly.
        toggle_format(&mut edit, Format::OrderedList);
        assert_eq!(edit.text, "1. first\n2. second");
        assert!(active_formats(&edit).ordered_list);
        assert!(!active_formats(&edit).bulleted_list);

        // Toggling ordered again removes prefixes.
        toggle_format(&mut edit, Format::OrderedList);
        assert_eq!(edit.text, "first\nsecond");

        // Quote toggles on and off, and parses as Block::Quote.
        toggle_format(&mut edit, Format::Quote);
        assert_eq!(edit.text, "> first\n> second");
        assert!(active_formats(&edit).quote);
        assert!(matches!(parse(&to_markup(&edit)).as_slice(), [Block::Quote(_)]));
        toggle_format(&mut edit, Format::Quote);
        assert_eq!(edit.text, "first\nsecond");

        // Code block wraps and unwraps.
        toggle_format(&mut edit, Format::CodeBlock);
        assert_eq!(edit.text, "```\nfirst\nsecond\n```");
        assert!(active_formats(&edit).code_block);
        assert_eq!(parse(&to_markup(&edit)), vec![Block::Code { language: None, text: "first\nsecond".into() }]);
        toggle_format(&mut edit, Format::CodeBlock);
        assert_eq!(edit.text, "first\nsecond");
    }

    /// Checks link normalization, application, detection, and toggle removal.
    #[test]
    fn links_normalize_apply_and_toggle_off() {
        assert_eq!(normalize_link_url("example.com/docs"), Ok("https://example.com/docs".into()));
        assert_eq!(normalize_link_url("https://a.b/?x=1&y=2"), Ok("https://a.b/?x=1&y=2".into()));
        assert_eq!(normalize_link_url("mailto:hi@example.com"), Ok("mailto:hi@example.com".into()));
        assert!(normalize_link_url("").is_err());
        assert!(normalize_link_url("javascript:alert(1)").is_err());
        assert!(normalize_link_url("file:///etc/passwd").is_err());

        let mut edit = TextEdit::new("see the docs");
        apply_link(&mut edit, 4..12, "https://a.b/?x=1&y=2", "the docs");
        assert_eq!(edit.text, "see <https://a.b/?x=1&y=2|the docs>");
        edit.set_caret(10);
        assert!(active_formats(&edit).link);
        let wire = to_markup(&edit);
        assert_eq!(wire, "see <https://a.b/?x=1&amp;y=2|the docs>");
        assert_eq!(
            parse(&wire),
            vec![Block::Paragraph(vec![
                Inline::Text { text: "see ".into(), style: Style::default() },
                Inline::Link { url: "https://a.b/?x=1&y=2".into(), label: Some("the docs".into()), style: Style::default() },
            ])]
        );
        assert!(remove_link(&mut edit));
        assert_eq!(edit.text, "see the docs");
    }

    /// Checks continuing bulleted lists, ordered lists, and quotes on Enter, and ending them on a
    /// second Enter on an empty item.
    #[test]
    fn enter_continues_lists_and_quotes_and_ends_empty_items() {
        let mut edit = TextEdit::new("- first");
        assert!(continue_on_enter(&mut edit));
        assert_eq!(edit.text, "- first\n- ");
        // Second Enter on the empty bullet removes it.
        assert!(continue_on_enter(&mut edit));
        assert_eq!(edit.text, "- first\n");
        // Plain line does not continue so Enter sends.
        assert!(!continue_on_enter(&mut edit));

        let mut ordered = TextEdit::new("1. one\n2. three");
        ordered.set_caret(6);
        assert!(continue_on_enter(&mut ordered));
        assert_eq!(ordered.text, "1. one\n2. \n3. three");
        // Second Enter on empty `2. ` ends it.
        assert!(continue_on_enter(&mut ordered));
        assert_eq!(ordered.text, "1. one\n\n3. three");

        let mut quote = TextEdit::new("> hello");
        assert!(continue_on_enter(&mut quote));
        assert_eq!(quote.text, "> hello\n> ");
        assert!(continue_on_enter(&mut quote));
        assert_eq!(quote.text, "> hello\n");
    }

    /// Checks multi-byte UTF-8 safety with emoji, combining accents, and right-to-left Arabic text.
    #[test]
    fn unicode_emoji_accents_and_rtl_stay_on_char_boundaries() {
        let sample = "🎉 café مرحبا";
        let mut edit = TextEdit::new(sample);
        let cafe_start = sample.find("café").unwrap();
        let cafe_end = cafe_start + "café".len();
        edit.set_selection(cafe_start, cafe_end);
        toggle_format(&mut edit, Format::Bold);
        assert_eq!(edit.text, "🎉 *café* مرحبا");
        toggle_format(&mut edit, Format::Bold);
        assert_eq!(edit.text, sample);

        // RTL selection with italic toggle.
        let rtl_start = sample.find("مرحبا").unwrap();
        edit.set_selection(rtl_start, sample.len());
        toggle_format(&mut edit, Format::Italic);
        assert_eq!(edit.text, "🎉 café _مرحبا_");

        // Trigger detection right after emoji and RTL text.
        let mut mention = TextEdit::new("🎉 مرحبا @Tom");
        let trigger = detect_trigger(&mention).expect("trigger detected after RTL");
        assert_eq!(trigger.kind, TriggerKind::Mention);
        assert_eq!(trigger.query, "Tom");
        let (store, _, tomas, _, _, _) = sample_store();
        let found = suggestions_for(&store, &trigger);
        assert!(matches!(found.first(), Some(Suggestion::Member { id, .. }) if *id == tomas));
        accept_suggestion(&mut mention, &trigger, &found[0]);
        assert_eq!(mention.text, "🎉 مرحبا @Tomás ");
        assert_eq!(to_markup(&mention), format!("🎉 مرحبا <@{tomas}> "));
    }

    /// Checks ranking of word-prefix matches ahead of mid-word substring matches, and all three
    /// trigger kinds (`@`, `#`, `:`).
    #[test]
    fn suggestions_rank_word_prefixes_first_and_emit_ids() {
        assert!(match_rank("Maya Okafor", "ok") < match_rank("Bookkeeper", "ok"));
        assert!(match_rank("launch-mk2", "mk") < match_rank("amk", "mk"));
        assert_eq!(match_rank("general", "xyz"), None);

        let (store, maya, _, _, _, launch) = sample_store();

        // `@ok` matches "Maya Okafor" by word prefix on last name.
        let mut edit = TextEdit::new("Ask @ok");
        let trigger = detect_trigger(&edit).expect("mention trigger");
        let list = suggestions_for(&store, &trigger);
        assert!(matches!(list.first(), Some(Suggestion::Member { id, .. }) if *id == maya));
        accept_suggestion(&mut edit, &trigger, &list[0]);
        assert_eq!(edit.text, "Ask @Maya ");
        assert_eq!(to_markup(&edit), format!("Ask <@{maya}> "));

        // `@ch` finds `@channel`.
        let mut chan_mention = TextEdit::new("@ch");
        let trigger = detect_trigger(&chan_mention).expect("special mention trigger");
        let list = suggestions_for(&store, &trigger);
        assert!(matches!(list.first(), Some(Suggestion::Special { reach: Reach::Channel, .. })));
        accept_suggestion(&mut chan_mention, &trigger, &list[0]);
        assert_eq!(chan_mention.text, "@channel ");
        assert_eq!(to_markup(&chan_mention), "<!channel> ");

        // `#mk` matches `launch-mk2` by word prefix.
        let mut chan_edit = TextEdit::new("See #mk");
        let trigger = detect_trigger(&chan_edit).expect("channel trigger");
        let list = suggestions_for(&store, &trigger);
        assert!(matches!(list.first(), Some(Suggestion::Channel { id, .. }) if *id == launch));
        accept_suggestion(&mut chan_edit, &trigger, &list[0]);
        assert_eq!(chan_edit.text, "See #launch-mk2 ");
        assert_eq!(to_markup(&chan_edit), format!("See <#{launch}> "));

        // `:tad` matches `:tada:`.
        let mut emoji_edit = TextEdit::new("Nice :tad");
        let trigger = detect_trigger(&emoji_edit).expect("emoji trigger");
        let list = suggestions_for(&store, &trigger);
        assert!(matches!(list.first(), Some(Suggestion::Emoji { shortcode, .. }) if shortcode == "tada"));
        accept_suggestion(&mut emoji_edit, &trigger, &list[0]);
        assert_eq!(emoji_edit.text, "Nice :tada: ");

        // Email addresses, bare colons, and text inside inline code do not trigger.
        for no_trigger in ["maya@northwind.example", "Plan:", "10:42", "`@maya`"] {
            let e = TextEdit::new(no_trigger);
            assert!(detect_trigger(&e).is_none(), "{no_trigger:?} should not trigger");
        }
    }

    /// Checks `to_markup` and `from_markup` preserve mentions, channels, links, inline code,
    /// quotes, and escaped literal brackets cleanly across a round-trip and edits.
    #[test]
    fn markup_round_trips_mentions_links_and_escaped_text() {
        let member = MemberId::new();
        let channel = ChannelId::new();
        let names =
            TestNames { members: HashMap::from([(member, "Tomás".into())]), channels: HashMap::from([(channel, "firmware".into())]) };
        let wire = format!(
            "Hi <@{member}> in <#{channel}> &amp; <!here>: <https://a.b/x_(1)?x=1&amp;y=2|the docs> `&lt;@{member}&gt;` (1 &lt; 2)\n&gt; a &lt; b &amp; c"
        );
        let mut edit = from_markup(&wire, &names);
        assert_eq!(
            edit.text,
            format!("Hi @Tomás in #firmware & @here: <https://a.b/x_(1)?x=1&y=2|the docs> `<@{member}>` (1 < 2)\n> a < b & c")
        );
        assert_eq!(edit.pills().count(), 3);
        assert_eq!(to_markup(&edit), wire);

        // Editing text around mentions and changing a link label preserves IDs and inline code.
        edit.insert("!");
        let updated = to_markup(&edit);
        assert_eq!(updated, format!("{wire}!"));
    }

    /// Editing a message keeps its mention of a user group, also when the group isn't known.
    #[test]
    fn editing_keeps_a_group_mention() {
        let group = GroupId::new();
        let names = TestNames { members: HashMap::new(), channels: HashMap::new() };
        let mut edit = from_markup(&format!("Ask <!subteam^{group}|@design>"), &names);
        assert_eq!(edit.text, "Ask @group");
        edit.insert("!");
        assert_eq!(to_markup(&edit), format!("Ask <!subteam^{group}>!"));
    }

    /// Checks platform keyboard shortcuts match Slack's bindings on Linux, Windows, and macOS.
    #[test]
    fn slack_shortcuts_match_across_platforms() {
        let ctrl = Mods { ctrl: true, ..Mods::NONE };
        let ctrl_shift = Mods { ctrl: true, shift: true, ..Mods::NONE };
        let ctrl_alt_shift = Mods { ctrl: true, alt: true, shift: true, ..Mods::NONE };
        let cmd = Mods { logo: true, ..Mods::NONE };
        let cmd_shift = Mods { logo: true, shift: true, ..Mods::NONE };
        let cmd_alt_shift = Mods { logo: true, alt: true, shift: true, ..Mods::NONE };

        let cases = [
            ('b', ctrl, cmd, Format::Bold),
            ('i', ctrl, cmd, Format::Italic),
            ('x', ctrl_shift, cmd_shift, Format::Strike),
            ('u', ctrl_shift, cmd_shift, Format::Link),
            ('7', ctrl_shift, cmd_shift, Format::OrderedList),
            ('8', ctrl_shift, cmd_shift, Format::BulletedList),
            ('9', ctrl_shift, cmd_shift, Format::Quote),
            ('c', ctrl_shift, cmd_shift, Format::Code),
            ('c', ctrl_alt_shift, cmd_alt_shift, Format::CodeBlock),
        ];

        for (ch, pc_mods, mac_mods, want) in cases {
            let pc_ev = KeyEvent { key: Key::Command(ch), mods: pc_mods };
            let mac_ev = KeyEvent { key: Key::Command(ch), mods: mac_mods };
            assert_eq!(Format::from_key_event_on(&pc_ev, KeyPlatform::Linux), Some(want), "Linux {want:?}");
            assert_eq!(Format::from_key_event_on(&pc_ev, KeyPlatform::Windows), Some(want), "Windows {want:?}");
            assert_eq!(Format::from_key_event_on(&mac_ev, KeyPlatform::Mac), Some(want), "macOS {want:?}");

            // Physical Ctrl must not fire primary shortcuts on macOS, and Super/Logo must not fire
            // them on Linux or Windows.
            assert_eq!(Format::from_key_event_on(&pc_ev, KeyPlatform::Mac), None, "Ctrl must not match {want:?} on macOS");
            assert_eq!(Format::from_key_event_on(&mac_ev, KeyPlatform::Linux), None, "Super must not match {want:?} on Linux");
            assert_eq!(Format::from_key_event_on(&mac_ev, KeyPlatform::Windows), None, "Win must not match {want:?} on Windows");
        }

        // Bare `Mods::CMD` matches Primary on every platform, and the host's live modifier pair
        // matches `KeyPlatform::current()`.
        let bare_cmd = KeyEvent { key: Key::Command('b'), mods: Mods { cmd: true, ..Mods::NONE } };
        for platform in [KeyPlatform::Linux, KeyPlatform::Windows, KeyPlatform::Mac] {
            assert_eq!(Format::from_key_event_on(&bare_cmd, platform), Some(Format::Bold));
        }
        let host_primary = if cfg!(target_os = "macos") {
            Mods { cmd: true, logo: true, ..Mods::NONE }
        } else {
            Mods { cmd: true, ctrl: true, ..Mods::NONE }
        };
        assert_eq!(
            Format::from_key_event_on(&KeyEvent { key: Key::Command('b'), mods: host_primary }, KeyPlatform::current()),
            Some(Format::Bold)
        );
    }

    /// Checks unmatched backticks leave following mentions and links intact across edits, while
    /// matched inline code keeps them literal.
    #[test]
    fn unmatched_backtick_preserves_mentions_and_links_across_edits() {
        let member = MemberId::new();
        let names = TestNames { members: HashMap::from([(member, "Maya".into())]), channels: HashMap::new() };
        let wire = format!("Check `foo with <@{member}> and <https://example.com|docs>");
        let mut edit = from_markup(&wire, &names);
        assert_eq!(edit.text, "Check `foo with @Maya and <https://example.com|docs>");
        assert_eq!(edit.pills().count(), 1, "mention after unmatched backtick must keep its pill");
        assert_eq!(to_markup(&edit), wire);

        // An unrelated edit keeps the mention ID and link intact.
        edit.insert(" soon");
        assert_eq!(to_markup(&edit), format!("{wire} soon"));

        // Inside matched inline code, mentions stay literal text without creating a pill.
        let coded = format!("Use `&lt;@{member}&gt;` then ` and <@{member}>");
        let coded_edit = from_markup(&coded, &names);
        assert_eq!(coded_edit.pills().count(), 1, "only the mention outside matched inline code becomes a pill");
        assert_eq!(to_markup(&coded_edit), coded);
    }

    /// Checks link labels with escaped `<` and `>` survive editing and round-trip without splitting.
    #[test]
    fn editing_keeps_escaped_brackets_inside_links() {
        let names = TestNames { members: HashMap::new(), channels: HashMap::new() };
        let wire = "See <https://example.com|a &gt; b &lt; c &amp; d>";
        let mut edit = from_markup(wire, &names);
        assert_eq!(edit.text, "See <https://example.com|a &gt; b &lt; c & d>");
        assert_eq!(to_markup(&edit), wire);

        edit.insert("!");
        let saved = to_markup(&edit);
        assert_eq!(saved, "See <https://example.com|a &gt; b &lt; c &amp; d>!");
        assert_eq!(
            parse(&saved),
            vec![Block::Paragraph(vec![
                Inline::Text { text: "See ".into(), style: Style::default() },
                Inline::Link { url: "https://example.com".into(), label: Some("a > b < c & d".into()), style: Style::default() },
                Inline::Text { text: "!".into(), style: Style::default() },
            ])]
        );

        // Creating a link whose label contains `<` or `>` via the link bar escapes them cleanly.
        let mut fresh = TextEdit::new("check label");
        apply_link(&mut fresh, 6..11, "https://example.com", "a > b");
        assert_eq!(fresh.text, "check <https://example.com|a &gt; b>");
        assert_eq!(to_markup(&fresh), "check <https://example.com|a &gt; b>");
        fresh.set_caret(10);
        assert!(remove_link(&mut fresh));
        assert_eq!(fresh.text, "check a > b");
    }

    /// Checks opening tricky stored messages for editing and saving unchanged produces the exact
    /// same wire text.
    #[test]
    fn tricky_stored_messages_round_trip_unchanged() {
        let member = MemberId::new();
        let channel = ChannelId::new();
        let names =
            TestNames { members: HashMap::from([(member, "Tomás".into())]), channels: HashMap::from([(channel, "launch-mk2".into())]) };
        let cases = [
            format!("Unmatched ` backtick before <@{member}> and <#{channel}>"),
            format!("Matched `&lt;@{member}&gt;` then unmatched ` before <!here>"),
            "Link with gt: <https://example.com|a &gt; b>".to_owned(),
            "Link with lt and amp: <https://example.com/?x=1&amp;y=2|a &lt; b &amp; c>".to_owned(),
            "Link with literal entity: <https://example.com|a &amp;gt; b &amp;amp; c>".to_owned(),
            "Wikipedia <https://en.wikipedia.org/wiki/Rivet_(tool)|Rivet (tool)>".to_owned(),
            format!("```\nlet x = &lt;@{member}&gt; &amp;&amp; a &gt; b;\n```\nafter <@{member}>"),
            format!("```&lt;@{member}&gt;```\noutside <@{member}>"),
            format!("&gt; quoted &lt;x&gt; for <@{member}>\n* star item\n- dash item\n1. first"),
            format!("🎉 café مرحبا <@{member}> :tada: (1 &lt; 2 &amp; 3 &gt; 2)"),
        ];
        for stored in cases {
            let edit = from_markup(&stored, &names);
            assert_eq!(to_markup(&edit), stored, "round-trip mismatch for {stored:?}");
        }
    }

    /// Checks `* ` bulleted lists continue on Enter, end on a second Enter, and toggle cleanly
    /// without mistaking `*bold*` text for a list.
    #[test]
    fn star_lists_continue_and_end_like_dash_lists() {
        let mut edit = TextEdit::new("* first");
        assert!(active_formats(&edit).bulleted_list);
        assert!(continue_on_enter(&mut edit));
        assert_eq!(edit.text, "* first\n* ");
        assert!(continue_on_enter(&mut edit));
        assert_eq!(edit.text, "* first\n");
        assert!(!continue_on_enter(&mut edit));

        // Indented star items keep their indentation.
        let mut nested = TextEdit::new("  * child");
        assert!(continue_on_enter(&mut nested));
        assert_eq!(nested.text, "  * child\n  * ");

        // Toggling bulleted list removes `* ` just like `- `.
        let mut toggle = TextEdit::new("* item");
        toggle_format(&mut toggle, Format::BulletedList);
        assert_eq!(toggle.text, "item");

        // Bold text starting with `*` is not a bullet list and still submits on Enter.
        let mut bold = TextEdit::new("*bold*");
        assert!(!active_formats(&bold).bulleted_list);
        assert!(!continue_on_enter(&mut bold));
    }

    /// Checks inline formatting expands partial words, trims surrounding spaces, and handles
    /// multi-line selections so `rivet_core::markup` always parses styled text instead of literal
    /// markers.
    #[test]
    fn formatting_expands_partial_words_spaces_and_multiline_into_valid_markup() {
        // Partial word `ell` inside `hello` expands to `*hello*` for `*`, `_`, and `~`.
        for (format, marker, want_style) in [
            (Format::Bold, '*', Style { bold: true, ..Style::default() }),
            (Format::Italic, '_', Style { italic: true, ..Style::default() }),
            (Format::Strike, '~', Style { strike: true, ..Style::default() }),
        ] {
            let mut edit = TextEdit::new("hello");
            edit.set_selection(1, 4);
            toggle_format(&mut edit, format);
            assert_eq!(edit.text, format!("{marker}hello{marker}"));
            assert_eq!(parse(&to_markup(&edit)), vec![Block::Paragraph(vec![Inline::Text { text: "hello".into(), style: want_style }])]);
            toggle_format(&mut edit, format);
            assert_eq!(edit.text, "hello");
        }

        // Empty caret inside a word formats the whole word rather than inserting `he**llo`.
        let mut mid = TextEdit::new("hello");
        mid.set_caret(2);
        toggle_format(&mut mid, Format::Bold);
        assert_eq!(mid.text, "*hello*");
        toggle_format(&mut mid, Format::Bold);
        assert_eq!(mid.text, "hello");

        // Leading and trailing spaces around a partial word stay outside the markers.
        let mut spaced = TextEdit::new("  hello  ");
        spaced.set_selection(0, 5);
        toggle_format(&mut spaced, Format::Bold);
        assert_eq!(spaced.text, "  *hello*  ");
        assert_eq!(
            parse(&to_markup(&spaced)),
            vec![Block::Paragraph(vec![
                Inline::Text { text: "  ".into(), style: Style::default() },
                Inline::Text { text: "hello".into(), style: Style { bold: true, ..Style::default() } },
                Inline::Text { text: "  ".into(), style: Style::default() },
            ])]
        );

        // Partial words spanning a space expand both ends cleanly.
        let mut two_words = TextEdit::new("hello world");
        two_words.set_selection(3, 8);
        toggle_format(&mut two_words, Format::Bold);
        assert_eq!(two_words.text, "*hello world*");
        toggle_format(&mut two_words, Format::Bold);
        assert_eq!(two_words.text, "hello world");

        // Underscore words expand past internal underscores for italic instead of leaving `__`.
        let mut snake = TextEdit::new("snake_case_name");
        snake.set_selection(6, 10);
        assert!(!active_formats(&snake).italic);
        toggle_format(&mut snake, Format::Italic);
        assert_eq!(snake.text, "_snake_case_name_");
        assert_eq!(
            parse(&to_markup(&snake)),
            vec![Block::Paragraph(vec![Inline::Text {
                text: "snake_case_name".into(),
                style: Style { italic: true, ..Style::default() }
            }])]
        );
        toggle_format(&mut snake, Format::Italic);
        assert_eq!(snake.text, "snake_case_name");

        // Multi-line selection with partial words, blank lines, and surrounding spaces.
        let mut multi = TextEdit::new("hello world\n\n  foo bar  ");
        multi.set_selection(2, 20);
        toggle_format(&mut multi, Format::Bold);
        assert_eq!(multi.text, "*hello world*\n\n  *foo bar*  ");
        let parsed = parse(&to_markup(&multi));
        assert_eq!(
            parsed,
            vec![Block::Paragraph(vec![
                Inline::Text { text: "hello world".into(), style: Style { bold: true, ..Style::default() } },
                Inline::Text { text: "\n\n  ".into(), style: Style::default() },
                Inline::Text { text: "foo bar".into(), style: Style { bold: true, ..Style::default() } },
                Inline::Text { text: "  ".into(), style: Style::default() },
            ])]
        );
        toggle_format(&mut multi, Format::Bold);
        assert_eq!(multi.text, "hello world\n\n  foo bar  ");

        // Multi-line selection over list items keeps bullet prefixes outside bold markers.
        let mut list = TextEdit::new("- hello\n- world");
        list.set_selection(0, list.text.len());
        toggle_format(&mut list, Format::Bold);
        assert_eq!(list.text, "- *hello*\n- *world*");
        assert!(matches!(parse(&to_markup(&list)).as_slice(), [Block::List(items)] if items.len() == 2));
        toggle_format(&mut list, Format::Bold);
        assert_eq!(list.text, "- hello\n- world");
    }

    /// Checks stale, out-of-bounds, reversed, or mid-character byte ranges clamp safely on UTF-8
    /// boundaries without panicking.
    #[test]
    fn stale_byte_ranges_clamp_safely_on_utf8_boundaries() {
        let mut edit = TextEdit::new("🎉 café مرحبا");
        // Byte 1 is inside the 4-byte emoji; 99 is past the end.
        apply_link(&mut edit, 1..99, "https://example.com", "docs");
        assert!(edit.text.contains("<https://example.com|docs>"));

        let mut rev = TextEdit::new("🎉 café");
        let (stale_start, stale_end) = (6, 2);
        let trigger = Trigger { kind: TriggerKind::Emoji, range: stale_start..stale_end, query: "tada".into() };
        accept_suggestion(
            &mut rev,
            &trigger,
            &Suggestion::Emoji { shortcode: "tada".into(), glyph: Some("🎉"), custom_id: None, detail: None },
        );
        assert!(rev.text.contains(":tada:"));
    }

    /// Checks plain-text paste normalization preserves line breaks across line-ending styles.
    #[test]
    fn clean_paste_keeps_plain_text_and_line_breaks() {
        assert_eq!(clean_paste("a\r\nb\rc\u{2028}d\u{2029}e"), "a\nb\nc\nd\ne");
        assert_eq!(clean_paste("🎉 café\r\nمرحبا"), "🎉 café\nمرحبا");
    }

    /// Checks enabled user groups rank below equally-matching people, disabled groups stay hidden,
    /// and accepting a group suggestion emits the `<!subteam^id>` token the server reads.
    #[test]
    fn group_suggestions_rank_below_equal_people_skip_disabled_and_emit_subteam_token() {
        use rivet_core::Event;
        use rivet_core::group::Group;

        let (mut store, _, _, _, _, _) = sample_store();
        let dev = MemberId::new();
        store.apply(
            rivet_core::EventSeq(10),
            Event::MemberUpdated {
                member: Member {
                    id: dev,
                    display_name: "Dev".into(),
                    full_name: "Dev Patel".into(),
                    title: "Firmware".into(),
                    ..samples::member()
                },
            },
        );
        let design = Group { id: GroupId::new(), description: "Enclosures and print".into(), member_count: 3, ..samples::group() };
        let legacy = Group {
            id: GroupId::new(),
            name: "Deprecated".into(),
            handle: "deprecated".into(),
            member_count: 2,
            disabled: true,
            ..samples::group()
        };
        store.apply(rivet_core::EventSeq(11), Event::GroupUpdated { group: design.clone() });
        store.apply(rivet_core::EventSeq(12), Event::GroupUpdated { group: legacy.clone() });

        // `@de` matches both person `Dev` and group `@design` at rank 0; `Dev` comes first, and
        // disabled `@deprecated` is omitted.
        let mut edit = TextEdit::new("Looping in @de");
        let trigger = detect_trigger(&edit).expect("mention trigger");
        let list = suggestions_for(&store, &trigger);
        assert!(matches!(list.first(), Some(Suggestion::Member { id, .. }) if *id == dev), "expected Dev first: {list:?}");
        assert!(
            matches!(
                list.get(1),
                Some(Suggestion::Group { id, handle, name, member_count })
                    if *id == design.id && handle == "design" && name == "Design" && *member_count == 3
            ),
            "expected @design second: {list:?}"
        );
        assert!(!list.iter().any(|s| matches!(s, Suggestion::Group { id, .. } if *id == legacy.id)));

        accept_suggestion(&mut edit, &trigger, &list[1]);
        assert_eq!(edit.text, "Looping in @design ");
        assert_eq!(to_markup(&edit), format!("Looping in <!subteam^{}> ", design.id));
    }

    /// Checks that the index keeps every matching emoji in catalog order, including secondary shortcodes.
    #[test]
    fn emoji_candidates_preserve_shortcode_matches() {
        for query in ["smile", "SMI", "umb", "satisfied", "+1", "100", "_heart", "t-rex", "wave", ""] {
            let matches = |item: &&emojis::Emoji| item.shortcodes().any(|code| match_rank(code, query).is_some());
            let expected: Vec<_> = emojis::iter().filter(matches).collect();
            let actual: Vec<_> = emoji_candidates(query).filter(matches).collect();
            assert_eq!(actual, expected, "shortcode query {query:?}");
        }
    }
}
