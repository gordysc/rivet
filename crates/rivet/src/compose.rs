//! Message composition logic without UI: formatting, list continuation, suggestions and markup.
//!
//! Everything here operates on plain text, [`TextEdit`] values and [`Store`] lookups so unit tests
//! can cover formatting toggles, character-boundary safety, suggestion ranking and `mrkdwn`
//! round-trips without opening a window.

use std::ops::Range;

use rivet_client::store::Store;
use rivet_core::channel::ChannelKind;
use rivet_core::markup::Reach;
use rivet_core::{ChannelId, MemberId, MessageId};
use rune::{Chord, ChordKey, ChordMod, Color, KeyEvent, KeyPlatform, Span, TextEdit, Tx};

use crate::app::Place;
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

    /// Slack keyboard shortcut for this format (Cmd on macOS, Ctrl on Linux and Windows).
    #[must_use]
    pub const fn shortcut(self) -> Chord {
        match self {
            Self::Bold => Chord::new(ChordKey::Char('b')).with(ChordMod::Primary),
            Self::Italic => Chord::new(ChordKey::Char('i')).with(ChordMod::Primary),
            Self::Strike => Chord::new(ChordKey::Char('x')).with(ChordMod::Primary).with(ChordMod::Shift),
            Self::Link => Chord::new(ChordKey::Char('u')).with(ChordMod::Primary).with(ChordMod::Shift),
            Self::OrderedList => Chord::new(ChordKey::Char('7')).with(ChordMod::Primary).with(ChordMod::Shift),
            Self::BulletedList => Chord::new(ChordKey::Char('8')).with(ChordMod::Primary).with(ChordMod::Shift),
            Self::Quote => Chord::new(ChordKey::Char('9')).with(ChordMod::Primary).with(ChordMod::Shift),
            Self::Code => Chord::new(ChordKey::Char('c')).with(ChordMod::Primary).with(ChordMod::Shift),
            Self::CodeBlock => Chord::new(ChordKey::Char('c')).with(ChordMod::Primary).with(ChordMod::Alt).with(ChordMod::Shift),
        }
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
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ComposerState {
    /// Suggestion popup navigation and dismissal state.
    pub suggestions: SuggestionState,
    /// Open inline link editor, if the user clicked Link or pressed its shortcut.
    pub link: Option<LinkEditor>,
}

/// State of a message being edited in place.
#[derive(Clone, Debug, PartialEq)]
pub struct Editing {
    /// The message being edited.
    pub message: MessageId,
    /// The channel or thread where the message lives, so focus returns there on finish or cancel.
    pub place: Place,
    /// The editable text and mention pills.
    pub edit: TextEdit,
    /// Canonical trimmed `mrkdwn` produced when editing began, so an unchanged save sends nothing.
    pub original_markup: String,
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
    /// A Unicode emoji inserted as `:shortcode:`.
    Emoji {
        /// Canonical shortcode without colons.
        shortcode: String,
        /// Unicode emoji glyph.
        glyph: &'static str,
    },
}

impl Suggestion {
    /// Stable unique identifier used as the popup row ID and test key suffix.
    #[must_use]
    pub fn id(&self) -> String {
        match self {
            Self::Member { id, .. } => format!("member-{id}"),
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
    let b = clamp_boundary(&edit.text, range.end);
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
    /// `- ` or `• ` bullet list prefix.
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
    if rest.starts_with("- ") {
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

/// Returns whether `byte` falls strictly inside a fenced code block (between an opening ` ``` `
/// line and its closing ` ``` ` line or the end of the text).
fn fenced_block_at(text: &str, byte: usize) -> Option<(usize, usize)> {
    let at = clamp_boundary(text, byte);
    let mut open_start: Option<usize> = None;
    let mut pos = 0;
    loop {
        let end = text[pos..].find('\n').map_or(text.len(), |nl| pos + nl);
        let line = &text[pos..end];
        let trimmed = line.trim_start();
        let is_fence = trimmed.starts_with("```");
        if is_fence {
            if let Some(start) = open_start {
                if at >= start && at <= end {
                    return Some((start, end));
                }
                open_start = None;
            } else {
                // Single-line fence ```code``` counts as a self-contained code block on that line.
                if let Some(rest) = trimmed.strip_prefix("```")
                    && rest.trim_end().ends_with("```")
                    && rest.trim().len() >= 3
                {
                    if at >= pos && at <= end {
                        return Some((pos, end));
                    }
                } else {
                    open_start = Some(pos);
                }
            }
        }
        if end >= text.len() {
            break;
        }
        pos = end + 1;
    }
    open_start.filter(|&start| at >= start).map(|start| (start, text.len()))
}

/// Finds an enclosing inline `marker...marker` span on the current line containing `pos`, returning
/// `(open_byte, close_byte)`.
fn enclosing_inline(text: &str, pos: usize, marker: char) -> Option<(usize, usize)> {
    let pos = clamp_boundary(text, pos);
    let (line_start, line_end) = line_bounds(text, pos);
    let line = &text[line_start..line_end];
    let rel = pos - line_start;
    let m_len = marker.len_utf8();

    // Scan left-to-right for matched pairs of `marker` so nested or repeated spans pair accurately.
    let mut open: Option<usize> = None;
    let mut i = 0;
    while i < line.len() {
        let Some(c) = line[i..].chars().next() else { break };
        if c == marker {
            if let Some(start) = open {
                // A closing marker must follow non-whitespace (or be immediately adjacent for `**`).
                let prev = line[start + m_len..i].chars().next_back();
                let after = line[i + m_len..].chars().next();
                let closes = if i == start + m_len {
                    true
                } else {
                    prev.is_some_and(|p| !p.is_whitespace()) && (marker == '`' || after.is_none_or(|a| !a.is_alphanumeric()))
                };
                if closes {
                    if rel >= start && rel <= i + m_len {
                        return Some((line_start + start, line_start + i));
                    }
                    open = None;
                }
            } else {
                let before = line[..i].chars().next_back();
                let next = line[i + m_len..].chars().next();
                let boundary = marker == '`' || before.is_none_or(|b| !b.is_alphanumeric());
                let opens = next.is_some_and(|n| n == marker || !n.is_whitespace());
                if boundary && opens {
                    open = Some(i);
                }
            }
        }
        i += c.len_utf8();
    }
    None
}

/// Toggles an inline `mrkdwn` delimiter (`*`, `_`, `~`, or `` ` ``) around the current selection or
/// caret.
fn toggle_inline(edit: &mut TextEdit, marker: char) {
    let m_str = marker.to_string();
    let m_len = m_str.len();
    let (a, b) = edit.range();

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

    // Trim surrounding whitespace so markers hug visible text as `rivet_core::markup` requires.
    let slice = &edit.text[a..b];
    let lead_ws = slice.len() - slice.trim_start().len();
    let trail_ws = slice.len() - slice.trim_end().len();
    let inner_a = a + lead_ws;
    let inner_b = b.saturating_sub(trail_ws);

    if inner_a >= inner_b {
        edit.undo_group(|e| {
            let pair = format!("{marker}{marker}");
            splice(e, a..b, &pair);
            e.set_caret(a + m_len);
        });
        return;
    }

    let selected = &edit.text[inner_a..inner_b];
    let wrapped_inside = selected.len() >= 2 * m_len && selected.starts_with(marker) && selected.ends_with(marker);
    let wrapped_outside = inner_a >= m_len && edit.text[..inner_a].ends_with(marker) && edit.text[inner_b..].starts_with(marker);

    if wrapped_inside {
        edit.undo_group(|e| {
            splice(e, inner_b - m_len..inner_b, "");
            splice(e, inner_a..inner_a + m_len, "");
            e.set_selection(inner_a, inner_b - 2 * m_len);
        });
    } else if wrapped_outside {
        edit.undo_group(|e| {
            splice(e, inner_b..inner_b + m_len, "");
            splice(e, inner_a - m_len..inner_a, "");
            e.set_selection(inner_a - m_len, inner_b - m_len);
        });
    } else {
        edit.undo_group(|e| {
            // Insert the closing marker first so `inner_a` stays valid.
            splice(e, inner_b..inner_b, &m_str);
            splice(e, inner_a..inner_a, &m_str);
            e.set_selection(inner_a + m_len, inner_b + m_len);
        });
    }
}

/// Wraps or unwraps each non-empty line slice within a multi-line selection `a..b`.
fn toggle_inline_multiline(edit: &mut TextEdit, a: usize, b: usize, marker: char) {
    let m_str = marker.to_string();
    let m_len = m_str.len();
    let mut segments: Vec<(usize, usize)> = Vec::new();
    let mut cursor = a;
    for part in edit.text[a..b].split('\n') {
        let seg_start = cursor;
        let seg_end = cursor + part.len();
        let trimmed = part.trim();
        if !trimmed.is_empty() {
            let lead = part.len() - part.trim_start().len();
            let trail = part.len() - part.trim_end().len();
            segments.push((seg_start + lead, seg_end - trail));
        }
        cursor = seg_end + 1;
    }
    if segments.is_empty() {
        return;
    }
    let all_wrapped = segments.iter().all(|&(s, e)| {
        let slice = &edit.text[s..e];
        (slice.len() >= 2 * m_len && slice.starts_with(marker) && slice.ends_with(marker))
            || (s >= m_len && edit.text[..s].ends_with(marker) && edit.text[e..].starts_with(marker))
    });
    let mut new_a = a;
    let mut new_b = b;
    edit.undo_group(|e| {
        // Edit from bottom to top so earlier byte offsets remain valid.
        for &(s, end) in segments.iter().rev() {
            let slice = &e.text[s..end];
            if all_wrapped {
                if slice.len() >= 2 * m_len && slice.starts_with(marker) && slice.ends_with(marker) {
                    splice(e, end - m_len..end, "");
                    splice(e, s..s + m_len, "");
                    new_b = new_b.saturating_sub(2 * m_len);
                } else if s >= m_len && e.text[..s].ends_with(marker) && e.text[end..].starts_with(marker) {
                    splice(e, end..end + m_len, "");
                    splice(e, s - m_len..s, "");
                    if s <= new_a {
                        new_a = new_a.saturating_sub(m_len);
                    }
                    new_b = new_b.saturating_sub(2 * m_len);
                }
            } else if !(slice.len() >= 2 * m_len && slice.starts_with(marker) && slice.ends_with(marker)) {
                splice(e, end..end, &m_str);
                splice(e, s..s, &m_str);
                new_b += 2 * m_len;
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
            let slice = edit.text[a..b].trim();
            let m_len = marker.len_utf8();
            let inside = slice.len() >= 2 * m_len && slice.starts_with(marker) && slice.ends_with(marker);
            let outside = a >= m_len && edit.text[..a].ends_with(marker) && edit.text[b..].starts_with(marker);
            inside || outside || enclosing_inline(&edit.text, a, marker).is_some_and(|(o, c)| b <= c + m_len && a >= o)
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
    let plain = link.label.unwrap_or(link.url);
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
pub fn apply_link(edit: &mut TextEdit, range: Range<usize>, url: &str, label: &str) {
    let label = label.trim().replace(['<', '>', '|', '\n', '\r'], " ");
    let formatted = if label.is_empty() || label == url { format!("<{url}>") } else { format!("<{url}|{label}>") };
    let start = clamp_boundary(&edit.text, range.start);
    edit.undo_group(|e| {
        splice(e, range, &formatted);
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
        LinePrefix::Bullet { .. } => format!("\n{indent}- "),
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
    match trigger.kind {
        TriggerKind::Mention => mention_suggestions(store, &trigger.query),
        TriggerKind::Channel => channel_suggestions(store, &trigger.query),
        TriggerKind::Emoji => emoji_suggestions(&trigger.query),
    }
}

/// Collects and ranks `@` member, `@channel`, and `@here` suggestions.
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
            // When query is empty, show active members first, then @channel/@here, then away members.
            if empty_query { if active { 0 } else { 2 } } else { 0 },
            sort_name,
            Suggestion::Member { id: member.id, display_name: member.display_name.clone(), detail, active },
        ));
    }

    for (reach, label, detail) in
        [(Reach::Channel, "channel", "Notify everyone in this channel"), (Reach::Here, "here", "Notify active members here")]
    {
        let Some(rank) = match_rank(label, query) else { continue };
        ranked.push((rank, u8::from(empty_query), label.to_owned(), Suggestion::Special { reach, label, detail }));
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

/// Collects and ranks `:` emoji suggestions from the `emojis` catalog.
fn emoji_suggestions(query: &str) -> Vec<Suggestion> {
    let mut ranked: Vec<(u8, usize, String, &'static str)> = Vec::new();
    for emoji in emojis::iter() {
        let best = emoji.shortcodes().filter_map(|code| match_rank(code, query).map(|rank| (rank, code.len(), code))).min();
        if let Some((rank, len, code)) = best {
            ranked.push((rank, len, code.to_owned(), emoji.as_str()));
        }
    }
    ranked.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    ranked.into_iter().take(MAX_SUGGESTIONS).map(|(_, _, shortcode, glyph)| Suggestion::Emoji { shortcode, glyph }).collect()
}

/// Replaces `trigger.range` in `edit` with the accepted `suggestion`.
///
/// Mentions and channel links become atomic [`rune::Mark::Pill`] chips carrying their wire IDs so
/// people see display names while [`to_markup`] sends `<@id>`, `<!channel>`, `<!here>`, or `<#id>`.
pub fn accept_suggestion(edit: &mut TextEdit, trigger: &Trigger, suggestion: &Suggestion) {
    let start = clamp_boundary(&edit.text, trigger.range.start);
    let end = clamp_boundary(&edit.text, trigger.range.end);
    let needs_space = edit.text[end..].chars().next().is_none_or(|c| !c.is_whitespace());

    edit.undo_group(|e| match suggestion {
        Suggestion::Member { id, display_name, .. } => {
            e.replace_with_pill(start..end, format!("@{id}"), &format!("@{display_name}"));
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
/// Pills become `<@id>`, `<#id>`, or `<!reach>`. Explicit safe links `<https://...|label>` stay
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

/// Escapes `seg` into `out`, preserving valid `<http(s)://...>` / `<mailto:...>` links outside
/// inline code and fenced code blocks.
fn escape_segment(seg: &str, in_fence: &mut bool, out: &mut String) {
    let mut parts = seg.split('\n').peekable();
    while let Some(line) = parts.next() {
        if line.trim_start().starts_with("```") {
            let trimmed = line.trim_start();
            let single_line = trimmed.strip_prefix("```").is_some_and(|rest| rest.trim_end().ends_with("```") && rest.trim().len() >= 3);
            if !single_line {
                *in_fence = !*in_fence;
            }
            out.push_str(&rivet_core::markup::escape(line));
        } else if *in_fence {
            out.push_str(&rivet_core::markup::escape(line));
        } else {
            escape_inline_line(line, out);
        }
        if parts.peek().is_some() {
            out.push('\n');
        }
    }
}

/// Escapes one non-fenced line, preserving explicit `<url>` / `<url|label>` links outside backticks.
fn escape_inline_line(line: &str, out: &mut String) {
    let mut i = 0;
    let mut in_code = false;
    while i < line.len() {
        let rest = &line[i..];
        let Some(c) = rest.chars().next() else { break };
        if c == '`' {
            in_code = !in_code;
            out.push('`');
            i += 1;
            continue;
        }
        if !in_code
            && c == '<'
            && let Some((len, url, label)) = parse_link_entity(rest)
        {
            out.push('<');
            out.push_str(&rivet_core::markup::escape(url));
            if let Some(label) = label {
                out.push('|');
                out.push_str(&rivet_core::markup::escape(label));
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
        if line.trim_start().starts_with("```") {
            let trimmed = line.trim_start();
            let single_line = trimmed.strip_prefix("```").is_some_and(|rest| rest.trim_end().ends_with("```") && rest.trim().len() >= 3);
            if !single_line {
                in_fence = !in_fence;
            }
            plain.push_str(&rivet_core::markup::unescape(line));
        } else if in_fence {
            plain.push_str(&rivet_core::markup::unescape(line));
        } else {
            let mut i = 0;
            let mut in_code = false;
            while i < line.len() {
                let rest = &line[i..];
                let Some(c) = rest.chars().next() else { break };
                if c == '`' {
                    in_code = !in_code;
                    plain.push('`');
                    i += 1;
                    continue;
                }
                if !in_code
                    && c == '<'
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
                        WireEntity::Everyone(reach) => {
                            flush(&mut plain, &mut edit);
                            let word = reach.as_str();
                            edit.insert_pill(format!("!{word}"), &format!("@{word}"));
                        }
                        WireEntity::Link { url, label } => {
                            plain.push('<');
                            plain.push_str(&rivet_core::markup::unescape(url));
                            if let Some(label) = label {
                                plain.push('|');
                                plain.push_str(&rivet_core::markup::unescape(label));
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

/// Entity recognized inside `<...>` when restoring stored `mrkdwn`.
enum WireEntity<'a> {
    /// `<@member-id>`
    Member(MemberId),
    /// `<#channel-id>`
    Channel(ChannelId),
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
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            let single_line = trimmed.strip_prefix("```").is_some_and(|rest| rest.trim_end().ends_with("```") && rest.trim().len() >= 3);
            if !overlaps_pill(pos, end) && pos < end {
                spans.push(Span::new(pos, end).mono().color(colors.marker));
            }
            if !single_line {
                in_fence = !in_fence;
            }
        } else if in_fence {
            if !overlaps_pill(pos, end) && pos < end {
                spans.push(Span::new(pos, end).mono());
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
            && let Some(rel_end) = rest[1..].find('`').filter(|&e| e > 0)
        {
            let close = abs + 1 + rel_end;
            if !overlaps_pill(abs, close + 1) {
                spans.push(Span::new(abs, abs + 1).color(colors.marker).mono());
                let mut inner = Span::new(abs + 1, close).mono();
                inner.bg = Some(colors.code_bg);
                inner.bg_pad = 1.5;
                spans.push(inner);
                spans.push(Span::new(close, close + 1).color(colors.marker).mono());
            }
            i += rel_end + 2;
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
    let mut in_code = false;
    for (i, c) in src.char_indices().skip(1) {
        if c == '`' {
            in_code = !in_code;
        }
        if c == marker && !in_code && i > 1 && !prev.is_whitespace() {
            let after = src[i + c.len_utf8()..].chars().next();
            if after.is_none_or(|a| !a.is_alphanumeric()) {
                return Some(i);
            }
        }
        prev = c;
    }
    None
}

#[cfg(test)]
mod tests {
    //! Unit tests for formatting, list continuation, suggestions, paste cleanup and markup
    //! round-trips.

    use std::collections::HashMap;

    use jiff::Timestamp;
    use rivet_core::channel::{Channel, ChannelEntry, ChannelKind, Membership};
    use rivet_core::markup::{Block, Inline, Style, parse};
    use rivet_core::member::Member;
    use rivet_core::workspace::{BootOutput, Role, Workspace};
    use rivet_core::{EventSeq, OrgId, WorkspaceId};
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
        let now = Timestamp::UNIX_EPOCH;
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
            pronouns: String::new(),
            phone: String::new(),
            time_zone: None,
            status: None,
            paused_until: None,
            dnd_schedule: None,
            role: Role::Member,
            deactivated: false,
            joined_at: now,
        };
        let chan = |id, kind, name: &str| ChannelEntry {
            channel: Channel {
                id,
                kind,
                name: name.into(),
                topic: String::new(),
                purpose: String::new(),
                created_by: Some(maya),
                created_at: now,
                archived: false,
                is_default: id == general,
                member_count: 3,
                dm_members: Vec::new(),
                last_seq: EventSeq(1),
            },
            membership: Membership { last_read: EventSeq(1), mentions: 0, muted: false, starred: false },
        };
        let boot = BootOutput {
            workspace: Workspace {
                id: WorkspaceId::new(),
                org_id: OrgId::new(),
                name: "Test".into(),
                slug: "test".into(),
                created_at: now,
            },
            me: maya,
            away: false,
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
            seq: EventSeq(1),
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

    /// Checks platform keyboard shortcuts match Slack's bindings on Linux, Windows, and macOS.
    #[test]
    fn slack_shortcuts_match_across_platforms() {
        let ctrl = Mods { cmd: true, ctrl: true, ..Mods::NONE };
        let ctrl_shift = Mods { cmd: true, ctrl: true, shift: true, ..Mods::NONE };
        let ctrl_alt_shift = Mods { cmd: true, ctrl: true, alt: true, shift: true, ..Mods::NONE };
        let cmd = Mods { cmd: true, logo: true, ..Mods::NONE };

        assert_eq!(Format::from_key_event_on(&KeyEvent { key: Key::Command('b'), mods: ctrl }, KeyPlatform::Linux), Some(Format::Bold));
        assert_eq!(Format::from_key_event_on(&KeyEvent { key: Key::Command('b'), mods: cmd }, KeyPlatform::Mac), Some(Format::Bold));
        assert_eq!(
            Format::from_key_event_on(&KeyEvent { key: Key::Command('x'), mods: ctrl_shift }, KeyPlatform::Windows),
            Some(Format::Strike)
        );
        assert_eq!(
            Format::from_key_event_on(&KeyEvent { key: Key::Command('7'), mods: ctrl_shift }, KeyPlatform::Linux),
            Some(Format::OrderedList)
        );
        assert_eq!(
            Format::from_key_event_on(&KeyEvent { key: Key::Command('c'), mods: ctrl_shift }, KeyPlatform::Linux),
            Some(Format::Code)
        );
        assert_eq!(
            Format::from_key_event_on(&KeyEvent { key: Key::Command('c'), mods: ctrl_alt_shift }, KeyPlatform::Linux),
            Some(Format::CodeBlock)
        );
    }

    /// Checks plain-text paste normalization preserves line breaks across line-ending styles.
    #[test]
    fn clean_paste_keeps_plain_text_and_line_breaks() {
        assert_eq!(clean_paste("a\r\nb\rc\u{2028}d\u{2029}e"), "a\nb\nc\nd\ne");
        assert_eq!(clean_paste("🎉 café\r\nمرحبا"), "🎉 café\nمرحبا");
    }
}
