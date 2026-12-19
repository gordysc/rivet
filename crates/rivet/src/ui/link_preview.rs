//! Link preview cards and same-workspace message expansions drawn below a message.
//!
//! All colours come from [`Kit`] and [`theme::Tokens`]. External preview images reserve their box
//! height while loading so surrounding messages never jump, and omit the image frame cleanly when
//! loading fails.

use rivet_core::links::{LinkPreview, MessageExpansion, MessageLink};
use rivet_core::message::Message;
use rune::{El, Span, SurfaceFit, TextStyle, Tx, col, el, icon, rich, row, text};
use rune_kit::Kit;
use url::Url;

use crate::app::{App, Home};
use crate::link_previews::{FocusedPreview, PreviewImageState, can_remove_preview};
use crate::pages::profile;
use crate::ui::{emoji, time};
use crate::{icons, theme};

/// Maximum card width in base points, scaled with text size.
const CARD_MAX_WIDTH: f32 = 404.0;
/// Width of the inner vertical accent bar on the left edge of each card.
const STRIPE_WIDTH: f32 = 3.0;
/// Maximum character length kept for a preview description (~3 lines at default text size).
const MAX_DESCRIPTION_CHARS: usize = 180;
/// Maximum character length kept for a compact embedded preview description (pins and search).
const MAX_COMPACT_DESCRIPTION_CHARS: usize = 120;
/// Maximum character length kept for an expanded message excerpt (~2-3 lines).
const MAX_EXPANSION_CHARS: usize = 180;

/// Shared context passed to individual external preview and message expansion card builders.
///
/// The lifetime `'a` borrows the frame's [`App`], [`Home`], [`Kit`], and target [`Message`].
struct CardContext<'a> {
    /// Whole app state for time-zone formatting.
    app: &'a App,
    /// Open workspace state for member names, image cache, and focus tracking.
    home: &'a Home,
    /// Theme tokens and typography for this frame.
    k: &'a Kit,
    /// Message that owns the preview or expansion cards.
    message: &'a Message,
    /// Whether the signed-in reader may dismiss previews on [`Self::message`].
    can_remove: bool,
    /// Whether external preview images are enabled in user preferences.
    show_images: bool,
    /// Whether compact message density is active.
    compact: bool,
}

/// Draws all external link previews and same-workspace message expansions for `message`.
///
/// Returns `None` when link previews are disabled in user preferences or when `message` has
/// neither external previews nor readable expansions.
#[must_use]
pub fn view(app: &App, home: &Home, k: &Kit, message: &Message, compact: bool) -> Option<El> {
    if !app.preferences.show_link_previews || message.deleted {
        return None;
    }
    let expansions = home.store.expansions(message.id);
    if message.previews.is_empty() && expansions.is_empty() {
        return None;
    }

    let ctx = CardContext {
        app,
        home,
        k,
        message,
        can_remove: can_remove_preview(home, message),
        show_images: app.preferences.show_link_preview_images,
        compact,
    };

    let mut stack =
        col().key(format!("link-previews-{}", message.id)).role("list").label("Link previews").w_full().min_w(0.0).gap(if compact {
            6.0
        } else {
            8.0
        });

    for (index, preview) in message.previews.iter().enumerate() {
        stack = stack.child(preview_card(&ctx, index, preview));
    }

    for (index, expansion) in expansions.iter().enumerate() {
        stack = stack.child(expansion_card(&ctx, index, expansion));
    }

    Some(stack)
}

/// Draws compact external link preview cards for secondary surfaces such as the channel Pins tab
/// and message search results.
///
/// Uses `k.c.layer_02` so the preview sits cleanly inside a `layer_01` parent card, omits the
/// dismiss button, and respects [`crate::preferences::Preferences::show_link_previews`] and
/// [`crate::preferences::Preferences::show_link_preview_images`]. Set `interactive_links` to
/// `false` when embedding inside an already-clickable container (such as a search result row) so
/// interactive controls are never nested.
#[must_use]
pub fn compact_cards(app: &App, home: &Home, k: &Kit, message: &Message, key_prefix: &str, interactive_links: bool) -> Option<El> {
    if !app.preferences.show_link_previews || message.deleted || message.previews.is_empty() {
        return None;
    }
    let show_images = app.preferences.show_link_preview_images;
    let stack = message.previews.iter().enumerate().fold(col().w_full().min_w(0.0).gap(6.0), |col_el, (index, preview)| {
        col_el.child(compact_preview_card(home, k, message.id, index, preview, key_prefix, show_images, interactive_links))
    });
    Some(stack)
}

/// Draws one compact external [`LinkPreview`] card for pins and search results.
#[expect(clippy::too_many_arguments, reason = "compact card shares the exact state needed by pins and search")]
fn compact_preview_card(
    home: &Home,
    k: &Kit,
    message: rivet_core::MessageId,
    index: usize,
    preview: &LinkPreview,
    key_prefix: &str,
    show_images: bool,
    interactive_links: bool,
) -> El {
    let site = site_label(preview);
    let title_text = preview_title(preview);
    let title_style = k.text(TextStyle { line_height: 18.0, ..TextStyle::new(13.5, 600.0) });
    let mut title_span = Span::new(0, title_text.len()).color(k.c.text_accent);
    if theme::tokens(k).underline_links {
        title_span = title_span.underline(k.c.text_accent);
    }
    let title_rich = rich(title_text.clone(), vec![title_span]).font(title_style).color(k.c.text_accent).wrap().w_full().min_w(0.0);
    let title_el = if interactive_links {
        let url_for_press = preview.url.clone();
        row()
            .key(format!("{key_prefix}-link-{index}"))
            .w_full()
            .min_w(0.0)
            .py(1.0)
            .radius(k.radius.sm)
            .hover_fill(k.c.hover)
            .role("link")
            .label(format!("{title_text}, {site}"))
            .help(preview.url.clone())
            .focusable(true)
            .on_press(move |s: &mut App, tx: &mut Tx| {
                if tx.open_url(&url_for_press).is_err() {
                    s.toast_error("That link couldn't be opened.");
                }
            })
            .child(title_rich)
    } else {
        title_rich
    };

    let mut inner = col()
        .w_full()
        .min_w(0.0)
        .pl(STRIPE_WIDTH + 10.0)
        .pr(10.0)
        .py(7.0)
        .gap(3.0)
        .child(text(site.clone()).font(k.ty.small_medium).color(k.c.text_muted).truncate())
        .child(title_el);

    if let Some(description) = preview.description.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        let clamped = clamp_excerpt(description, MAX_COMPACT_DESCRIPTION_CHARS);
        let desc_style = k.text(TextStyle { line_height: 17.0, ..TextStyle::new(12.5, 400.0) });
        inner = inner.child(text(clamped).font(desc_style).color(k.c.text_muted).wrap().w_full().min_w(0.0));
    }

    if show_images
        && let Some(image_path) = preview.image.as_deref()
        && let Some(image_el) = preview_image(home, k, message, index, preview, image_path, true)
    {
        inner = inner.child(col().w_full().min_w(0.0).pt(2.0).child(image_el));
    }

    el().key(format!("{key_prefix}-{index}"))
        .w_full()
        .min_w(0.0)
        .radius(k.radius.sm)
        .clip_rounded(k.radius.sm)
        .fill(k.c.layer_02)
        .border(1.0, k.c.border_weak)
        .child(inner)
        .child(el().pin(Some(0.0), Some(0.0), None, Some(0.0)).w(STRIPE_WIDTH).fill(k.c.border_strong).a11y_hidden())
}

/// Draws one external [`LinkPreview`] card with site name, clickable title, description, optional
/// image, and hover/focus remove button.
fn preview_card(ctx: &CardContext<'_>, index: usize, preview: &LinkPreview) -> El {
    let CardContext { home, k, message, can_remove, show_images, compact, .. } = *ctx;
    let id = message.id;
    let channel = message.channel;
    let card_id = FocusedPreview { message: id, expansion: false, index };
    let is_focused = home.link_previews.is_focused(card_id);
    let site = site_label(preview);
    let title_text = preview_title(preview);
    let target_label = preview.title.as_deref().filter(|t| !t.trim().is_empty()).unwrap_or(&site);

    let mut header = row()
        .w_full()
        .min_w(0.0)
        .gap(6.0)
        .center_y()
        .child(text(site.clone()).font(k.ty.small_medium).color(k.c.text_muted).truncate().grow(1.0).min_w(0.0));
    if can_remove {
        header = header.pr(k.text_size(24.0));
    }

    let url_for_press = preview.url.clone();
    let title_style = k.text(TextStyle { line_height: 19.0, ..TextStyle::new(14.0, 600.0) });
    let mut title_span = Span::new(0, title_text.len()).color(k.c.text_accent);
    if theme::tokens(k).underline_links {
        title_span = title_span.underline(k.c.text_accent);
    }
    let title_link = row()
        .key(format!("preview-link-{id}-{index}"))
        .w_full()
        .min_w(0.0)
        .py(1.0)
        .radius(k.radius.sm)
        .hover_fill(k.c.hover)
        .role("link")
        .label(format!("{title_text}, {site}"))
        .help(preview.url.clone())
        .focusable(true)
        .on_press(move |s: &mut App, tx: &mut Tx| {
            if tx.open_url(&url_for_press).is_err() {
                s.toast_error("That link couldn't be opened.");
            }
        })
        .child(rich(title_text.clone(), vec![title_span]).font(title_style).color(k.c.text_accent).wrap().w_full().min_w(0.0));

    let pad_x = if compact { 10.0 } else { 12.0 };
    let pad_y = if compact { 7.0 } else { 9.0 };
    let mut inner = col()
        .w_full()
        .min_w(0.0)
        .pl(STRIPE_WIDTH + pad_x)
        .pr(pad_x)
        .py(pad_y)
        .gap(if compact { 3.0 } else { 4.0 })
        .child(header)
        .child(title_link);

    if let Some(description) = preview.description.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        let clamped = clamp_excerpt(description, MAX_DESCRIPTION_CHARS);
        let desc_style = k.text(TextStyle { line_height: 18.0, ..TextStyle::new(13.0, 400.0) });
        inner = inner.child(text(clamped).font(desc_style).color(k.c.text_muted).wrap().w_full().min_w(0.0));
    }

    if show_images
        && let Some(image_path) = preview.image.as_deref()
        && let Some(image_el) = preview_image(home, k, id, index, preview, image_path, compact)
    {
        inner = inner.child(col().w_full().min_w(0.0).pt(3.0).child(image_el));
    }

    let card_key = format!("preview-card-{id}-{index}");
    let mut card = el()
        .key(card_key.clone())
        .hover_group()
        .group_focus_within(card_key)
        .role("listitem")
        .label(format!("Link preview: {title_text}, {site}"))
        .w_full()
        .max_w(k.text_size(CARD_MAX_WIDTH))
        .min_w(0.0)
        .radius(k.radius.md)
        .clip_rounded(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .on_focus_within_change(move |s: &mut App, inside, _| {
            s.set_focused_preview(card_id, inside);
        })
        .child(inner)
        .child(el().pin(Some(0.0), Some(0.0), None, Some(0.0)).w(STRIPE_WIDTH).fill(k.c.border_strong).a11y_hidden());
    if can_remove {
        card = card.child(el().pin(None, Some(6.0), Some(6.0), None).child(remove_button(
            k,
            format!("preview-remove-{id}-{index}"),
            format!("Remove preview for {target_label}"),
            is_focused,
            channel,
            id,
            preview.url.clone(),
        )));
    }
    card
}

/// Draws the reserved image frame for an external [`LinkPreview`], omitting it completely if
/// loading failed so text-only cards stay clean.
fn preview_image(
    home: &Home,
    k: &Kit,
    message: rivet_core::MessageId,
    index: usize,
    preview: &LinkPreview,
    image_path: &str,
    compact: bool,
) -> Option<El> {
    let state = home.link_previews.state(image_path);
    if matches!(state, Some(PreviewImageState::Failed)) {
        return None;
    }

    let box_h = reserved_image_height(k, preview, compact);
    let element = match state {
        Some(PreviewImageState::Ready(pixels)) => el()
            .key(format!("preview-image-{message}-{index}"))
            .w_full()
            .h(box_h)
            .radius(k.radius.sm)
            .clip_rounded(k.radius.sm)
            .pixels_fit(pixels, SurfaceFit::Fill)
            .border(1.0, k.c.border_weak)
            .a11y_hidden(),
        Some(PreviewImageState::Loading) | None => row()
            .key(format!("preview-image-loading-{message}-{index}"))
            .w_full()
            .h(box_h)
            .radius(k.radius.sm)
            .fill(k.c.layer_02)
            .border(1.0, k.c.border_weak)
            .center()
            .gap(6.0)
            .role("status")
            .label("Loading preview image")
            .child(icon(&icons::IMAGE, k.text_size(16.0)).color(k.c.icon_muted).a11y_hidden())
            .child(text("Loading image…").font(k.ty.small).color(k.c.text_faint).a11y_hidden()),
        Some(PreviewImageState::Failed) => return None,
    };
    Some(element)
}

/// Computes a deterministic preview image box height from server-reported dimensions so the
/// loading placeholder and loaded bitmap occupy identical vertical space and never cause jumps.
fn reserved_image_height(k: &Kit, preview: &LinkPreview, compact: bool) -> f32 {
    let max_w = k.text_size(CARD_MAX_WIDTH - 28.0);
    let min_h = if compact { 84.0 } else { 96.0 };
    let max_h = if compact { 116.0 } else { 152.0 };
    let ratio = match (preview.image_width, preview.image_height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (h as f32) / (w as f32),
        // Standard 16:9 card aspect ratio when dimensions weren't reported.
        _ => 9.0 / 16.0,
    };
    (max_w * ratio).clamp(min_h, max_h).round()
}

/// Draws one same-workspace [`MessageExpansion`] card showing author, channel, timestamp, and a
/// short excerpt of the linked message. Clicking jumps to the linked message.
fn expansion_card(ctx: &CardContext<'_>, index: usize, expansion: &MessageExpansion) -> El {
    let CardContext { app, home, k, message, can_remove, compact, .. } = *ctx;
    let id = message.id;
    let channel = message.channel;
    let card_id = FocusedPreview { message: id, expansion: true, index };
    let is_focused = home.link_previews.is_focused(card_id);

    let author_name = home.member_name(expansion.author);
    let channel_label = format!("#{}", expansion.channel_name);
    let clock = time::clock(expansion.created_at, &app.zone);
    let excerpt = clamp_excerpt(&home.plain(&expansion.text), MAX_EXPANSION_CHARS);
    let avatar_size = k.text_size(if compact { 16.0 } else { 18.0 });

    let workspace = home.store.workspace().id;
    let jump_link = MessageLink::parse(&expansion.url).unwrap_or(MessageLink {
        workspace,
        channel: expansion.channel,
        message: expansion.message,
        thread: None,
        seq: None,
    });

    let pad_x = if compact { 10.0 } else { 12.0 };
    let pad_y = if compact { 7.0 } else { 9.0 };
    let mut meta = row()
        .w_full()
        .min_w(0.0)
        .pl(STRIPE_WIDTH + pad_x)
        .pr(if can_remove { pad_x + k.text_size(24.0) } else { pad_x })
        .pt(pad_y)
        .gap(6.0)
        .center_y()
        .flex_wrap()
        .child(profile::author_avatar(home, k, expansion.author, avatar_size, format!("expansion-avatar-{id}-{index}")))
        .child(profile::author_name(home, k, expansion.author, true, format!("expansion-author-{id}-{index}")))
        .child(text(channel_label.clone()).font(k.ty.small_medium).color(k.c.text_muted).truncate())
        .child(text("·").font(k.ty.small).color(k.c.text_faint).a11y_hidden())
        .child(text(clock.clone()).font(k.ty.small).color(k.c.text_faint));
    if can_remove {
        meta = meta.min_h(k.text_size(22.0));
    }

    let excerpt_style = k.text(TextStyle { line_height: 19.0, ..TextStyle::new(13.5, 400.0) });
    let excerpt_el = if excerpt.is_empty() {
        text("Open linked message").font(k.ty.small_medium).color(k.c.text_accent)
    } else {
        emoji::attach_inline_images(
            text(excerpt.clone()).font(excerpt_style).color(k.c.text_muted).wrap().w_full().min_w(0.0),
            k,
            home,
            &excerpt,
            15.0,
        )
    };

    // Keep the jump button separate from the author avatar/name triggers so profile hover cards
    // and clicks work without nesting interactive elements.
    let jump_button = col()
        .key(format!("expansion-jump-{id}-{index}"))
        .w_full()
        .min_w(0.0)
        .pl(STRIPE_WIDTH + pad_x)
        .pr(pad_x)
        .pt(if compact { 2.0 } else { 4.0 })
        .pb(pad_y)
        .hover_fill(k.c.hover)
        .role("button")
        .label(format!("Open message from {author_name} in {channel_label} at {clock}"))
        .help(format!("Jump to message in {channel_label}"))
        .focusable(true)
        .on_press(move |s: &mut App, tx: &mut Tx| s.open_message_link(jump_link, tx))
        .child(excerpt_el);

    let card_key = format!("expansion-card-{id}-{index}");
    let mut card = el()
        .key(card_key.clone())
        .hover_group()
        .group_focus_within(card_key)
        .role("listitem")
        .label(format!("Linked message from {author_name} in {channel_label}"))
        .w_full()
        .max_w(k.text_size(CARD_MAX_WIDTH))
        .min_w(0.0)
        .radius(k.radius.md)
        .clip_rounded(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .on_focus_within_change(move |s: &mut App, inside, _| {
            s.set_focused_preview(card_id, inside);
        })
        .child(col().w_full().min_w(0.0).child(meta).child(jump_button))
        .child(el().pin(Some(0.0), Some(0.0), None, Some(0.0)).w(STRIPE_WIDTH).fill(theme::tokens(k).copper.alpha(0.75)).a11y_hidden());
    if can_remove {
        card = card.child(el().pin(None, Some(6.0), Some(6.0), None).child(remove_button(
            k,
            format!("preview-remove-exp-{id}-{index}"),
            format!("Remove message preview from {author_name}"),
            is_focused,
            channel,
            id,
            expansion.url.clone(),
        )));
    }
    card
}

/// Draws the subtle dismiss button shown on card hover or keyboard focus for authors and admins.
fn remove_button(
    k: &Kit,
    key: String,
    label: String,
    visible_for_focus: bool,
    channel: rivet_core::ChannelId,
    message: rivet_core::MessageId,
    url: String,
) -> El {
    let side = k.text_size(22.0);
    let icon_side = k.text_size(13.0);
    let button = row()
        .key(key)
        .size(side, side)
        .radius(k.radius.sm)
        .center()
        .hover_fill(k.c.hover)
        .role("button")
        .label(label)
        .help("Remove preview")
        .focusable(true)
        .on_press(move |s: &mut App| s.remove_link_preview(channel, message, Some(url.clone())))
        .child(icon(&icons::CLOSE, icon_side).color(k.c.icon_muted).a11y_hidden());
    if visible_for_focus { button } else { button.group_opacity(0.0, 1.0) }
}

/// Returns the site label for `preview`: its Open Graph site name, or the URL's host as fallback.
fn site_label(preview: &LinkPreview) -> String {
    if let Some(name) = preview.site_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return name.to_owned();
    }
    Url::parse(&preview.url).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_else(|| preview.url.clone())
}

/// Returns the title text for `preview`, falling back to a readable URL when no title was extracted.
fn preview_title(preview: &LinkPreview) -> String {
    if let Some(title) = preview.title.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        return title.to_owned();
    }
    preview.url.clone()
}

/// Collapses repeated whitespace and clips `raw` cleanly at a word boundary to at most `max_chars`.
fn clamp_excerpt(raw: &str, max_chars: usize) -> String {
    let normalized: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= max_chars {
        return normalized;
    }
    let mut clipped: String = normalized.chars().take(max_chars).collect();
    if let Some(last_space) = clipped.rfind(' ')
        && last_space > max_chars / 2
    {
        clipped.truncate(last_space);
    }
    clipped.push('…');
    clipped
}

#[cfg(test)]
mod tests {
    //! Unit tests for link preview text formatting helpers.

    use super::*;

    /// Checks that whitespace collapses cleanly and long descriptions clip on a word boundary.
    #[test]
    fn clamp_excerpt_normalizes_and_truncates_on_word_boundary() {
        assert_eq!(clamp_excerpt("  hello\n\tworld  ", 40), "hello world");
        let clipped = clamp_excerpt("one two three four five six seven", 18);
        assert!(clipped.ends_with('…'));
        assert!(clipped.chars().count() <= 19);
        assert!(!clipped.contains("fou…"));
    }

    /// Checks that `site_label` falls back to the URL host when `site_name` is missing.
    #[test]
    fn site_label_falls_back_to_host() {
        let preview = LinkPreview {
            url: "https://docs.example.com/guide/intro".into(),
            site_name: None,
            title: Some("Guide".into()),
            description: None,
            image: None,
            image_width: None,
            image_height: None,
        };
        assert_eq!(site_label(&preview), "docs.example.com");
    }
}
