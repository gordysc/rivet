//! Draws what a message says.

use rivet_core::markup::{self, Block, Inline};
use rivet_core::{ChannelId, MemberId};
use rune::{El, Link, PillStyle, Span, TextStyle, Tx, col, el, rich, row, text};
use rune_kit::Kit;

use crate::app::App;
use crate::theme;
use crate::ui::emoji;

/// Names for what a message refers to by ID.
pub trait Names {
    /// What to call a member, without the `@`.
    fn member(&self, id: MemberId) -> Option<String>;
    /// What a channel is called, without the `#`. `None` when the reader may not know it.
    fn channel(&self, id: ChannelId) -> Option<String>;
    /// Whether a mention of this member is a mention of the reader.
    fn is_me(&self, id: MemberId) -> bool;
}

/// Where a press on part of a message goes. It's written as a link's ID and read back by [`follow`].
#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    /// A web or mail address.
    Url(String),
    /// A member's profile.
    Member(MemberId),
    /// A channel.
    Channel(ChannelId),
}

impl Target {
    /// Encodes this target as a prefixed string stored on a Rune [`Link`].
    fn id(&self) -> String {
        match self {
            Self::Url(url) => format!("url:{url}"),
            Self::Member(id) => format!("member:{id}"),
            Self::Channel(id) => format!("channel:{id}"),
        }
    }

    /// Decodes a link ID created by [`Self::id`], returning `None` if malformed.
    fn parse(id: &str) -> Option<Self> {
        let (kind, rest) = id.split_once(':')?;
        match kind {
            "url" => Some(Self::Url(rest.to_owned())),
            "member" => rest.parse().ok().map(|id| Self::Member(MemberId(id))),
            "channel" => rest.parse().ok().map(|id| Self::Channel(ChannelId(id))),
            _ => None,
        }
    }
}

/// How large a message's words are drawn.
const BODY: TextStyle = TextStyle { line_height: 22.0, ..TextStyle::new(15.0, 400.0) };
/// Emoji on their own are drawn larger, up to this many of them.
const MAX_JUMBO: usize = 12;
/// Inline code this long or shorter is kept on one line. Longer code has to wrap to fit.
const MAX_CODE_CHIP: usize = 32;

/// A message's text, as a column of its blocks.
///
/// Takes `&dyn Names` (a trait object) so any name resolver works without monomorphizing this tree.
#[must_use]
pub fn view(k: &Kit, names: &dyn Names, source: &str) -> El {
    let blocks = markup::parse(source);
    if let Some(emoji) = only_emoji(&blocks) {
        return text(emoji).font(TextStyle { line_height: 40.0, ..TextStyle::new(32.0, 400.0) }).selectable(true).wrap();
    }
    blocks.iter().fold(col().w_full().min_w(0.0).gap(4.0), |body, part| body.child(block(k, names, part)))
}

/// The emoji of a message that is nothing else.
fn only_emoji(blocks: &[Block]) -> Option<String> {
    // A slice pattern matches only a slice containing one single paragraph block.
    let [Block::Paragraph(line)] = blocks else { return None };
    let mut out = String::new();
    let mut count = 0;
    for part in line {
        match part {
            Inline::Emoji(name) => {
                out.push_str(emoji::glyph(name)?);
                count += 1;
            }
            Inline::Text { text, .. } if text.trim().is_empty() => out.push(' '),
            _ => return None,
        }
    }
    (1..=MAX_JUMBO).contains(&count).then(|| out.trim().to_owned())
}

/// Renders one parsed [`Block`] (paragraph, quote, code fence, or list) into a Rune element.
fn block(k: &Kit, names: &dyn Names, block: &Block) -> El {
    match block {
        Block::Paragraph(content) => inline(k, names, content),
        Block::Quote(content) => row()
            .w_full()
            .gap(10.0)
            .child(el().w(3.0).radius(1.5).fill(k.c.layer_04))
            .child(inline(k, names, content).color(k.c.text_muted).grow(1.0).min_w(0.0)),
        Block::Code { text: code, .. } => row()
            .w_full()
            .px(12.0)
            .py(8.0)
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_weak)
            .child(text(code.clone()).font(k.ty.mono).color(k.c.text_base).selectable(true).wrap_anywhere().w_full().min_w(0.0)),
        Block::List(items) => items.iter().fold(col().w_full().gap(2.0), |list, item| {
            let marker = item.number.map_or_else(|| "•".to_owned(), |n| format!("{n}."));
            list.child(
                row()
                    .w_full()
                    .gap(8.0)
                    .pl(f32::from(item.depth).mul_add(20.0, 4.0))
                    .child(text(marker).font(BODY).color(k.c.text_muted).min_w(14.0))
                    .child(inline(k, names, &item.content).grow(1.0).min_w(0.0)),
            )
        }),
    }
}

/// Words with their styles, links and mentions, in one element so that they wrap together.
fn inline(k: &Kit, names: &dyn Names, content: &[Inline]) -> El {
    let mut line = Line::default();
    for part in content {
        match part {
            Inline::Text { text, style } => {
                let range = line.push(text);
                line.style(k, range, *style);
            }
            Inline::Link { url, label, style } => {
                let range = line.push(label.as_deref().unwrap_or(url));
                line.style(k, range.clone(), *style);
                line.spans.push(Span::new(range.start, range.end).color(k.c.text_accent));
                line.links.push((range, Target::Url(url.clone())));
            }
            Inline::Member(id) => {
                let name = names.member(*id).unwrap_or_else(|| "someone".to_owned());
                let range = line.push(&format!("@{name}"));
                let fill = if names.is_me(*id) { theme::tokens(k).mention.alpha(0.28) } else { k.c.text_accent.alpha(0.12) };
                line.pills.push((range.clone(), chip(fill).fg(k.c.text_accent)));
                line.links.push((range, Target::Member(*id)));
            }
            Inline::Channel(id) => match names.channel(*id) {
                Some(name) => {
                    let range = line.push(&format!("#{name}"));
                    line.pills.push((range.clone(), chip(k.c.text_accent.alpha(0.12)).fg(k.c.text_accent)));
                    line.links.push((range, Target::Channel(*id)));
                }
                None => {
                    let range = line.push("#private channel");
                    line.spans.push(Span::new(range.start, range.end).color(k.c.text_muted));
                }
            },
            Inline::Everyone(reach) => {
                let range = line.push(&format!("@{}", reach.as_str()));
                line.pills.push((range, chip(theme::tokens(k).mention.alpha(0.28)).fg(k.c.text_accent)));
            }
            Inline::Emoji(name) => {
                match emoji::glyph(name) {
                    Some(glyph) => line.push(glyph),
                    None => line.push(&format!(":{name}:")),
                };
            }
        }
    }
    line.build(k)
}

/// A rounded ground behind a few words, with the space beside it left as it was written.
fn chip(fill: rune::Color) -> PillStyle {
    PillStyle::new().bg(fill).pad_x(4.0).margin_x(0.0)
}

/// One element's text, built up part by part.
#[derive(Default)]
struct Line {
    /// Flattened UTF-8 text backing all styled ranges.
    text: String,
    /// Styled byte ranges (weight, italic, colour, monospace).
    spans: Vec<Span>,
    /// Byte ranges rendered with a strikethrough line.
    strikes: Vec<(usize, usize, Option<rune::Color>)>,
    /// Byte ranges rendered inside rounded pill backgrounds (mentions and short code chips).
    pills: Vec<(std::ops::Range<usize>, PillStyle)>,
    /// Clickable byte ranges paired with their decoded [`Target`].
    links: Vec<(std::ops::Range<usize>, Target)>,
}

impl Line {
    /// Appends `part` and returns its UTF-8 byte range in `self.text` for spans and links.
    fn push(&mut self, part: &str) -> std::ops::Range<usize> {
        let start = self.text.len();
        self.text.push_str(part);
        start..self.text.len()
    }

    /// Applies bold, italic, strikethrough, and inline-code formatting to `range`.
    fn style(&mut self, k: &Kit, range: std::ops::Range<usize>, style: markup::Style) {
        if style.strike {
            self.strikes.push((range.start, range.end, None));
        }
        if !(style.bold || style.italic || style.code) {
            return;
        }
        let mut span = Span::new(range.start, range.end);
        if style.bold {
            span = span.weight(650.0);
        }
        if style.italic {
            span = span.italic();
        }
        if style.code {
            span = span.mono().size(13.0);
            if self.text[range.clone()].chars().count() <= MAX_CODE_CHIP {
                self.pills.push((range, chip(k.c.layer_02).fg(k.c.text_base)));
            } else {
                span.bg = Some(k.c.layer_02);
                span.bg_pad = 1.5;
            }
        }
        self.spans.push(span);
    }

    /// Consumes this builder and returns the finished rich-text Rune element with links attached.
    fn build(self, k: &Kit) -> El {
        let mut el = rich(self.text, self.spans)
            .font(BODY)
            .color(k.c.text_base)
            .strikes(self.strikes)
            .pills(self.pills)
            .selectable(true)
            .wrap_anywhere()
            .w_full()
            .min_w(0.0);
        if self.links.is_empty() {
            return el;
        }
        for (range, target) in self.links {
            let link = Link::new(range, target.id());
            el = el.link(if let Target::Url(url) = target { link.href(url) } else { link });
        }
        el.on_link(follow)
    }
}

/// Goes where a pressed link leads.
fn follow(app: &mut App, id: &str, tx: &mut Tx) {
    match Target::parse(id) {
        Some(Target::Url(url)) => {
            if tx.open_url(&url).is_err() {
                app.toast_error("That link couldn't be opened.");
            }
        }
        Some(Target::Member(member)) => app.open_direct(vec![member]),
        Some(Target::Channel(channel)) => app.open_channel(channel),
        None => {}
    }
}

/// One entity extracted from a message's stored `mrkdwn` so it can be edited in readable form.
#[derive(Clone, Debug, PartialEq, Eq)]
struct EditableEntity {
    /// Human-readable text shown in the editor (such as `@Maya`, `#firmware`, or `[docs](url)`).
    token: String,
    /// Exact original stored `mrkdwn` token (such as `<@id>` or `<https://...|docs>`).
    raw: String,
    /// Whether the readable token is a `@name` or `#channel` mention needing identifier boundaries.
    mention_like: bool,
}

/// Readable editor representation of a stored `mrkdwn` message, plus what's needed to save it back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Editable {
    /// Human-readable text to put into the inline editor.
    pub text: String,
    /// Exact original stored `mrkdwn` text.
    original: String,
    /// Entities extracted from `original`, in order of appearance.
    entities: Vec<EditableEntity>,
}

impl Editable {
    /// Converts stored `mrkdwn` `source` into readable editor text while remembering its entities.
    #[must_use]
    pub fn from_source(source: &str, names: &dyn Names) -> Self {
        let mut text = String::with_capacity(source.len());
        let mut entities = Vec::new();
        let mut in_fence = false;

        for (i, line) in source.split('\n').enumerate() {
            if i > 0 {
                text.push('\n');
            }
            if in_fence {
                if line.trim_end().ends_with("```") {
                    in_fence = false;
                }
                text.push_str(&markup::unescape(line));
                continue;
            }
            if let Some(opening) = line.trim_start().strip_prefix("```") {
                if opening.strip_suffix("```").filter(|inner| !inner.is_empty()).is_none() {
                    in_fence = true;
                }
                text.push_str(&markup::unescape(line));
                continue;
            }
            expand_line(line, names, &mut text, &mut entities);
        }

        Self { text, original: source.to_owned(), entities }
    }

    /// Returns `true` when `edited` has no changes compared to the initial editor text.
    #[must_use]
    pub fn is_unchanged(&self, edited: &str) -> bool {
        edited.trim() == self.text.trim()
    }

    /// Converts `edited` back into stored `mrkdwn`, restoring mentions, channels, and links.
    ///
    /// Returns the exact original `mrkdwn` when `edited` is unchanged.
    #[must_use]
    pub fn to_mrkdwn(&self, edited: &str) -> String {
        if self.is_unchanged(edited) {
            return self.original.clone();
        }
        let trimmed = edited.trim();
        let mut out = String::with_capacity(trimmed.len());
        let mut used = vec![false; self.entities.len()];
        let mut in_fence = false;

        for (i, line) in trimmed.split('\n').enumerate() {
            if i > 0 {
                out.push('\n');
            }
            if in_fence {
                if line.trim_end().ends_with("```") {
                    in_fence = false;
                }
                out.push_str(&markup::escape(line));
                continue;
            }
            if let Some(opening) = line.trim_start().strip_prefix("```") {
                if opening.strip_suffix("```").filter(|inner| !inner.is_empty()).is_none() {
                    in_fence = true;
                }
                out.push_str(&markup::escape(line));
                continue;
            }
            collapse_line(line, &self.entities, &mut used, &mut out);
        }
        out
    }
}

/// Expands one non-code-fence `mrkdwn` line into readable text, recording each replaced entity.
fn expand_line(line: &str, names: &dyn Names, out: &mut String, entities: &mut Vec<EditableEntity>) {
    let mut plain_start = 0;
    let mut at = 0;
    while let Some(c) = line[at..].chars().next() {
        let rest = &line[at..];
        if c == '`'
            && let Some(end) = rest[1..].find('`').filter(|&end| end > 0)
        {
            out.push_str(&markup::unescape(&line[plain_start..at]));
            out.push_str(&markup::unescape(&rest[..end + 2]));
            at += end + 2;
            plain_start = at;
            continue;
        }
        if c == '<'
            && let Some((len, entity)) = extract_entity(rest, names)
        {
            out.push_str(&markup::unescape(&line[plain_start..at]));
            out.push_str(&entity.token);
            entities.push(entity);
            at += len;
            plain_start = at;
            continue;
        }
        at += c.len_utf8();
    }
    out.push_str(&markup::unescape(&line[plain_start..]));
}

/// Parses one `<…>` `mrkdwn` entity at the start of `src` into its length and [`EditableEntity`].
fn extract_entity(src: &str, names: &dyn Names) -> Option<(usize, EditableEntity)> {
    let end = src[1..].find(['>', '<', '\n'])? + 1;
    let inside = src[1..end].trim();
    if !src[end..].starts_with('>') || inside.is_empty() {
        return None;
    }
    let raw = src[..=end].to_owned();
    let (target, label) = inside.split_once('|').map_or((inside, None), |(t, l)| (t, Some(l)));
    let entity = if let Some(id) = target.strip_prefix('@') {
        let member: MemberId = id.parse().ok()?;
        let name = names.member(member).unwrap_or_else(|| "someone".to_owned());
        EditableEntity { token: format!("@{name}"), raw, mention_like: true }
    } else if let Some(id) = target.strip_prefix('#') {
        let channel: ChannelId = id.parse().ok()?;
        let name = names.channel(channel).unwrap_or_else(|| "private channel".to_owned());
        EditableEntity { token: format!("#{name}"), raw, mention_like: true }
    } else if let Some(word) = target.strip_prefix('!') {
        let valid = matches!(word, "here" | "channel" | "everyone");
        valid.then(|| EditableEntity { token: format!("@{word}"), raw, mention_like: true })?
    } else if ["https://", "http://", "mailto:"].iter().any(|scheme| target.starts_with(scheme)) {
        let url = markup::unescape(target);
        let token = match label.filter(|l| !l.is_empty()) {
            Some(label) => format!("[{}]({url})", markup::unescape(label)),
            None => url,
        };
        EditableEntity { token, raw, mention_like: false }
    } else {
        return None;
    };
    Some((end + 1, entity))
}

/// Encodes one non-code-fence edited line back into `mrkdwn`, restoring entities and named links.
fn collapse_line(line: &str, entities: &[EditableEntity], used: &mut [bool], out: &mut String) {
    let mut at = 0;
    while let Some(c) = line[at..].chars().next() {
        let rest = &line[at..];
        let before = line[..at].chars().next_back();
        if c == '`'
            && let Some(end) = rest[1..].find('`').filter(|&end| end > 0)
        {
            out.push_str(&markup::escape(&rest[..end + 2]));
            at += end + 2;
            continue;
        }
        if let Some(index) = match_entity(rest, before, entities, used) {
            used[index] = true;
            out.push_str(&entities[index].raw);
            at += entities[index].token.len();
            continue;
        }
        if c == '['
            && let Some((len, url, label)) = parse_markdown_link(rest)
        {
            out.push('<');
            out.push_str(&markup::escape(url));
            out.push('|');
            out.push_str(&markup::escape(label));
            out.push('>');
            at += len;
            continue;
        }
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
        at += c.len_utf8();
    }
}

/// Finds the longest unused [`EditableEntity`] matching at the start of `rest` with valid boundaries.
fn match_entity(rest: &str, before: Option<char>, entities: &[EditableEntity], used: &[bool]) -> Option<usize> {
    if before.is_some_and(char::is_alphanumeric) {
        return None;
    }
    let mut best: Option<(usize, usize)> = None;
    for (index, entity) in entities.iter().enumerate() {
        if used[index] || !rest.starts_with(&entity.token) {
            continue;
        }
        let after = rest[entity.token.len()..].chars().next();
        let ok_after = if entity.mention_like {
            after.is_none_or(|a| !a.is_alphanumeric() && a != '-' && a != '_')
        } else {
            after.is_none_or(|a| !a.is_alphanumeric())
        };
        if !ok_after {
            continue;
        }
        if best.is_none_or(|(_, best_len)| entity.token.len() > best_len) {
            best = Some((index, entity.token.len()));
        }
    }
    best.map(|(index, _)| index)
}

/// Parses `[label](url)` at the start of `src` for safe `http://`, `https://`, or `mailto:` URLs.
fn parse_markdown_link(src: &str) -> Option<(usize, &str, &str)> {
    let rest = src.strip_prefix('[')?;
    let label_end = rest.find([']', '\n'])?;
    if label_end == 0 || !rest[label_end..].starts_with("](") {
        return None;
    }
    let label = &rest[..label_end];
    let url_start = 1 + label_end + 2;
    let url_rest = &src[url_start..];
    let scheme = ["https://", "http://", "mailto:"].into_iter().find(|s| url_rest.starts_with(s))?;
    let mut depth = 0u32;
    let mut url_end = None;
    for (i, c) in url_rest.char_indices() {
        if c.is_whitespace() || c == '<' || c == '>' {
            return None;
        }
        match c {
            '(' => depth += 1,
            ')' if depth == 0 => {
                url_end = Some(i);
                break;
            }
            ')' => depth -= 1,
            _ => {}
        }
    }
    let url_end = url_end?;
    let url = &url_rest[..url_end];
    if url.len() <= scheme.len() {
        return None;
    }
    Some((url_start + url_end + 1, url, label))
}

#[cfg(test)]
mod tests {
    //! Unit tests for link target encoding and jumbo-emoji detection.

    use super::*;

    /// Checks that URL, member, and channel targets round-trip through string link IDs.
    #[test]
    fn targets_survive_being_a_links_id() {
        let id = "0197a5f0-0000-7000-8000-000000000001";
        let targets = [
            Target::Url("https://example.com/a:b?c=d".into()),
            Target::Member(MemberId(id.parse().unwrap())),
            Target::Channel(ChannelId(id.parse().unwrap())),
        ];
        for target in targets {
            assert_eq!(Target::parse(&target.id()), Some(target));
        }
        assert_eq!(Target::parse("member:nobody"), None);
    }

    /// Checks jumbo-emoji limits, mixed text rejection, and unknown shortcode rejection.
    #[test]
    fn only_a_few_emoji_alone_are_large() {
        let of = |source: &str| only_emoji(&markup::parse(source));
        assert_eq!(of(":tada: :heart:").as_deref(), Some("🎉 ❤️"));
        assert_eq!(of(":tada: done"), None);
        assert_eq!(of(":no_such_emoji:"), None);
        assert_eq!(of(&":tada:".repeat(MAX_JUMBO + 1)), None);
    }

    /// Minimal [`Names`] implementation for testing editable markup conversion.
    struct FixedNames {
        /// Known member ID and display name.
        member: (MemberId, &'static str),
        /// Known channel ID and name.
        channel: (ChannelId, &'static str),
    }

    impl Names for FixedNames {
        fn member(&self, id: MemberId) -> Option<String> {
            (id == self.member.0).then(|| self.member.1.to_owned())
        }

        fn channel(&self, id: ChannelId) -> Option<String> {
            (id == self.channel.0).then(|| self.channel.1.to_owned())
        }

        fn is_me(&self, _id: MemberId) -> bool {
            false
        }
    }

    /// Checks that mentions, channels, broadcast mentions, and links show cleanly in the editor,
    /// survive edits, keep code blocks escaped, and return the exact original when unchanged.
    #[test]
    fn editable_round_trips_mentions_channels_links_and_code() {
        let member = MemberId::new();
        let channel = ChannelId::new();
        let names = FixedNames { member: (member, "Maya"), channel: (channel, "firmware") };
        let source = format!(
            "Hi <@{member}>, check <#{channel}> &amp; <!here>: <https://a.b/x_(1)?q=1&amp;r=2|the docs> `&lt;@{member}&gt;` (1 &lt; 2)"
        );

        let editable = Editable::from_source(&source, &names);
        assert_eq!(
            editable.text,
            format!("Hi @Maya, check #firmware & @here: [the docs](https://a.b/x_(1)?q=1&r=2) `<@{member}>` (1 < 2)")
        );
        assert!(editable.is_unchanged(&editable.text));
        assert_eq!(editable.to_mrkdwn(&editable.text), source);

        let edited = format!("Hello @Maya, check #firmware & @here: [new docs](https://a.b/x_(1)?q=1&r=2) `<@{member}>` (1 < 2)!");
        assert!(!editable.is_unchanged(&edited));
        assert_eq!(
            editable.to_mrkdwn(&edited),
            format!(
                "Hello <@{member}>, check <#{channel}> &amp; <!here>: <https://a.b/x_(1)?q=1&amp;r=2|new docs> `&lt;@{member}&gt;` (1 &lt; 2)!"
            )
        );
    }
}
