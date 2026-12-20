//! Draws what a message says.

use rivet_core::markup::{self, Block, Inline};
use rivet_core::{ChannelId, GroupId, MemberId};
use rune::{El, InlineImage, Link, LinkPaint, PillStyle, Pixels, Span, TextStyle, Tx, col, el, rich, row, text};
use rune_kit::Kit;

use crate::app::App;
use crate::link::{self, SCHEME};
use crate::theme;
use crate::ui::emoji;

/// How a custom emoji or alias resolves when drawing message markup.
#[derive(Clone, Debug)]
pub enum MarkupEmoji {
    /// A built-in Unicode glyph (for an alias pointing to a built-in emoji).
    Glyph(&'static str),
    /// Ready-to-paint decoded pixels for a workspace custom emoji.
    Image(Pixels),
}

/// Names for what a message refers to by ID.
pub trait Names {
    /// What to call a member, without the `@`.
    fn member(&self, id: MemberId) -> Option<String>;
    /// What a channel is called, without the `#`. `None` when the reader may not know it.
    fn channel(&self, id: ChannelId) -> Option<String>;
    /// What a user group's handle is, without the `@`. `None` when unknown.
    fn group(&self, id: GroupId) -> Option<String> {
        let _ = id;
        None
    }
    /// Whether a mention of this member is a mention of the reader.
    fn is_me(&self, id: MemberId) -> bool;
    /// Resolves a custom emoji or workspace alias `name` (without colons) for inline rendering.
    ///
    /// Returns `None` while loading, after removal, or when unknown so callers show `:name:`.
    fn custom_emoji(&self, name: &str, reduced_motion: bool) -> Option<MarkupEmoji> {
        let _ = (name, reduced_motion);
        None
    }

    /// Whether this member is a workspace app's bot user.
    fn is_bot(&self, id: MemberId) -> bool {
        let _ = id;
        false
    }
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
    /// A user group card.
    Group(GroupId),
}

impl Target {
    /// Encodes this target as a prefixed string stored on a Rune [`Link`].
    fn id(&self) -> String {
        match self {
            Self::Url(url) => format!("url:{url}"),
            Self::Member(id) => format!("member:{id}"),
            Self::Channel(id) => format!("channel:{id}"),
            Self::Group(id) => format!("group:{id}"),
        }
    }

    /// Decodes a link ID created by [`Self::id`], returning `None` if malformed.
    fn parse(id: &str) -> Option<Self> {
        let (kind, rest) = id.split_once(':')?;
        match kind {
            "url" => Some(Self::Url(rest.to_owned())),
            "member" => rest.parse().ok().map(|id| Self::Member(MemberId(id))),
            "channel" => rest.parse().ok().map(|id| Self::Channel(ChannelId(id))),
            "group" => rest.parse().ok().map(|id| Self::Group(GroupId(id))),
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
    if let Some(jumbo) = jumbo_emoji(k, names, &blocks) {
        return jumbo;
    }
    blocks.iter().fold(col().w_full().min_w(0.0).gap(4.0), |body, part| body.child(block(k, names, part)))
}

/// Draws an action with the author's name in the first line.
/// Insert the name after parsing so punctuation in it cannot create links or formatting.
pub fn message(k: &Kit, home: &crate::app::Home, msg: &rivet_core::message::Message) -> El {
    if msg.kind == rivet_core::message::MessageKind::Action {
        action(k, home, home.member_name(msg.author), &msg.text)
    } else {
        view(k, home, &msg.text)
    }
}

/// Draws pending and delivered actions with the same emphasis.
pub fn action(k: &Kit, names: &dyn Names, author: &str, source: &str) -> El {
    let mut blocks = markup::parse(source);
    let name = Inline::Text { text: format!("{author} "), style: markup::Style { bold: true, italic: true, ..Default::default() } };
    if let Some(Block::Paragraph(line)) = blocks.first_mut() {
        for part in line.iter_mut() {
            if let Inline::Text { style, .. } = part {
                style.italic = true;
            }
        }
        line.insert(0, name);
    } else {
        blocks.insert(0, Block::Paragraph(vec![name]));
    }
    blocks.iter().fold(col().w_full().min_w(0.0).gap(4.0), |body, part| body.child(block(k, names, part)))
}

/// One resolved emoji inside an emoji-only jumbo message.
#[derive(Clone, Debug)]
enum JumboPart {
    /// A built-in Unicode emoji glyph.
    Glyph(&'static str),
    /// A loaded custom workspace emoji picture with its original `:name:` for copy/a11y.
    Custom {
        /// Short name without colons.
        name: String,
        /// Decoded pixels to paint at jumbo size.
        pixels: Pixels,
    },
}

/// Checks whether `blocks` is a single paragraph containing only 1..=[`MAX_JUMBO`] resolved emoji
/// (built-in or loaded custom) and whitespace, returning a jumbo selectable element when so.
fn jumbo_emoji(k: &Kit, names: &dyn Names, blocks: &[Block]) -> Option<El> {
    let parts = only_emoji_parts(blocks, names, theme::tokens(k).reduced_motion)?;
    let mut body = String::new();
    let mut images: Vec<(std::ops::Range<usize>, InlineImage)> = Vec::new();
    let side = k.text_size(32.0);
    let ascent = side * 0.84;
    let descent = side - ascent;
    for (idx, part) in parts.into_iter().enumerate() {
        if idx > 0 {
            body.push(' ');
        }
        match part {
            JumboPart::Glyph(g) => body.push_str(g),
            JumboPart::Custom { name, pixels } => {
                let start = body.len();
                let code = format!(":{name}:");
                body.push_str(&code);
                let end = body.len();
                images.push((start..end, InlineImage::new(pixels, side, ascent, descent).label(code.clone()).help(code)));
            }
        }
    }
    let mut el =
        rich(body, Vec::new()).font(k.text(TextStyle { line_height: 40.0, ..TextStyle::new(32.0, 400.0) })).selectable(true).wrap();
    for (range, img) in images {
        el = el.inline_image(range, img);
    }
    Some(el)
}

/// Extracts the emoji sequence from a message that contains only 1..=[`MAX_JUMBO`] resolved emoji
/// and optional whitespace.
fn only_emoji_parts(blocks: &[Block], names: &dyn Names, reduced_motion: bool) -> Option<Vec<JumboPart>> {
    // A slice pattern matches only a slice containing one single paragraph block.
    let [Block::Paragraph(line)] = blocks else { return None };
    let mut parts = Vec::new();
    for part in line {
        match part {
            Inline::Emoji(name) => {
                if let Some(custom) = names.custom_emoji(name, reduced_motion) {
                    match custom {
                        MarkupEmoji::Glyph(g) => parts.push(JumboPart::Glyph(g)),
                        MarkupEmoji::Image(pixels) => parts.push(JumboPart::Custom { name: name.clone(), pixels }),
                    }
                } else {
                    parts.push(JumboPart::Glyph(emoji::glyph(name)?));
                }
            }
            Inline::Text { text, .. } if text.trim().is_empty() => {}
            _ => return None,
        }
    }
    (1..=MAX_JUMBO).contains(&parts.len()).then_some(parts)
}

/// The Unicode emoji of a message that holds only built-in emoji, used by unit tests.
#[cfg(test)]
fn only_emoji(blocks: &[Block]) -> Option<String> {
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
                    .child(text(marker).font(k.text(BODY)).color(k.c.text_muted).min_w(k.text_size(14.0)))
                    .child(inline(k, names, &item.content).grow(1.0).min_w(0.0)),
            )
        }),
    }
}

/// Words with their styles, links and mentions, in one element so that they wrap together.
fn inline(k: &Kit, names: &dyn Names, content: &[Inline]) -> El {
    build_line(k, names, content).build(k)
}

/// Converts parsed inline spans into a flat [`Line`] with styles, pills, and clickable links.
fn build_line(k: &Kit, names: &dyn Names, content: &[Inline]) -> Line {
    let mut line = Line::default();
    for part in content {
        match part {
            Inline::Text { text, style } => {
                // Detect bare `rivet://` links (workspace, channel, message, thread, or member)
                // inside non-code text runs so pasted Rivet links stay clickable.
                let found = if style.code { Vec::new() } else { link::find_links_in_text(text) };
                if found.is_empty() {
                    let range = line.push(text);
                    line.style(k, range, *style);
                } else {
                    let mut cursor = 0;
                    for (span, parsed) in found {
                        if span.start > cursor {
                            let plain = line.push(&text[cursor..span.start]);
                            line.style(k, plain, *style);
                        }
                        let raw = &text[span.clone()];
                        line.push_link(k, raw, parsed.to_url_string(), *style);
                        cursor = span.end;
                    }
                    if cursor < text.len() {
                        let tail = line.push(&text[cursor..]);
                        line.style(k, tail, *style);
                    }
                }
            }
            Inline::Link { url, label, style } => {
                line.push_link(k, label.as_deref().unwrap_or(url), url.clone(), *style);
            }
            Inline::Member(id) => {
                let name = names.member(*id).unwrap_or_else(|| "someone".to_owned());
                let range = line.push(&format!("@{name}"));
                let fill = if names.is_me(*id) { theme::tokens(k).mention.alpha(0.28) } else { k.c.text_accent.alpha(0.12) };
                line.pills.push((range.clone(), chip(fill).fg(k.c.text_accent)));
                line.links.push((range, Target::Member(*id)));
                if names.is_bot(*id) {
                    let _ = line.push(" ");
                    let badge = line.push("App");
                    line.spans.push(Span::new(badge.start, badge.end).size(k.text_size(11.0)).weight(600.0));
                    line.pills.push((badge, chip(k.c.layer_02).fg(k.c.text_muted)));
                }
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
            Inline::Group(id) => {
                let handle = names.group(*id).unwrap_or_else(|| "group".to_owned());
                let range = line.push(&format!("@{handle}"));
                line.pills.push((range.clone(), chip(k.c.text_accent.alpha(0.12)).fg(k.c.text_accent)));
                line.links.push((range, Target::Group(*id)));
            }
            Inline::Everyone(reach) => {
                let range = line.push(&format!("@{}", reach.as_str()));
                line.pills.push((range, chip(theme::tokens(k).mention.alpha(0.28)).fg(k.c.text_accent)));
            }
            Inline::Emoji(name) => {
                if let Some(custom) = names.custom_emoji(name, theme::tokens(k).reduced_motion) {
                    match custom {
                        MarkupEmoji::Glyph(glyph) => {
                            line.push(glyph);
                        }
                        MarkupEmoji::Image(pixels) => {
                            let code = format!(":{name}:");
                            let range = line.push(&code);
                            // Size custom emoji to match inline emoji height (~18pt at 100% scale)
                            // so they sit comfortably on the 15pt/22pt line baseline.
                            let side = k.text_size(18.0);
                            let ascent = side * 0.80;
                            let descent = side - ascent;
                            line.images.push((range, InlineImage::new(pixels, side, ascent, descent).label(code.clone()).help(code)));
                        }
                    }
                } else if let Some(glyph) = emoji::glyph(name) {
                    line.push(glyph);
                } else {
                    line.push(&format!(":{name}:"));
                }
            }
        }
    }
    line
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
    /// Inline custom emoji images replacing `:name:` spans while keeping `:name:` selectable/copyable.
    images: Vec<(std::ops::Range<usize>, InlineImage)>,
}

impl Line {
    /// Appends `part` and returns its UTF-8 byte range in `self.text` for spans and links.
    fn push(&mut self, part: &str) -> std::ops::Range<usize> {
        let start = self.text.len();
        self.text.push_str(part);
        start..self.text.len()
    }

    /// Appends a clickable URL link styled with accent colour and optional underline matching the
    /// active `underline_links` preference.
    fn push_link(&mut self, k: &Kit, label: &str, url: String, style: markup::Style) {
        let range = self.push(label);
        self.style(k, range.clone(), style);
        let mut span = Span::new(range.start, range.end).color(k.c.text_accent);
        if theme::tokens(k).underline_links {
            span = span.underline(k.c.text_accent);
        }
        self.spans.push(span);
        self.links.push((range, Target::Url(url)));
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
            span = span.mono().size(k.text_size(13.0));
            if self.text[range.clone()].chars().count() <= MAX_CODE_CHIP {
                self.pills.push((range, chip(k.c.layer_02).fg(k.c.text_base)));
            } else {
                span.bg = Some(k.c.layer_02);
                span.bg_pad = 1.5;
            }
        }
        self.spans.push(span);
    }

    /// Consumes this builder and returns the finished rich-text Rune element with links and inline
    /// custom emoji images attached.
    fn build(self, k: &Kit) -> El {
        let mut el = rich(self.text, self.spans)
            .font(k.text(BODY))
            .color(k.c.text_base)
            .strikes(self.strikes)
            .pills(self.pills)
            .selectable(true)
            .wrap_anywhere()
            .w_full()
            .min_w(0.0);
        for (range, img) in self.images {
            el = el.inline_image(range, img);
        }
        if self.links.is_empty() {
            return el;
        }
        for (range, target) in self.links {
            let mut link = Link::new(range, target.id()).focused(LinkPaint::new().ring(k.c.border_focus, 1.5));
            if let Target::Url(url) = target {
                link = link.href(url).hover(LinkPaint::new().underline(k.c.text_accent));
            }
            el = el.link(link);
        }
        el.on_link(follow).on_link_hover(hover_link)
    }
}

/// Shows or dismisses the member hover card when the pointer moves over an `@` mention link.
fn hover_link(app: &mut App, id: Option<&str>, rect: Option<[f32; 4]>, _: &mut Tx) {
    let member = id.and_then(Target::parse).and_then(|target| match target {
        Target::Member(member) => Some(member),
        Target::Url(_) | Target::Channel(_) | Target::Group(_) => None,
    });
    crate::pages::profile::mention_hover(app, member, rect);
}

/// Goes where a pressed link leads.
pub(super) fn follow(app: &mut App, id: &str, tx: &mut Tx) {
    match Target::parse(id) {
        Some(Target::Url(url)) => {
            if url.get(..SCHEME.len() + 3).is_some_and(|p| p.eq_ignore_ascii_case("rivet://")) {
                app.open_external_url_opt(&url, Some(tx));
            } else if tx.open_url(&url).is_err() {
                app.toast_error("That link couldn't be opened.");
            }
        }
        Some(Target::Member(member)) => app.open_profile(member),
        Some(Target::Channel(channel)) => app.open_channel(channel),
        Some(Target::Group(group)) => app.open_group_card(group),
        None => {}
    }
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
            Target::Group(GroupId(id.parse().unwrap())),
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

    /// Empty [`Names`] resolver used by inline link formatting unit tests.
    struct NoNames;

    impl Names for NoNames {
        fn member(&self, _: MemberId) -> Option<String> {
            None
        }

        fn channel(&self, _: ChannelId) -> Option<String> {
            None
        }

        fn is_me(&self, _: MemberId) -> bool {
            false
        }
    }

    /// Checks that bare `rivet://` links follow the `underline_links` preference just like
    /// `Inline::Link`.
    #[test]
    fn bare_rivet_links_respect_underline_links_preference() {
        let url = "rivet://workspaces/0197a5f0-0000-7000-8000-000000000001/channels/0197a5f0-0000-7000-8000-000000000002/messages/0197a5f0-0000-7000-8000-000000000003?seq=42";
        let content = vec![Inline::Text { text: format!("See {url} now"), style: markup::Style::default() }];

        let k_underlined = theme::build(crate::preferences::ThemeId::Copper, true, 1.0, true);
        let underlined_line = build_line(&k_underlined, &NoNames, &content);
        let (range, _) = underlined_line.links.first().expect("bare rivet link parsed");
        assert!(
            underlined_line
                .spans
                .iter()
                .any(|span| span.start as usize == range.start && span.end as usize == range.end && span.underline.is_some()),
            "bare rivet:// link must be underlined when underline_links is enabled"
        );

        let k_plain = theme::build(crate::preferences::ThemeId::Copper, true, 1.0, false);
        let plain_line = build_line(&k_plain, &NoNames, &content);
        let (range, _) = plain_line.links.first().expect("bare rivet link parsed");
        assert!(
            plain_line
                .spans
                .iter()
                .any(|span| span.start as usize == range.start && span.end as usize == range.end && span.underline.is_none()),
            "bare rivet:// link must not be underlined when underline_links is disabled"
        );
    }
}
