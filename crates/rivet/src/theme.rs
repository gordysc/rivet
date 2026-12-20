//! Rivet's look: seven curated sidebar and accent themes in light and dark, with colour kept for
//! meaning and verified contrast across every surface.

use rune::{Color, Shadow, oklch};
use rune_kit::{Kit, KitExt, PaletteSeed, legible_on_all, over};
use uuid::Uuid;

use crate::preferences::ThemeId;

/// Colours Rivet adds to the kit.
#[derive(Clone, Copy, Debug)]
pub struct Tokens {
    /// Someone is here.
    pub present: Color,
    /// Behind a message that mentions the reader.
    pub mention: Color,
    /// Subtle warm wash behind a pinned message.
    pub pinned: Color,
    /// Momentary accent wash behind a message just jumped to from a link.
    pub highlight: Color,
    /// Solid accent deep enough for white ink: counts, the send button, and the app's mark.
    pub copper: Color,
    /// What floats above a conversation, such as the buttons over a message.
    pub raised: Color,
    /// Faces without a picture, and names that need telling apart.
    pub people: [Color; 8],
    /// Whether links in messages always draw an underline.
    pub underline_links: bool,
    /// Whether reduced motion is active for this frame (pauses animated emoji and transitions).
    pub reduced_motion: bool,
}

/// Preview colours for one theme card in Preferences.
#[derive(Clone, Copy, Debug)]
pub struct Swatch {
    /// Sidebar and outer frame colour.
    pub sidebar: Color,
    /// Main conversation surface colour.
    pub surface: Color,
    /// Accent ink and active highlight colour.
    pub accent: Color,
    /// Deep accent fill used for badges and primary marks.
    pub solid: Color,
}

/// Authored seed colours for one theme in either dark or light mode.
#[derive(Clone, Copy)]
struct Scheme {
    /// Main conversation panel background.
    bg: u32,
    /// Sidebar and window frame background.
    sidebar: u32,
    /// Primary text colour.
    fg: u32,
    /// Accent text and focus-ring colour.
    accent: u32,
    /// Solid accent fill deep enough for white text.
    solid: u32,
    /// Optional explicit light-mode neutral layer ramp (`layer_01`..`layer_04`).
    light_layers: Option<[u32; 4]>,
}

/// Returns the authored dark or light [`Scheme`] for `theme`.
const fn scheme(theme: ThemeId, dark: bool) -> Scheme {
    match (theme, dark) {
        (ThemeId::Copper, true) => {
            Scheme { bg: 0x1a1917, sidebar: 0x11100f, fg: 0xf1eee9, accent: 0xe8996b, solid: 0xb84e24, light_layers: None }
        }
        (ThemeId::Copper, false) => Scheme {
            bg: 0xffffff,
            sidebar: 0xf3f0eb,
            fg: 0x211e1a,
            accent: 0xa84a1c,
            solid: 0xb04a1e,
            light_layers: Some([0xf8f6f3, 0xf1eee9, 0xe8e4dd, 0xdbd6cd]),
        },
        (ThemeId::Slate, true) => {
            Scheme { bg: 0x16191f, sidebar: 0x0e1117, fg: 0xedf1f7, accent: 0x7ab3ff, solid: 0x2563c4, light_layers: None }
        }
        (ThemeId::Slate, false) => Scheme {
            bg: 0xffffff,
            sidebar: 0xecf0f6,
            fg: 0x181d26,
            accent: 0x1d5bbf,
            solid: 0x1d5bbf,
            light_layers: Some([0xf5f7fb, 0xebf0f7, 0xe0e7f1, 0xd0d9e8]),
        },
        (ThemeId::Forest, true) => {
            Scheme { bg: 0x161c19, sidebar: 0x0e1411, fg: 0xedf3ef, accent: 0x6cd498, solid: 0x1e7a48, light_layers: None }
        }
        (ThemeId::Forest, false) => Scheme {
            bg: 0xffffff,
            sidebar: 0xebf2ee,
            fg: 0x17221c,
            accent: 0x187042,
            solid: 0x187042,
            light_layers: Some([0xf4f8f5, 0xeaf2ed, 0xdfe9e3, 0xcfdcd4]),
        },
        (ThemeId::Aubergine, true) => {
            Scheme { bg: 0x1c1720, sidebar: 0x140f18, fg: 0xf3eef6, accent: 0xc799ff, solid: 0x7444b8, light_layers: None }
        }
        (ThemeId::Aubergine, false) => Scheme {
            bg: 0xffffff,
            sidebar: 0xf3eef7,
            fg: 0x221929,
            accent: 0x6b38b0,
            solid: 0x6b38b0,
            light_layers: Some([0xf8f5fb, 0xf1ebf7, 0xe7def0, 0xd9cde6]),
        },
        (ThemeId::Ocean, true) => {
            Scheme { bg: 0x141c1f, sidebar: 0x0c1316, fg: 0xecf3f5, accent: 0x5ec9d6, solid: 0x117482, light_layers: None }
        }
        (ThemeId::Ocean, false) => Scheme {
            bg: 0xffffff,
            sidebar: 0xeaf2f4,
            fg: 0x152226,
            accent: 0x0e6c7a,
            solid: 0x0e6c7a,
            light_layers: Some([0xf4f8f9, 0xe9f2f4, 0xdde9ec, 0xccdde1]),
        },
        (ThemeId::Ochre, true) => {
            Scheme { bg: 0x1c1a14, sidebar: 0x13110c, fg: 0xf4f0e6, accent: 0xe8b85a, solid: 0x99630c, light_layers: None }
        }
        (ThemeId::Ochre, false) => Scheme {
            bg: 0xffffff,
            sidebar: 0xf5f1e6,
            fg: 0x241f14,
            accent: 0x8c5908,
            solid: 0x8c5908,
            light_layers: Some([0xf9f7f0, 0xf3eee1, 0xeae3d1, 0xddd4bc]),
        },
        (ThemeId::Rose, true) => {
            Scheme { bg: 0x1e171a, sidebar: 0x150f12, fg: 0xf5eef0, accent: 0xf092a8, solid: 0xb83254, light_layers: None }
        }
        (ThemeId::Rose, false) => Scheme {
            bg: 0xffffff,
            sidebar: 0xf6eef0,
            fg: 0x26181c,
            accent: 0xa8294a,
            solid: 0xa8294a,
            light_layers: Some([0xfaf5f6, 0xf4eaed, 0xecdfe3, 0xe0ced4]),
        },
    }
}

/// Builds the default avatar palette with uniform perceptual lightness so white initials stay legible.
fn avatar_palette() -> [Color; 8] {
    [35.0, 75.0, 130.0, 165.0, 215.0, 255.0, 300.0, 350.0].map(|hue| oklch(0.50, 0.085, hue))
}

// Registers `Tokens` as a fallback extension when no theme override was attached via `Kit::set_ext`.
impl KitExt for Tokens {
    fn derive(kit: &Kit) -> Self {
        Self {
            present: if kit.dark { Color::srgb(0x5fbf7f) } else { Color::srgb(0x23804a) },
            mention: kit.c.text_accent.alpha(if kit.dark { 0.10 } else { 0.08 }),
            pinned: if kit.dark { Color::srgb(0xd9a24c).alpha(0.07) } else { Color::srgb(0xc88b26).alpha(0.06) },
            highlight: kit.c.text_accent.alpha(if kit.dark { 0.14 } else { 0.12 }),
            copper: if kit.dark { Color::srgb(0xb84e24) } else { Color::srgb(0xb04a1e) },
            raised: if kit.dark { kit.c.layer_02 } else { Color::WHITE },
            people: avatar_palette(),
            underline_links: false,
            reduced_motion: false,
        }
    }
}

/// Preview colours for `theme` in dark or light mode, for the theme selector in Preferences.
#[must_use]
pub fn swatch(theme: ThemeId, dark: bool) -> Swatch {
    let s = scheme(theme, dark);
    Swatch { sidebar: Color::srgb(s.sidebar), surface: Color::srgb(s.bg), accent: Color::srgb(s.accent), solid: Color::srgb(s.solid) }
}

/// Builds the [`Kit`] for `theme`, `dark` mode, `text_scale`, and link-underline preference.
#[must_use]
pub fn build(theme: ThemeId, dark: bool, text_scale: f32, underline_links: bool) -> Kit {
    let s = scheme(theme, dark);
    let seed = PaletteSeed { bg: Color::srgb(s.bg), fg: Color::srgb(s.fg), accent: Color::srgb(s.accent) };
    let mut k = Kit::from_palette(seed);
    let c = &mut k.c;
    // The sidebar and window sit a step behind the panel, so the conversation reads as the page.
    c.bg_deep = Color::srgb(s.sidebar);
    c.page = c.bg_deep;
    // The derived knob is the text colour, which is near black on a light theme's switch.
    [c.knob, c.knob_on] = [Color::WHITE; 2];
    if let Some(layers) = s.light_layers {
        // Keep light layers clean and subtly tinted rather than overly saturated beside white.
        [c.layer_01, c.layer_02, c.layer_03, c.layer_04] = layers.map(Color::srgb);
    }
    let pinned = if dark { Color::srgb(0xd9a24c).alpha(0.07) } else { Color::srgb(0xc88b26).alpha(0.06) };
    let pinned_bg = over(pinned, c.bg_base);
    let surfaces = [c.page, c.bg_base, c.layer_01, c.layer_02, pinned_bg];
    // Hold text inks to 4.5:1 across every main surface, elevated card surface, and pinned tint.
    c.text_base = legible_on_all(c.text_base, &surfaces, 4.5);
    c.text_muted = legible_on_all(c.text_muted, &surfaces, 4.5);
    // Composer mention pills, jump highlights, and active toolbar controls paint `text_accent` on
    // a 14% tint of itself over `bg_base` and `layer_01`. Iterating three times converges
    // `text_accent` so those tinted surfaces and pinned rows also clear 4.5:1.
    for _ in 0..3 {
        let tint = c.text_accent.alpha(0.14);
        let accent_surfaces = [c.page, c.bg_base, c.layer_01, c.layer_02, pinned_bg, over(tint, c.bg_base), over(tint, c.layer_01)];
        c.text_accent = legible_on_all(c.text_accent, &accent_surfaces, 4.5);
    }
    let highlight = c.text_accent.alpha(if dark { 0.14 } else { 0.12 });
    let highlight_bg = over(highlight, c.bg_base);
    c.text_base = legible_on_all(c.text_base, &[c.page, c.bg_base, c.layer_01, c.layer_02, pinned_bg, highlight_bg], 4.5);
    c.text_muted = legible_on_all(c.text_muted, &[c.page, c.bg_base, c.layer_01, c.layer_02, pinned_bg, highlight_bg], 4.5);
    c.danger.fg = legible_on_all(c.danger.fg, &[c.page, c.bg_base, c.layer_01], 4.5);
    // Focus rings need at least 3:1; matching `text_accent` guarantees 4.5:1 across every surface.
    c.border_focus = c.text_accent;
    // The derived ring is too faint to say where to type.
    let ring = Shadow { spread: 1.0, color: c.border_strong, ..Shadow::default() };
    k.elevation = k.elevation.clone().with_input(vec![ring]);

    let solid = Color::srgb(s.solid);
    let tokens = Tokens {
        present: if dark { Color::srgb(0x5fbf7f) } else { Color::srgb(0x23804a) },
        mention: k.c.text_accent.alpha(if dark { 0.10 } else { 0.08 }),
        pinned,
        highlight,
        copper: solid,
        raised: if dark { k.c.layer_02 } else { Color::WHITE },
        people: avatar_palette(),
        underline_links,
        reduced_motion: false,
    };
    k.set_ext(tokens);
    k.with_text_scale(text_scale)
}

/// Sets [`Tokens::reduced_motion`] on an existing [`Kit`] for the current frame.
pub fn set_reduced_motion(k: &mut Kit, reduced_motion: bool) {
    let mut updated = tokens(k);
    updated.reduced_motion = reduced_motion;
    k.set_ext(updated);
}

/// The default Copper kit at 100% text scale, for callers that only need light or dark.
#[must_use]
pub fn kit(dark: bool) -> Kit {
    build(ThemeId::Copper, dark, 1.0, false)
}

/// Rivet's own colours in this kit.
#[must_use]
pub fn tokens(k: &Kit) -> Tokens {
    *k.ext::<Tokens>()
}

/// Ink for something told apart by `hue` (in `OKLCH` degrees), such as a kind of file.
///
/// Every hue has the same lightness, so no kind stands out more than another. Draw it as an icon or
/// on a faint tint of itself, not as small text.
#[must_use]
pub fn hue_ink(k: &Kit, hue: f32) -> Color {
    if k.dark { oklch(0.76, 0.11, hue) } else { oklch(0.50, 0.13, hue) }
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
    //! Unit tests checking WCAG AA text contrast (4.5:1) and focus-ring contrast (3:1) across
    //! every theme in light and dark modes.

    use super::*;

    /// Computes the WCAG relative luminance contrast ratio between two colours.
    fn contrast(a: Color, b: Color) -> f32 {
        let (a, b) = (a.luminance(), b.luminance());
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// Checks that primary, muted, accent, and danger inks meet 4.5:1 contrast on main surfaces
    /// for every theme in both light and dark modes.
    #[test]
    fn text_meets_wcag_aa_on_every_surface_in_every_theme() {
        for theme in ThemeId::ALL {
            for dark in [true, false] {
                let k = build(theme, dark, 1.0, false);
                let t = tokens(&k);
                let pinned_bg = over(t.pinned, k.c.bg_base);
                let highlight_bg = over(t.highlight, k.c.bg_base);
                for (name, ink) in [("base", k.c.text_base), ("muted", k.c.text_muted), ("accent", k.c.text_accent)] {
                    for surface in [k.c.page, k.c.bg_base, k.c.layer_01, k.c.layer_02, pinned_bg, highlight_bg] {
                        let ratio = contrast(ink, surface);
                        assert!(ratio >= 4.5, "{theme:?} {name} text is {ratio:.2}:1 (dark: {dark})");
                    }
                }
                let tint = k.c.text_accent.alpha(0.14);
                for surface in [over(tint, k.c.bg_base), over(tint, k.c.layer_01)] {
                    let ratio = contrast(k.c.text_accent, surface);
                    assert!(ratio >= 4.5, "{theme:?} accent on tinted surface is {ratio:.2}:1 (dark: {dark})");
                }
                for surface in [k.c.page, k.c.bg_base, k.c.layer_01] {
                    let ratio = contrast(k.c.danger.fg, surface);
                    assert!(ratio >= 4.5, "{theme:?} danger text is {ratio:.2}:1 (dark: {dark})");
                }
            }
        }
    }

    /// Checks that focus rings meet 3:1 contrast against every surface in every theme and mode.
    #[test]
    fn focus_ring_meets_three_to_one_in_every_theme() {
        for theme in ThemeId::ALL {
            for dark in [true, false] {
                let k = build(theme, dark, 1.0, false);
                for surface in [k.c.page, k.c.bg_base, k.c.layer_01, k.c.layer_02] {
                    let ratio = contrast(k.c.border_focus, surface);
                    assert!(ratio >= 3.0, "{theme:?} focus ring is {ratio:.2}:1 (dark: {dark})");
                }
            }
        }
    }

    /// Checks that white text meets 4.5:1 contrast on each theme's solid accent and avatar colours.
    #[test]
    fn white_is_readable_on_solid_accent_and_faces_in_every_theme() {
        for theme in ThemeId::ALL {
            for dark in [true, false] {
                let t = tokens(&build(theme, dark, 1.0, false));
                for colour in t.people.into_iter().chain([t.copper]) {
                    let ratio = contrast(Color::WHITE, colour);
                    assert!(ratio >= 4.5, "{theme:?} white is {ratio:.2}:1 on {colour:?} (dark: {dark})");
                }
            }
        }
    }
}
