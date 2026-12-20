//! Preferences kept on this computer: appearance, themes, message layout, and accessibility.
//!
//! Preferences apply across every workspace on the machine and are stored separately from account
//! session state. Missing, older, newer, or damaged files fall back to [`Preferences::default`] so
//! startup never fails.

use std::collections::BTreeMap;

use rune::ColorScheme;
use serde::{Deserialize, Serialize};

use crate::models::Choice;
use crate::providers::Provider;
use crate::updater::UpdateChannel;

/// The current format version of [`Preferences`].
pub const VERSION: u32 = 1;

/// Supported text-size percentages, from 85% to 150%.
pub const TEXT_STEPS: &[u16] = &[85, 90, 100, 110, 120, 130, 140, 150];

/// The default text-size percentage.
pub const DEFAULT_TEXT_SIZE: u16 = 100;

/// Light, dark, or following the operating system's appearance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Appearance {
    /// Follows the operating system while the app runs.
    #[default]
    System,
    /// Always uses light surfaces.
    Light,
    /// Always uses dark surfaces.
    Dark,
}

impl Appearance {
    /// Every appearance choice in display order.
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    /// Short UI label for this appearance choice.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }

    /// Position in [`Self::ALL`], for segmented controls.
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::System => 0,
            Self::Light => 1,
            Self::Dark => 2,
        }
    }

    /// Looks up an appearance from its [`Self::ALL`] index, defaulting to [`Self::System`].
    #[must_use]
    pub const fn from_index(index: usize) -> Self {
        match index {
            1 => Self::Light,
            2 => Self::Dark,
            _ => Self::System,
        }
    }

    /// Resolves whether the app should draw dark surfaces given the OS `system_dark` state.
    #[must_use]
    pub const fn is_dark(self, system_dark: bool) -> bool {
        match self {
            Self::System => system_dark,
            Self::Light => false,
            Self::Dark => true,
        }
    }

    /// Maps this appearance preference to Rune's window chrome [`ColorScheme`].
    #[must_use]
    pub const fn color_scheme(self) -> ColorScheme {
        match self {
            Self::System => ColorScheme::System,
            Self::Light => ColorScheme::Light,
            Self::Dark => ColorScheme::Dark,
        }
    }
}

/// Colour theme for the sidebar and accent controls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeId {
    /// Warm graphite and paper with a copper accent.
    #[default]
    Copper,
    /// Cool slate surfaces with a cobalt accent.
    Slate,
    /// Deep spruce surfaces with an emerald accent.
    Forest,
    /// Muted plum surfaces with a violet accent.
    Aubergine,
    /// Deep marine surfaces with a teal accent.
    Ocean,
    /// Warm espresso and parchment with an ochre accent.
    Ochre,
    /// Warm berry-slate surfaces with a rose accent.
    Rose,
}

impl ThemeId {
    /// Every built-in theme in display order.
    pub const ALL: [Self; 7] = [Self::Copper, Self::Slate, Self::Forest, Self::Aubergine, Self::Ocean, Self::Ochre, Self::Rose];

    /// Short UI name for this theme.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Copper => "Copper",
            Self::Slate => "Slate",
            Self::Forest => "Forest",
            Self::Aubergine => "Aubergine",
            Self::Ocean => "Ocean",
            Self::Ochre => "Ochre",
            Self::Rose => "Rose",
        }
    }

    /// Stable element-key slug for this theme.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Copper => "copper",
            Self::Slate => "slate",
            Self::Forest => "forest",
            Self::Aubergine => "aubergine",
            Self::Ocean => "ocean",
            Self::Ochre => "ochre",
            Self::Rose => "rose",
        }
    }
}

/// Vertical spacing and avatar visibility in message lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Density {
    /// Shows avatars and generous spacing between messages.
    #[default]
    Comfortable,
    /// Hides avatars and tightens spacing so more messages fit on screen.
    Compact,
}

impl Density {
    /// Every density choice in display order.
    pub const ALL: [Self; 2] = [Self::Comfortable, Self::Compact];

    /// Short UI label for this density choice.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Comfortable => "Comfortable",
            Self::Compact => "Compact",
        }
    }

    /// Position in [`Self::ALL`], for segmented controls.
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Comfortable => 0,
            Self::Compact => 1,
        }
    }

    /// Looks up a density from its [`Self::ALL`] index, defaulting to [`Self::Comfortable`].
    #[must_use]
    pub const fn from_index(index: usize) -> Self {
        match index {
            1 => Self::Compact,
            _ => Self::Comfortable,
        }
    }
}

/// Which section of the Preferences dialog is active.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Section {
    /// Colour mode, theme, and message layout.
    #[default]
    Appearance,
    /// Desktop notifications, keywords, sound, and Do Not Disturb.
    Notifications,
    /// Text size, reduced motion, and underlined links.
    Accessibility,
    /// Complete table of keyboard shortcuts.
    Shortcuts,
    /// Who refines drafts, and what that needs.
    Writing,
    /// Read access for local programs.
    Agents,
    /// Start at login, app version, and signed updates.
    General,
}

impl Section {
    /// Every section in navigation order.
    pub const ALL: [Self; 7] =
        [Self::Appearance, Self::Notifications, Self::Accessibility, Self::Shortcuts, Self::Writing, Self::Agents, Self::General];

    /// Plain label shown in the Preferences sidebar and tabs.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::Notifications => "Notifications",
            Self::Accessibility => "Accessibility",
            Self::Shortcuts => "Keyboard shortcuts",
            Self::Writing => "Writing help",
            Self::Agents => "Agents",
            Self::General => "General",
        }
    }

    /// Stable element-key slug for this section.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Appearance => "appearance",
            Self::Notifications => "notifications",
            Self::Accessibility => "accessibility",
            Self::Shortcuts => "shortcuts",
            Self::Writing => "writing",
            Self::Agents => "agents",
            Self::General => "general",
        }
    }
}

/// Preferred skin tone for emoji that support skin-tone modifiers.
///
/// Stored in local [`Preferences`] and applied across the emoji picker and suggestions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum EmojiSkinTone {
    /// Default yellow skin tone (no modifier suffix).
    #[default]
    Default,
    /// Light skin tone (`::skin-tone-2`).
    Light,
    /// Medium-light skin tone (`::skin-tone-3`).
    MediumLight,
    /// Medium skin tone (`::skin-tone-4`).
    Medium,
    /// Medium-dark skin tone (`::skin-tone-5`).
    MediumDark,
    /// Dark skin tone (`::skin-tone-6`).
    Dark,
}

impl EmojiSkinTone {
    /// Every skin-tone choice in Fitzpatrick scale order.
    pub const ALL: [Self; 6] = [Self::Default, Self::Light, Self::MediumLight, Self::Medium, Self::MediumDark, Self::Dark];

    /// Plain accessible label for this skin tone.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Default => "Default skin tone",
            Self::Light => "Light skin tone",
            Self::MediumLight => "Medium-light skin tone",
            Self::Medium => "Medium skin tone",
            Self::MediumDark => "Medium-dark skin tone",
            Self::Dark => "Dark skin tone",
        }
    }

    /// Stable element-key slug for this skin tone.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Light => "light",
            Self::MediumLight => "medium-light",
            Self::Medium => "medium",
            Self::MediumDark => "medium-dark",
            Self::Dark => "dark",
        }
    }

    /// Sample waving-hand glyph illustrating this skin tone.
    #[must_use]
    pub const fn sample(self) -> &'static str {
        match self {
            Self::Default => "👋",
            Self::Light => "👋🏻",
            Self::MediumLight => "👋🏼",
            Self::Medium => "👋🏽",
            Self::MediumDark => "👋🏾",
            Self::Dark => "👋🏿",
        }
    }

    /// Slack-style skin-tone suffix appended to shortcodes that support skin tones, or `None` for
    /// [`Self::Default`].
    #[must_use]
    pub const fn suffix(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            Self::Light => Some("::skin-tone-2"),
            Self::MediumLight => Some("::skin-tone-3"),
            Self::Medium => Some("::skin-tone-4"),
            Self::MediumDark => Some("::skin-tone-5"),
            Self::Dark => Some("::skin-tone-6"),
        }
    }

    /// Matching [`emojis::SkinTone`] variant for looking up the toned Unicode glyph.
    #[must_use]
    pub const fn as_unicode_tone(self) -> emojis::SkinTone {
        match self {
            Self::Default => emojis::SkinTone::Default,
            Self::Light => emojis::SkinTone::Light,
            Self::MediumLight => emojis::SkinTone::MediumLight,
            Self::Medium => emojis::SkinTone::Medium,
            Self::MediumDark => emojis::SkinTone::MediumDark,
            Self::Dark => emojis::SkinTone::Dark,
        }
    }

    /// Formats `shortcode` with this skin tone's suffix when `emoji` supports skin tones.
    #[must_use]
    pub fn format_shortcode(self, shortcode: &str, emoji: &emojis::Emoji) -> String {
        if let Some(suffix) = self.suffix()
            && emoji.with_skin_tone(self.as_unicode_tone()).is_some()
        {
            format!("{shortcode}{suffix}")
        } else {
            shortcode.to_owned()
        }
    }

    /// Returns `emoji` toned with this skin tone, or the default glyph if unsupported.
    #[must_use]
    pub fn glyph_for(self, emoji: &'static emojis::Emoji) -> &'static str {
        emoji.with_skin_tone(self.as_unicode_tone()).unwrap_or(emoji).as_str()
    }
}

/// Local preferences saved on this computer.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Preferences {
    /// Format version. Currently [`VERSION`].
    #[serde(default = "current_version")]
    pub version: u32,
    /// Light, dark, or following the operating system.
    #[serde(default)]
    pub appearance: Appearance,
    /// Accent and sidebar colour theme.
    #[serde(default)]
    pub theme: ThemeId,
    /// Message list layout density.
    #[serde(default)]
    pub density: Density,
    /// Text size percentage, snapped to [`TEXT_STEPS`].
    #[serde(default = "default_text_size")]
    pub text_size: u16,
    /// Override for reduced motion. `None` follows the operating system.
    #[serde(default)]
    pub reduced_motion: Option<bool>,
    /// Always underline links in messages instead of relying on colour alone.
    #[serde(default)]
    pub underline_links: bool,
    /// The AI provider that refines drafts. `None` is off, so nothing goes to a provider until the
    /// person chooses one.
    #[serde(default)]
    pub refine_with: Option<Provider>,
    /// The model and effort for each provider that the person changed, also for those that
    /// `refine_with` doesn't name. Read them with [`Self::choice`].
    #[serde(default)]
    pub refine_choices: BTreeMap<Provider, Choice>,
    /// Show link preview cards and same-workspace message expansions below messages.
    #[serde(default = "default_true")]
    pub show_link_previews: bool,
    /// Show images inside external link preview cards when previews are enabled.
    #[serde(default = "default_true")]
    pub show_link_preview_images: bool,
    /// Allows other programs under this OS account to read through MCP.
    #[serde(default)]
    pub mcp: bool,
    /// Preferred skin tone for emoji in the picker and suggestions.
    #[serde(default)]
    pub emoji_skin_tone: EmojiSkinTone,
    /// Check for signed updates automatically when this build has update settings configured.
    #[serde(default = "default_true")]
    pub auto_updates: bool,
    /// Release track checked for signed updates (`Stable` or `Beta`).
    #[serde(default)]
    pub update_channel: UpdateChannel,
    /// The height in points that the person gave the message box's writing area. `None` lets it
    /// grow with the text. The window limits what is drawn, so a saved height can be larger.
    #[serde(default)]
    pub composer_height: Option<u16>,
}

/// Returns [`VERSION`] for serde default initialization.
const fn current_version() -> u32 {
    VERSION
}

/// Returns [`DEFAULT_TEXT_SIZE`] for serde default initialization.
const fn default_text_size() -> u16 {
    DEFAULT_TEXT_SIZE
}

/// Returns `true` for serde default initialization of opt-out boolean preferences.
const fn default_true() -> bool {
    true
}

impl Default for Preferences {
    fn default() -> Self {
        Self::new()
    }
}

impl Preferences {
    /// Default preferences at [`VERSION`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            version: VERSION,
            appearance: Appearance::System,
            theme: ThemeId::Copper,
            density: Density::Comfortable,
            text_size: DEFAULT_TEXT_SIZE,
            reduced_motion: None,
            underline_links: false,
            refine_with: None,
            refine_choices: BTreeMap::new(),
            show_link_previews: true,
            show_link_preview_images: true,
            mcp: false,
            emoji_skin_tone: EmojiSkinTone::Default,
            auto_updates: true,
            update_channel: UpdateChannel::Stable,
            composer_height: None,
        }
    }

    /// Decodes saved JSON bytes, returning `None` for older, newer, or damaged input.
    ///
    /// The caller chooses what to use then; `saved::load_preferences` uses [`Self::default`].
    /// Missing optional fields inside a current-version JSON object keep their defaults.
    #[must_use]
    pub fn from_json(bytes: &[u8]) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        let version = value.get("version")?.as_u64()?;
        // Refuse older or newer schema versions so mismatched files fall back cleanly to defaults.
        if version != u64::from(VERSION) {
            return None;
        }
        let mut prefs: Self = serde_json::from_value(value).ok()?;
        prefs.version = VERSION;
        prefs.text_size = snap_text_size(prefs.text_size);
        Some(prefs)
    }

    /// The model and effort that refine drafts with `provider`.
    #[must_use]
    pub fn choice(&self, provider: Provider) -> Choice {
        self.refine_choices.get(&provider).cloned().unwrap_or_else(|| provider.first_choice())
    }

    /// Whether the app should draw dark surfaces given the OS `system_dark` state.
    #[must_use]
    pub const fn is_dark(&self, system_dark: bool) -> bool {
        self.appearance.is_dark(system_dark)
    }

    /// Effective reduced-motion flag, falling back to `system_reduced_motion` when unset.
    #[must_use]
    pub const fn is_reduced_motion(&self, system_reduced_motion: bool) -> bool {
        match self.reduced_motion {
            Some(on) => on,
            None => system_reduced_motion,
        }
    }

    /// Text scale multiplier derived from [`Self::text_size`] (`0.85` to `1.50`).
    #[must_use]
    pub fn scale(&self) -> f32 {
        f32::from(snap_text_size(self.text_size)) / 100.0
    }

    /// Moves [`Self::text_size`] up one step in [`TEXT_STEPS`]. Returns `true` if it changed.
    pub fn step_text_up(&mut self) -> bool {
        let current = snap_text_size(self.text_size);
        if let Some(&next) = TEXT_STEPS.iter().find(|&&step| step > current) {
            self.text_size = next;
            return true;
        }
        false
    }

    /// Moves [`Self::text_size`] down one step in [`TEXT_STEPS`]. Returns `true` if it changed.
    pub fn step_text_down(&mut self) -> bool {
        let current = snap_text_size(self.text_size);
        if let Some(&prev) = TEXT_STEPS.iter().rev().find(|&&step| step < current) {
            self.text_size = prev;
            return true;
        }
        false
    }

    /// Resets [`Self::text_size`] to [`DEFAULT_TEXT_SIZE`]. Returns `true` if it changed.
    pub fn reset_text_size(&mut self) -> bool {
        if self.text_size == DEFAULT_TEXT_SIZE {
            return false;
        }
        self.text_size = DEFAULT_TEXT_SIZE;
        true
    }

    /// Whether [`Self::text_size`] can increase further.
    #[must_use]
    pub fn can_step_up(&self) -> bool {
        TEXT_STEPS.last().is_some_and(|&max| snap_text_size(self.text_size) < max)
    }

    /// Whether [`Self::text_size`] can decrease further.
    #[must_use]
    pub fn can_step_down(&self) -> bool {
        TEXT_STEPS.first().is_some_and(|&min| snap_text_size(self.text_size) > min)
    }
}

/// Snaps any percentage to the closest value in [`TEXT_STEPS`], defaulting to `100` for zero.
#[must_use]
pub fn snap_text_size(percent: u16) -> u16 {
    if percent == 0 {
        return DEFAULT_TEXT_SIZE;
    }
    TEXT_STEPS.iter().copied().min_by_key(|&step| step.abs_diff(percent)).unwrap_or(DEFAULT_TEXT_SIZE)
}

#[cfg(test)]
mod tests {
    //! Unit tests for preference stepping, snapping, and resilient JSON decoding.

    use super::*;
    use crate::models::Effort;

    /// Checks that a full preferences struct survives JSON serialization unchanged.
    #[test]
    fn preferences_round_trip_as_json() {
        let prefs = Preferences {
            version: VERSION,
            appearance: Appearance::Dark,
            theme: ThemeId::Aubergine,
            density: Density::Compact,
            text_size: 130,
            reduced_motion: Some(true),
            underline_links: true,
            refine_with: Some(Provider::Antigravity),
            refine_choices: BTreeMap::from([
                (Provider::Codex, Choice { model: Some("gpt-a".into()), effort: Some(Effort::XHigh) }),
                (Provider::Antigravity, Choice { model: Some("planner".into()), effort: None }),
            ]),
            show_link_previews: false,
            show_link_preview_images: false,
            mcp: true,
            emoji_skin_tone: EmojiSkinTone::Medium,
            auto_updates: false,
            update_channel: UpdateChannel::Beta,
            composer_height: Some(180),
        };
        let bytes = serde_json::to_vec(&prefs).unwrap();
        assert_eq!(Preferences::from_json(&bytes), Some(prefs));
    }

    /// Checks that older, newer, missing-version, and damaged JSON payloads return `None`.
    #[test]
    fn older_newer_and_damaged_files_fall_back() {
        assert_eq!(Preferences::from_json(b"{ not json"), None);
        assert_eq!(Preferences::from_json(b"{}"), None);
        assert_eq!(Preferences::from_json(br#"{"version": 0, "appearance": "dark"}"#), None);
        assert_eq!(Preferences::from_json(br#"{"version": 99, "appearance": "dark"}"#), None);
        assert_eq!(Preferences::from_json(br#"{"version": 1, "theme": "unknown-theme"}"#), None);
        assert_eq!(Preferences::from_json(br#"{"version": 1, "text_size": "big"}"#), None);
    }

    /// Checks that a current-version file with omitted fields keeps valid fields and defaults the rest.
    #[test]
    fn partial_current_version_uses_defaults_for_missing_fields() {
        let decoded = Preferences::from_json(br#"{"version": 1, "theme": "forest", "text_size": 127}"#).unwrap();
        assert_eq!(decoded.theme, ThemeId::Forest);
        assert_eq!(decoded.appearance, Appearance::System);
        assert_eq!(decoded.density, Density::Comfortable);
        assert_eq!(decoded.text_size, 130);
        assert_eq!(decoded.reduced_motion, None);
        assert!(!decoded.underline_links);
        assert!(!decoded.mcp);
        assert_eq!(decoded.composer_height, None);
    }

    /// Checks that a file from before models could be chosen keeps its provider and what it used.
    #[test]
    fn a_file_without_models_keeps_its_provider() {
        let decoded = Preferences::from_json(br#"{"version": 1, "refine_with": "claude"}"#).unwrap();
        assert_eq!(decoded.refine_with, Some(Provider::Claude));
        assert_eq!(decoded.choice(Provider::Claude).effort, Some(Effort::Low));
        assert_eq!(decoded.choice(Provider::Codex), Choice::default());
    }

    /// Checks stepping up, stepping down, clamping at both bounds, and resetting to 100%.
    #[test]
    fn text_size_steps_between_bounds_and_resets() {
        let mut prefs = Preferences::new();
        assert_eq!(prefs.text_size, 100);
        assert!(prefs.step_text_up());
        assert_eq!(prefs.text_size, 110);
        while prefs.step_text_up() {}
        assert_eq!(prefs.text_size, 150);
        assert!(!prefs.can_step_up());
        assert!(!prefs.step_text_up());

        assert!(prefs.reset_text_size());
        assert_eq!(prefs.text_size, 100);
        assert!(!prefs.reset_text_size());

        while prefs.step_text_down() {}
        assert_eq!(prefs.text_size, 85);
        assert!(!prefs.can_step_down());
        assert!(!prefs.step_text_down());
    }

    /// Checks that reduced motion follows the OS until explicitly overridden.
    #[test]
    fn reduced_motion_follows_system_until_overridden() {
        let mut prefs = Preferences::new();
        assert!(!prefs.is_reduced_motion(false));
        assert!(prefs.is_reduced_motion(true));

        prefs.reduced_motion = Some(false);
        assert!(!prefs.is_reduced_motion(true));

        prefs.reduced_motion = Some(true);
        assert!(prefs.is_reduced_motion(false));
    }
}
