//! Rivet's look: warm graphite or paper, one copper accent, and colour kept for meaning.

use rune::{Color, Shadow, oklch};
use rune_kit::{Kit, KitExt, PaletteSeed};
use uuid::Uuid;

/// Colours Rivet adds to the kit.
#[derive(Clone, Copy, Debug)]
pub struct Tokens {
    /// Someone is here.
    pub present: Color,
    /// Behind a message that mentions the reader.
    pub mention: Color,
    /// Copper deep enough for white on it: counts, the send button and the app's mark.
    pub copper: Color,
    /// What floats above a conversation, such as the buttons over a message.
    pub raised: Color,
    /// Faces without a picture, and names that need telling apart.
    pub people: [Color; 8],
}

// Registers `Tokens` as a cached extension derived once per `Kit` theme.
impl KitExt for Tokens {
    fn derive(kit: &Kit) -> Self {
        // Equal lightness and chroma, so nobody stands out. White initials stay readable on all.
        Self {
            present: if kit.dark { Color::srgb(0x5fbf7f) } else { Color::srgb(0x23804a) },
            mention: kit.c.text_accent.alpha(if kit.dark { 0.10 } else { 0.08 }),
            copper: if kit.dark { Color::srgb(0xc2552a) } else { Color::srgb(0xb04a1e) },
            raised: if kit.dark { kit.c.layer_02 } else { Color::WHITE },
            people: [35.0, 75.0, 130.0, 165.0, 215.0, 255.0, 300.0, 350.0].map(|hue| oklch(0.50, 0.085, hue)),
        }
    }
}

/// The kit everything is drawn with.
#[must_use]
pub fn kit(dark: bool) -> Kit {
    let seed = if dark {
        PaletteSeed { bg: Color::srgb(0x1a1917), fg: Color::srgb(0xf1eee9), accent: Color::srgb(0xe8996b) }
    } else {
        PaletteSeed { bg: Color::srgb(0xffffff), fg: Color::srgb(0x211e1a), accent: Color::srgb(0xa84a1c) }
    };
    let mut k = Kit::from_palette(seed);
    let c = &mut k.c;
    // The sidebar and window sit a step behind the panel, so the conversation reads as the page.
    c.bg_deep = if dark { Color::srgb(0x11100f) } else { Color::srgb(0xf3f0eb) };
    c.page = c.bg_deep;
    c.border_focus = c.text_accent;
    // The derived ring is too faint to say where to type.
    let ring = Shadow { spread: 1.0, color: c.border_strong, ..Shadow::default() };
    // The derived knob is the text colour, which is near black on a light theme's switch.
    [c.knob, c.knob_on] = [Color::WHITE; 2];
    if !dark {
        // The derived surfaces take too much of the accent beside white.
        [c.layer_01, c.layer_02, c.layer_03, c.layer_04] = [0xf8f6f3, 0xf1eee9, 0xe8e4dd, 0xdbd6cd].map(Color::srgb);
        c.text_muted = Color::srgb(0x68625a);
    }
    k.elevation = k.elevation.clone().with_input(vec![ring]);
    k
}

/// Rivet's own colours in this kit.
#[must_use]
pub fn tokens(k: &Kit) -> Tokens {
    *k.ext::<Tokens>()
}

/// A steady colour for a person or workspace, the same everywhere it's shown.
#[must_use]
pub fn person_colour(k: &Kit, id: Uuid) -> Color {
    let people = tokens(k).people;
    // UUIDv7 starts with the time, so only the end tells apart people who joined together.
    people[usize::from(id.as_bytes()[15]) % people.len()]
}

#[cfg(test)]
mod tests {
    //! Unit tests checking WCAG AA contrast ratios across light and dark themes.

    use super::*;

    /// Computes the WCAG relative luminance contrast ratio between two colours.
    fn contrast(a: Color, b: Color) -> f32 {
        let (a, b) = (a.luminance(), b.luminance());
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// Checks that primary, muted, and accent inks meet 4.5:1 contrast on main surfaces.
    #[test]
    fn text_meets_wcag_aa_on_every_surface_it_sits_on() {
        for dark in [true, false] {
            let k = kit(dark);
            for (name, ink) in [("base", k.c.text_base), ("muted", k.c.text_muted), ("accent", k.c.text_accent)] {
                for surface in [k.c.page, k.c.bg_base, k.c.layer_01] {
                    let ratio = contrast(ink, surface);
                    assert!(ratio >= 4.5, "{name} text is {ratio:.2}:1 (dark: {dark})");
                }
            }
        }
    }

    /// Checks that white text meets 4.5:1 contrast on copper and every avatar background colour.
    #[test]
    fn white_is_readable_on_copper_and_faces() {
        for dark in [true, false] {
            let tokens = tokens(&kit(dark));
            for colour in tokens.people.into_iter().chain([tokens.copper]) {
                let ratio = contrast(Color::WHITE, colour);
                assert!(ratio >= 4.5, "white is {ratio:.2}:1 on {colour:?} (dark: {dark})");
            }
        }
    }
}
