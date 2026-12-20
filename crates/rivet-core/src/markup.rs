//! Reads the text of a message.
//!
//! The format is Slack's `mrkdwn`, so tools that already post to Slack look right here, and a Slack
//! export can be imported as it is:
//!
//! | Text | Reads as |
//! | --- | --- |
//! | `*bold*` `_italic_` `~struck~` `` `code` `` | styled text |
//! | `<https://example.com\|label>`, or a bare URL | a link |
//! | `<@member-id>`, `<#channel-id>` | a mention of a person, a link to a channel |
//! | `<!subteam^group-id>` | a mention of a user group |
//! | `<!channel>` `<!here>` `<!everyone>` | a mention of everyone |
//! | `:tada:` | an emoji |
//! | `> quote`, `- item`, `1. item`, ```` ``` ```` fences | blocks |
//!
//! `&`, `<` and `>` are written `&amp;`, `&lt;` and `&gt;`; [`escape`] does that to what people type.
//! Nothing here fails: text that isn't quite markup is shown as it was written. Reading takes time
//! in proportion to the text's length, whatever the text.

use crate::event::Mentions;
use crate::{ChannelId, GroupId, MemberId};

/// A part of a message that takes whole lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    /// Ordinary lines. Line breaks inside are in the text.
    Paragraph(Vec<Inline>),
    /// Lines that began with `>`.
    Quote(Vec<Inline>),
    /// A fenced block, whose text is shown exactly as written.
    Code {
        /// What follows the opening fence, such as `rust`.
        language: Option<String>,
        /// The lines between the fences.
        text: String,
    },
    /// Lines that began with a bullet or a number.
    List(Vec<ListItem>),
}

/// One line of a list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListItem {
    /// How deep it's nested. Zero is the outermost.
    pub depth: u8,
    /// The number it was given, or `None` for a bullet.
    pub number: Option<u32>,
    /// What it says.
    pub content: Vec<Inline>,
}

/// A part of a line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Inline {
    /// Words, all in one style.
    Text {
        /// The words, with escapes undone.
        text: String,
        /// How they look.
        style: Style,
    },
    /// A web or mail address.
    Link {
        /// Where it goes: always `http`, `https` or `mailto`.
        url: String,
        /// What to show instead of the address.
        label: Option<String>,
        /// How it looks.
        style: Style,
    },
    /// A person.
    Member(MemberId),
    /// A channel.
    Channel(ChannelId),
    /// A user group.
    Group(GroupId),
    /// Everyone in the channel, in one of three ways.
    Everyone(Reach),
    /// An emoji's short name, without colons. It may name one that doesn't exist.
    Emoji(String),
}

/// Whom `@channel` and its relatives call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// Those in the channel who are active now.
    Here,
    /// All of the channel.
    Channel,
    /// All of the workspace, from its general channel.
    Everyone,
}

impl Reach {
    /// The word after the `@`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Here => "here",
            Self::Channel => "channel",
            Self::Everyone => "everyone",
        }
    }
}

/// How words look. Styles combine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    /// `*like this*`
    pub bold: bool,
    /// `_like this_`
    pub italic: bool,
    /// `~like this~`
    pub strike: bool,
    /// `` `like this` ``
    pub code: bool,
}

/// Reads a message's text.
#[must_use]
pub fn parse(text: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut lines = text.lines().peekable();
    // Consecutive lines of one kind make one block.
    let mut paragraph: Vec<&str> = Vec::new();
    let mut quote: Vec<&str> = Vec::new();
    let mut list: Vec<ListItem> = Vec::new();

    while let Some(line) = lines.next() {
        let fence = line.trim_start().strip_prefix("```");
        let quoted = line.strip_prefix("&gt;").or_else(|| line.strip_prefix('>'));
        let item = if fence.is_none() && quoted.is_none() { list_item(line) } else { None };

        if fence.is_some() || quoted.is_some() || item.is_some() {
            flush_lines(&mut paragraph, Block::Paragraph, &mut blocks);
        }
        if quoted.is_none() {
            flush_lines(&mut quote, Block::Quote, &mut blocks);
        }
        if item.is_none() && !list.is_empty() {
            blocks.push(Block::List(std::mem::take(&mut list)));
        }

        if let Some(opening) = fence {
            blocks.push(code_block(opening, &mut lines));
        } else if let Some(quoted) = quoted {
            quote.push(quoted.strip_prefix(' ').unwrap_or(quoted));
        } else if let Some(item) = item {
            list.push(item);
        } else {
            paragraph.push(line);
        }
    }
    flush_lines(&mut paragraph, Block::Paragraph, &mut blocks);
    flush_lines(&mut quote, Block::Quote, &mut blocks);
    if !list.is_empty() {
        blocks.push(Block::List(list));
    }
    blocks
}

/// Whom a message's text mentions. Mentions inside code don't count.
#[must_use]
pub fn mentions(text: &str) -> Mentions {
    let mut found = Mentions::default();
    for inline in parse(text).iter().flat_map(inlines) {
        match inline {
            Inline::Member(id) if !found.members.contains(id) => found.members.push(*id),
            Inline::Group(id) if !found.groups.contains(id) => found.groups.push(*id),
            Inline::Everyone(_) => found.everyone = true,
            _ => {}
        }
    }
    found
}

/// Whether a message's text holds a web or mail link. Links inside code don't count.
#[must_use]
pub fn has_link(text: &str) -> bool {
    parse(text).iter().flat_map(inlines).any(|inline| matches!(inline, Inline::Link { .. }))
}

/// Unique `http://` and `https://` links in a message, in the order they appear. Links inside
/// code blocks or inline code don't count.
#[must_use]
pub fn links(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for inline in parse(text).iter().flat_map(inlines) {
        if let Inline::Link { url, .. } = inline
            && (url.starts_with("http://") || url.starts_with("https://"))
            && !found.contains(url)
        {
            found.push(url.clone());
        }
    }
    found
}

/// A message as one line of plain words, for notifications and previews.
///
/// `member`, `channel` and `group` give the names to show.
#[must_use]
pub fn plain(
    text: &str,
    member: impl Fn(MemberId) -> String,
    channel: impl Fn(ChannelId) -> String,
    group: impl Fn(GroupId) -> String,
) -> String {
    let mut out = String::new();
    for block in parse(text) {
        if !out.is_empty() {
            out.push(' ');
        }
        if let Block::Code { text, .. } = &block {
            out.push_str(text);
        }
        for inline in inlines(&block) {
            match inline {
                Inline::Text { text, .. } => out.push_str(text),
                Inline::Link { url, label, .. } => out.push_str(label.as_ref().unwrap_or(url)),
                Inline::Member(id) => out.extend(["@", &member(*id)]),
                Inline::Channel(id) => out.extend(["#", &channel(*id)]),
                Inline::Group(id) => out.extend(["@", &group(*id)]),
                Inline::Everyone(reach) => out.extend(["@", reach.as_str()]),
                Inline::Emoji(name) => out.extend([":", name, ":"]),
            }
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Writes text so that none of it reads as a mention or a link.
#[must_use]
pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Undoes [`escape`].
#[must_use]
pub fn unescape(text: &str) -> String {
    // `&amp;` goes last, or `&amp;lt;` would come out as `<`.
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

/// Whether `name` has the form of an emoji's short name, such as `thumbs_up` or `wave::skin-tone-3`.
#[must_use]
pub fn is_emoji_name(name: &str) -> bool {
    let named = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-+':".contains(c);
    !name.is_empty() && name.len() <= 100 && name.chars().all(named)
}

/// Byte length of the inline code span starting at index 0 of `src`, including both backticks.
///
/// Returns `None` when `src` does not start with a non-empty `` `...` `` span closed on the same
/// line, matching how [`parse`] treats unmatched backticks as plain text.
#[must_use]
pub fn inline_code_len(src: &str) -> Option<usize> {
    let after_open = src.strip_prefix('`')?;
    let end = after_open.find(['`', '\n'])?;
    (end > 0 && after_open[end..].starts_with('`')).then_some(end + 2)
}

/// Updates fenced code block state for `line` and reports whether `line` belongs to a fence.
///
/// Uses the same opening, single-line, and closing rules as [`parse`] so callers that scan
/// `mrkdwn` line by line agree on which lines hold literal code.
pub fn advance_fence(line: &str, in_fence: &mut bool) -> bool {
    if *in_fence {
        if line.trim_end().ends_with("```") {
            *in_fence = false;
        }
        return true;
    }
    if let Some(opening) = line.trim_start().strip_prefix("```") {
        if !is_single_line_fence(opening) {
            *in_fence = true;
        }
        return true;
    }
    false
}

/// Whether `opening` (the text after a leading ` ``` `) closes on the same line with non-empty
/// content.
fn is_single_line_fence(opening: &str) -> bool {
    opening.strip_suffix("```").is_some_and(|text| !text.is_empty())
}

/// Everything inline in a block, in order.
pub(crate) fn inlines(block: &Block) -> impl Iterator<Item = &Inline> {
    let (lines, items): (&[Inline], &[ListItem]) = match block {
        Block::Paragraph(content) | Block::Quote(content) => (content, &[]),
        Block::List(items) => (&[], items),
        Block::Code { .. } => (&[], &[]),
    };
    lines.iter().chain(items.iter().flat_map(|item| &item.content))
}

/// Emits accumulated lines as a block when non-empty, then clears `lines`.
fn flush_lines(lines: &mut Vec<&str>, block: fn(Vec<Inline>) -> Block, blocks: &mut Vec<Block>) {
    // Blank lines around a block separate it and aren't part of it.
    let text = lines.join("\n");
    let text = text.trim_matches('\n');
    if !text.trim().is_empty() {
        blocks.push(block(parse_inline(text)));
    }
    lines.clear();
}

/// Reads a fenced block, given what follows its opening fence. Without a closing fence it runs to
/// the end of the message.
fn code_block<'a>(opening: &str, lines: &mut impl Iterator<Item = &'a str>) -> Block {
    // ```all on one line```
    if is_single_line_fence(opening)
        && let Some(text) = opening.strip_suffix("```")
    {
        return Block::Code { language: None, text: unescape(text) };
    }
    let opening = opening.trim();
    let is_language = !opening.is_empty() && opening.chars().all(|c| c.is_alphanumeric() || "+-#._".contains(c));
    let mut text: Vec<&str> = if is_language || opening.is_empty() { Vec::new() } else { vec![opening] };
    for line in lines {
        if let Some(last) = line.trim_end().strip_suffix("```") {
            if !last.trim().is_empty() {
                text.push(last);
            }
            break;
        }
        text.push(line);
    }
    Block::Code { language: is_language.then(|| opening.to_owned()), text: unescape(&text.join("\n")) }
}

/// Parses one bullet or numbered list line, returning `None` for ordinary text.
fn list_item(line: &str) -> Option<ListItem> {
    let trimmed = line.trim_start();
    let depth = u8::try_from((line.len() - trimmed.len()) / 2).unwrap_or(u8::MAX).min(8);
    if let Some(rest) = ["- ", "• ", "* "].iter().find_map(|bullet| trimmed.strip_prefix(bullet)) {
        return Some(ListItem { depth, number: None, content: parse_inline(rest) });
    }
    let (number, rest) = trimmed.split_once(". ")?;
    // A year at the end of a sentence isn't a list, so numbers stay short.
    let number = number.parse().ok().filter(|_| number.len() <= 3)?;
    Some(ListItem { depth, number: Some(number), content: parse_inline(rest) })
}

/// Parses inline mrkdwn starting from plain style.
#[must_use]
pub fn parse_inline(text: &str) -> Vec<Inline> {
    let mut out = Vec::new();
    read_inline(text, Style::default(), &mut out);
    out
}

/// Reads `src`, all of which has `style`, onto the end of `out`.
fn read_inline(src: &str, style: Style, out: &mut Vec<Inline>) {
    // Where the plain words not yet written out begin.
    let mut start = 0;
    let mut at = 0;
    // Markers known to have no closing one ahead, so that they're searched for once.
    let mut unclosed = String::new();

    while let Some(c) = src[at..].chars().next() {
        let rest = &src[at..];
        let before = src[..at].chars().next_back();
        let boundary = before.is_none_or(|b| !b.is_alphanumeric());

        let found: Option<(usize, Found)> = match c {
            '<' => entity(rest, style).map(|(len, inline)| (len, Found::One(inline))),
            '`' => inline_code_len(rest).map(|len| {
                let text = unescape(&rest[1..len - 1]);
                (len, Found::One(Inline::Text { text, style: Style { code: true, ..style } }))
            }),
            '*' | '_' | '~' if boundary && !unclosed.contains(c) => {
                let inner = match c {
                    '*' if !style.bold => Some(Style { bold: true, ..style }),
                    '_' if !style.italic => Some(Style { italic: true, ..style }),
                    '~' if !style.strike => Some(Style { strike: true, ..style }),
                    _ => None,
                };
                let opens = rest[1..].chars().next().is_some_and(|n| !n.is_whitespace() && n != c);
                inner.filter(|_| opens).and_then(|inner| {
                    let end = closing(rest, c);
                    if end.is_none() {
                        unclosed.push(c);
                    }
                    end.map(|end| (end + 1, Found::Styled(&rest[1..end], inner)))
                })
            }
            ':' if boundary => emoji(rest).map(|(len, name)| (len, Found::One(Inline::Emoji(name)))),
            'h' if boundary => bare_url_len(rest).map(|len| {
                let url = unescape(&rest[..len]);
                (len, Found::One(Inline::Link { url, label: None, style }))
            }),
            _ => None,
        };

        let Some((len, found)) = found else {
            at += c.len_utf8();
            continue;
        };
        push_text(&src[start..at], style, out);
        match found {
            Found::One(inline) => out.push(inline),
            Found::Styled(inner, style) => read_inline(inner, style, out),
        }
        at += len;
        start = at;
    }
    push_text(&src[start..], style, out);
}

/// What [`read_inline`] recognised at one place.
enum Found<'a> {
    /// A single finished inline token.
    One(Inline),
    /// Text between two markers, still to be read in the style they give it.
    Styled(&'a str, Style),
}

/// Appends unescaped plain text in `style` when `text` isn't empty.
fn push_text(text: &str, style: Style, out: &mut Vec<Inline>) {
    if !text.is_empty() {
        out.push(Inline::Text { text: unescape(text), style });
    }
}

/// Where the marker that opens `src` closes: after something other than a space, before something
/// other than a letter or digit, and on the same line.
fn closing(src: &str, marker: char) -> Option<usize> {
    let mut previous = marker;
    let mut i = marker.len_utf8();
    while i < src.len() {
        let rest = &src[i..];
        let Some(c) = rest.chars().next() else { break };
        if c == '\n' {
            return None;
        }
        if c == '`'
            && let Some(len) = inline_code_len(rest)
        {
            previous = '`';
            i += len;
            continue;
        }
        if c == marker && i > 1 && !previous.is_whitespace() {
            let after = src[i + c.len_utf8()..].chars().next();
            if after.is_none_or(|a| !a.is_alphanumeric()) {
                return Some(i);
            }
        }
        previous = c;
        i += c.len_utf8();
    }
    None
}

/// Reads `<…>` at the start of `src`: its length, and what it is.
fn entity(src: &str, style: Style) -> Option<(usize, Inline)> {
    let end = src[1..].find(['>', '<', '\n'])? + 1;
    let inside = src[1..end].trim();
    if !src[end..].starts_with('>') || inside.is_empty() {
        return None;
    }
    let (target, label) = inside.split_once('|').map_or((inside, None), |(t, l)| (t, Some(l)));
    let inline = if let Some(id) = target.strip_prefix('@') {
        Inline::Member(id.parse().ok()?)
    } else if let Some(id) = target.strip_prefix('#') {
        Inline::Channel(id.parse().ok()?)
    } else if let Some(word) = target.strip_prefix('!') {
        if let Some(id) = word.strip_prefix("subteam^") {
            Inline::Group(id.parse().ok()?)
        } else {
            Inline::Everyone([Reach::Here, Reach::Channel, Reach::Everyone].into_iter().find(|r| r.as_str() == word)?)
        }
    } else if ["https://", "http://", "mailto:"].iter().any(|scheme| target.starts_with(scheme)) {
        Inline::Link { url: unescape(target), label: label.filter(|l| !l.is_empty()).map(unescape), style }
    } else {
        return None;
    };
    Some((end + 1, inline))
}

/// Reads `:name:` at the start of `src`, with its skin tone if it has one.
fn emoji(src: &str) -> Option<(usize, String)> {
    const TONE: &str = ":skin-tone-";
    let is_name = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-+'".contains(c);
    let end = src[1..].find(|c| !is_name(c))? + 1;
    if end == 1 || !src[end..].starts_with(':') {
        return None;
    }
    let mut len = end + 1;
    let mut name = src[1..end].to_owned();
    if let Some(tone) = src[len..].strip_prefix(TONE)
        && let Some(digit) = tone.chars().next().filter(|d| ('2'..='6').contains(d))
        && tone[1..].starts_with(':')
    {
        name.push_str("::skin-tone-");
        name.push(digit);
        len += TONE.len() + 2;
    }
    Some((len, name))
}

/// Byte length of the web address at the start of `src`, without punctuation that ends a sentence.
///
/// Returns `None` when `src` doesn't start with `https://` or `http://` and something after it.
#[must_use]
pub fn bare_url_len(src: &str) -> Option<usize> {
    let scheme = ["https://", "http://"].into_iter().find(|s| src.starts_with(s))?;
    // An escaped `>` or `<` ends an address too. Looking no further than the end matters: a message
    // can hold thousands of addresses.
    let ends = |(at, c): (usize, char)| {
        let escaped = c == '&' && (src[at..].starts_with("&gt;") || src[at..].starts_with("&lt;"));
        (c.is_whitespace() || c == '<' || c == '>' || escaped).then_some(at)
    };
    let end = src.char_indices().find_map(ends).unwrap_or(src.len());
    let mut url = src[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', '\'', '"', '*', '_', '~']);
    // Keep a closing bracket only when the address opened it, as Wikipedia's do.
    let mut unopened = url.matches(')').count().saturating_sub(url.matches('(').count());
    while unopened > 0 && url.ends_with(')') {
        url = &url[..url.len() - 1];
        unopened -= 1;
    }
    (url.len() > scheme.len()).then_some(url.len())
}

/// Unit tests for mrkdwn parsing, mentions, links and escaping.
#[cfg(test)]
mod tests {
    use super::*;

    /// Unstyled text style used across tests.
    const PLAIN: Style = Style { bold: false, italic: false, strike: false, code: false };

    /// Shorthand for an [`Inline::Text`] node.
    fn text(text: &str, style: Style) -> Inline {
        Inline::Text { text: text.into(), style }
    }

    /// Parses `src` and asserts it yields one paragraph.
    fn paragraph(src: &str) -> Vec<Inline> {
        match parse(src).as_slice() {
            [Block::Paragraph(content)] => content.clone(),
            other => panic!("{src:?} should be one paragraph, not {other:?}"),
        }
    }

    /// Styled spans nest and require word boundaries.
    #[test]
    fn styles_nest_and_need_word_boundaries() {
        assert_eq!(
            paragraph("a *b _c_* `*d*`"),
            [
                text("a ", PLAIN),
                text("b ", Style { bold: true, ..PLAIN }),
                text("c", Style { bold: true, italic: true, ..PLAIN }),
                text(" ", PLAIN),
                text("*d*", Style { code: true, ..PLAIN }),
            ]
        );
        for literal in ["snake_case_name", "2 * 3 * 4", "*open", "**", "a ~ b"] {
            assert_eq!(paragraph(literal), [text(literal, PLAIN)], "{literal:?} has no styles");
        }
    }

    /// Links, mentions and emoji parse into their inline variants.
    #[test]
    fn links_mentions_and_emoji() {
        let (member, channel, group) = (MemberId::new(), ChannelId::new(), GroupId::new());
        let link = |url: &str, label: Option<&str>| Inline::Link { url: url.into(), label: label.map(Into::into), style: PLAIN };
        assert_eq!(
            paragraph(&format!(
                "<@{member}> see <#{channel}> <!subteam^{group}|@design> <!here> <https://a.b/?x=1&amp;y=2|the docs> :tada:"
            )),
            [
                Inline::Member(member),
                text(" see ", PLAIN),
                Inline::Channel(channel),
                text(" ", PLAIN),
                Inline::Group(group),
                text(" ", PLAIN),
                Inline::Everyone(Reach::Here),
                text(" ", PLAIN),
                link("https://a.b/?x=1&y=2", Some("the docs")),
                text(" ", PLAIN),
                Inline::Emoji("tada".into()),
            ]
        );
        assert_eq!(paragraph(&format!("<!subteam^{group}>")), [Inline::Group(group)]);
        assert_eq!(paragraph("<!subteam^not-a-uuid>"), [text("<!subteam^not-a-uuid>", PLAIN)]);
        assert_eq!(
            paragraph("(https://en.wikipedia.org/wiki/Rivet_(disambiguation))."),
            [text("(", PLAIN), link("https://en.wikipedia.org/wiki/Rivet_(disambiguation)", None), text(").", PLAIN)]
        );
        assert_eq!(paragraph(":wave::skin-tone-3:"), [Inline::Emoji("wave::skin-tone-3".into())]);
    }

    /// Unsafe URL schemes and links inside code are ignored.
    #[test]
    fn only_safe_links_are_links() {
        assert_eq!(paragraph("<javascript:alert(1)|click>"), [text("<javascript:alert(1)|click>", PLAIN)]);
        assert_eq!(paragraph("<file:///etc/passwd>"), [text("<file:///etc/passwd>", PLAIN)]);
        assert!(has_link("see https://example.com/docs"));
        assert!(has_link("<mailto:ada@example.com|Ada>"));
        assert!(!has_link("`https://example.com`"));
        assert!(!has_link("```\nhttps://example.com\n```"));
        assert!(!has_link("<javascript:alert(1)|click>"));
        assert_eq!(
            links("see https://a.example and `https://code.example` and <https://b.example|B> and https://a.example <mailto:x@y.z>"),
            vec!["https://a.example", "https://b.example"]
        );
        assert!(links("```\nhttps://fenced.example\n```").is_empty());
    }

    /// Lists, quotes, fenced code and paragraphs split cleanly into blocks.
    #[test]
    fn blocks() {
        let blocks = parse("Plan:\n- one\n  - two\n1. first\n> said\n> this\n```rust\nlet a = &amp;b;\n```\ndone");
        let item = |depth, number, s: &str| ListItem { depth, number, content: vec![text(s, PLAIN)] };
        assert_eq!(
            blocks,
            [
                Block::Paragraph(vec![text("Plan:", PLAIN)]),
                Block::List(vec![item(0, None, "one"), item(1, None, "two"), item(0, Some(1), "first")]),
                Block::Quote(vec![text("said\nthis", PLAIN)]),
                Block::Code { language: Some("rust".into()), text: "let a = &b;".into() },
                Block::Paragraph(vec![text("done", PLAIN)]),
            ]
        );
        assert_eq!(parse("```one line```"), [Block::Code { language: None, text: "one line".into() }]);
        assert_eq!(parse(" \n\n"), []);
    }

    /// Mentions inside code or escaped text are not extracted.
    #[test]
    fn mentions_skip_code_and_escaped_text() {
        let (a, b) = (MemberId::new(), MemberId::new());
        let (g1, g2) = (GroupId::new(), GroupId::new());
        assert_eq!(
            mentions(&format!("<@{a}> `<@{b}>` <@{a}> <!subteam^{g1}> `<!subteam^{g2}>` <!subteam^{g1}|@design>")),
            Mentions { members: vec![a], groups: vec![g1], everyone: false }
        );
        assert_eq!(mentions(&format!("```\n<!subteam^{g1}>\n```")), Mentions::default());
        assert_eq!(mentions(&format!("unmatched ` before <@{a}>")), Mentions { members: vec![a], ..Mentions::default() });
        assert!(mentions("- ask <!channel>").everyone);
        assert_eq!(mentions(&escape(&format!("<@{a}> <!subteam^{g1}> <!here>"))), Mentions::default());
    }

    /// The helpers for inline code and fences follow the same rules as the parser.
    #[test]
    fn inline_code_and_fence_helpers_match_parser_rules() {
        assert_eq!(inline_code_len("`abc` rest"), Some(5));
        assert_eq!(inline_code_len("``"), None);
        assert_eq!(inline_code_len("`unclosed"), None);
        assert_eq!(inline_code_len("`line1\nline2`"), None);

        let mut in_fence = false;
        assert!(!advance_fence("plain", &mut in_fence));
        assert!(advance_fence("```one line```", &mut in_fence));
        assert!(!in_fence);
        assert!(advance_fence("```rust", &mut in_fence));
        assert!(in_fence);
        assert!(advance_fence("let x = 1;", &mut in_fence));
        assert!(in_fence);
        assert!(advance_fence("```", &mut in_fence));
        assert!(!in_fence);
    }

    /// Plain rendering resolves mentions and strips markup.
    #[test]
    fn plain_text_names_everyone() {
        let id = MemberId::new();
        let group = GroupId::new();
        let shown = plain(
            &format!("*Hi* <@{id}> and <!subteam^{group}>,\nsee <https://a.b|this> &lt;3"),
            |_| "Ada".into(),
            |_| String::new(),
            |_| "design".into(),
        );
        assert_eq!(shown, "Hi @Ada and @design, see this <3");
    }

    /// Escaping and unescaping round-trip on angle brackets and ampersands.
    #[test]
    fn escaping_round_trips() {
        for s in ["a < b && c > d", "&lt;", "&amp;amp;"] {
            assert_eq!(unescape(&escape(s)), s);
        }
    }

    /// Text made to be slow to read must not be: this is quadratic without the care taken above.
    #[test]
    fn hostile_text_is_read_in_linear_time() {
        let started = std::time::Instant::now();
        for hostile in ["*a ", "<", "`a\n", "_a *b ~c ", ":a", "https://(", "https://&gt;", "<!subteam^"] {
            let _ = parse(&hostile.repeat(200_000 / hostile.len()));
        }
        let _ = parse(&format!("https://a{}", ")".repeat(200_000)));
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "took {:?}", started.elapsed());
    }
}
