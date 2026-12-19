//! Built-in and custom emoji lookup and rendering helpers.
//!
//! Every surface that draws an emoji (messages, reactions, statuses, suggestions, previews, and
//! sidebar section headers) goes through this module so custom images, alias chains, skin tones,
//! reduced motion, and `:name:` fallbacks behave identically everywhere.

use rivet_client::store::ResolvedEmoji;
use rivet_core::member::Status;
use rune::{Color, El, InlineImage, Pixels, SurfaceFit, TextStyle, el, row, text};
use rune_kit::Kit;

use crate::app::Home;
use crate::theme;

/// How an emoji short name resolves for drawing in the current workspace.
#[derive(Clone, Debug)]
pub enum Resolved<'a> {
    /// A built-in Unicode emoji glyph (including optional skin-tone modifier or alias to built-in).
    Glyph(&'static str),
    /// A workspace custom emoji picture whose decoded pixels are ready to paint.
    Image(&'a Pixels),
    /// Still downloading/decoding, failed, or removed: render `:name:` text instead.
    Fallback(String),
}

/// The Unicode glyph a built-in short name stands for, without colons and with a skin tone if it
/// has one, as in `wave::skin-tone-4`. `None` for custom workspace emoji or unknown names.
#[must_use]
pub fn glyph(name: &str) -> Option<&'static str> {
    let (name, tone) = match name.split_once("::skin-tone-") {
        Some((name, tone)) => (name, tone.parse::<usize>().ok()),
        None => (name, None),
    };
    let emoji = emojis::get_by_shortcode(name)?;
    // Slack counts tones from 2, as the palest covers two of the scale they're named after.
    // `checked_sub(1)?` yields `None` on tone 0 instead of underflowing `usize`.
    let toned = tone.and_then(|tone| emoji.skin_tones()?.nth(tone.checked_sub(1)?));
    Some(toned.unwrap_or(emoji).as_str())
}

/// Resolves `name` (without colons) against `home`'s custom workspace emoji and built-in Unicode
/// emoji, honouring `reduced_motion` for animated GIFs.
#[must_use]
pub fn resolve<'a>(home: &'a Home, name: &str, reduced_motion: bool) -> Resolved<'a> {
    let clean = name.trim_matches(':');
    if !clean.contains("::skin-tone-") {
        match home.store.resolve_emoji(clean) {
            Some(ResolvedEmoji::Custom(custom)) => {
                return match home.emoji_images.pixels(custom.id, reduced_motion) {
                    Some(pixels) => Resolved::Image(pixels),
                    None => Resolved::Fallback(format!(":{clean}:")),
                };
            }
            Some(ResolvedEmoji::Builtin(builtin)) => {
                return glyph(builtin).map_or_else(|| Resolved::Fallback(format!(":{clean}:")), Resolved::Glyph);
            }
            None => {}
        }
    }
    match glyph(clean) {
        Some(g) => Resolved::Glyph(g),
        None => Resolved::Fallback(format!(":{clean}:")),
    }
}

/// Draws `name` (without colons) at `size` points (scaled by `k.text_scale()`).
///
/// Renders a crisp contained image when a custom emoji is loaded, a Unicode glyph for built-ins
/// and aliases to built-ins, or quiet `:name:` fallback text while loading or after removal.
#[must_use]
pub fn view(k: &Kit, home: &Home, name: &str, size: f32) -> El {
    let reduced_motion = theme::tokens(k).reduced_motion;
    match resolve(home, name, reduced_motion) {
        Resolved::Glyph(g) => text(g).font(k.text(TextStyle::new(size, 400.0))).a11y_hidden(),
        Resolved::Image(pixels) => {
            let side = k.text_size(size).round();
            el().size(side, side).pixels_fit(pixels, SurfaceFit::Fit).a11y_hidden()
        }
        Resolved::Fallback(code) => text(code).font(k.ty.small).color(k.c.text_muted).truncate().a11y_hidden(),
    }
}

/// Draws a custom emoji or built-in emoji inside a fixed `box_size` square container, suitable for
/// picker tiles, suggestion leading icons, and management list rows.
#[must_use]
pub fn boxed(k: &Kit, home: &Home, name: &str, glyph_size: f32, box_size: f32) -> El {
    let reduced_motion = theme::tokens(k).reduced_motion;
    match resolve(home, name, reduced_motion) {
        Resolved::Glyph(g) => {
            row().size(box_size, box_size).center().a11y_hidden().child(text(g).font(k.text(TextStyle::new(glyph_size, 400.0))))
        }
        Resolved::Image(pixels) => {
            let img_side = k.text_size(glyph_size + 2.0).min(box_size).round();
            row().size(box_size, box_size).center().a11y_hidden().child(el().size(img_side, img_side).pixels_fit(pixels, SurfaceFit::Fit))
        }
        Resolved::Fallback(code) => row()
            .size(box_size, box_size)
            .px(2.0)
            .center()
            .radius(k.radius.sm)
            .fill(k.c.layer_02)
            .a11y_hidden()
            .child(text(code).font(k.text(TextStyle::new(10.0, 500.0))).color(k.c.text_muted).truncate()),
    }
}

/// Draws a member's active status emoji (built-in or custom) with its status text as a tooltip.
///
/// Returns `None` when `status.emoji` is empty.
#[must_use]
pub fn status_badge(k: &Kit, home: &Home, status: &Status, size: f32) -> Option<El> {
    let code = status.emoji.trim().trim_matches(':');
    if code.is_empty() {
        return None;
    }
    let tip = if status.text.trim().is_empty() { format!(":{code}:") } else { format!(":{code}: {}", status.text.trim()) };
    Some(row().center_y().role("status").label(tip.clone()).help(tip).child(view(k, home, code, size)))
}

/// Draws a member's active status (optional custom/built-in emoji plus optional note text) on one
/// compact row, returning `None` when both are empty.
#[must_use]
pub fn status_row(k: &Kit, home: &Home, status: &Status, glyph_size: f32, color: Color) -> Option<El> {
    let code = status.emoji.trim().trim_matches(':');
    let note = status.text.trim();
    if code.is_empty() && note.is_empty() {
        return None;
    }
    let mut line = row().gap(5.0).center_y().min_w(0.0);
    if !code.is_empty() {
        line = line.child(view(k, home, code, glyph_size));
    }
    if !note.is_empty() {
        line = line.child(text(status.text.clone()).font(k.ty.text_small).color(color).truncate());
    }
    Some(line)
}

/// Attaches inline custom-emoji images to a plain text `El` built from `raw` without shifting any
/// byte offsets, keeping existing `TextHighlight` spans exact.
#[must_use]
pub fn attach_inline_images(mut el: El, k: &Kit, home: &Home, raw: &str, size: f32) -> El {
    if !raw.contains(':') || home.store.custom_emojis().len() == 0 {
        return el;
    }
    let reduced_motion = theme::tokens(k).reduced_motion;
    let side = k.text_size(size);
    let ascent = side * 0.80;
    let descent = side - ascent;
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b':' {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < bytes.len() && matches!(bytes[j], b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' | b'+' | b'\'') {
            j += 1;
        }
        if j > i + 1 && j < bytes.len() && bytes[j] == b':' {
            let name = &raw[i + 1..j];
            if let Resolved::Image(pixels) = resolve(home, name, reduced_motion) {
                let code = raw[i..=j].to_owned();
                el = el.inline_image(i..(j + 1), InlineImage::new(pixels.clone(), side, ascent, descent).label(code.clone()).help(code));
            }
            i = j + 1;
        } else {
            i += 1;
        }
    }
    el
}

#[cfg(test)]
mod tests {
    //! Unit tests for emoji shortcode and skin-tone lookups.

    use super::*;

    /// Checks standard shortcodes, skin tones, unsupported tones, and unknown names.
    #[test]
    fn names_and_tones_find_their_emoji() {
        assert_eq!(glyph("tada"), Some("🎉"));
        assert_eq!(glyph("+1"), Some("👍"));
        assert_eq!(glyph("+1::skin-tone-6"), Some("👍🏿"));
        assert_eq!(glyph("tada::skin-tone-3"), Some("🎉"));
        assert_eq!(glyph("party_parrot"), None);
    }
}
