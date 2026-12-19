//! Emoji by their short names.

/// The emoji a short name stands for, without colons and with a skin tone if it has one, as in
/// `wave::skin-tone-4`. `None` for one this workspace or a newer Unicode added.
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
