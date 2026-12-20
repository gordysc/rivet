//! Custom workspace emoji and aliases.
//!
//! Each workspace may define up to [`MAX_CUSTOM_EMOJI`] custom emoji, either backed by a processed
//! raster picture (served from `GET /emoji/{id}`) or as an alias pointing to a built-in emoji or
//! another custom emoji in the same workspace.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{ApiError, EmojiId, Empty, EventSeq, FileId, MemberId, markup, method};

/// Maximum custom emoji (pictures and aliases combined) one workspace can hold.
///
/// Kept small enough for `workspaces.boot` and `emoji.list` to return every emoji in one response.
pub const MAX_CUSTOM_EMOJI: usize = 5_000;

/// Longest short name a custom emoji can have, in bytes (matching [`markup::is_emoji_name`]).
pub const MAX_NAME: usize = 100;

/// Largest width or height of a stored custom emoji picture, in pixels.
pub const MAX_IMAGE_SIDE: u32 = 128;

/// Largest encoded size of a stored custom emoji picture, in bytes (256 KiB).
pub const MAX_IMAGE_BYTES: usize = 256 * 1024;

/// Maximum frames preserved when storing an animated GIF emoji.
///
/// GIFs with more frames, or whose re-encoded animation exceeds [`MAX_IMAGE_BYTES`], are stored as
/// their static first frame instead.
pub const MAX_GIF_FRAMES: usize = 64;

/// Maximum alias hops allowed when chaining or resolving custom emoji aliases.
pub const MAX_ALIAS_DEPTH: usize = 10;

/// Metadata for a processed custom emoji picture served at `GET /emoji/{id}`.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmojiImage {
    /// MIME type of the stored image (`image/png`, `image/jpeg`, or `image/gif`).
    pub media_type: String,
    /// Encoded size in bytes, at most [`MAX_IMAGE_BYTES`].
    pub size: i64,
    /// Image width in pixels, at most [`MAX_IMAGE_SIDE`].
    pub width: i32,
    /// Image height in pixels, at most [`MAX_IMAGE_SIDE`].
    pub height: i32,
    /// Whether the stored image keeps GIF animation.
    #[serde(default)]
    pub animated: bool,
}

/// What a custom emoji shows: either its own stored picture or an alias to another emoji.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EmojiSource {
    /// A processed raster image stored by the workspace and served at `GET /emoji/{id}`.
    Image(EmojiImage),
    /// An alias pointing to another emoji's short name (built-in or custom in this workspace).
    Alias {
        /// Target emoji short name, without colons.
        target: String,
    },
}

/// A custom emoji or alias defined in a workspace.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomEmoji {
    /// Its ID.
    pub id: EmojiId,
    /// Short name without colons: lowercase, valid per [`markup::is_emoji_name`], no skin tone.
    pub name: String,
    /// Picture metadata for an image emoji, or the target short name for an alias.
    pub source: EmojiSource,
    /// Who added this emoji.
    pub created_by: MemberId,
    /// When it was added.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
}

impl CustomEmoji {
    /// Returns the stored picture metadata when this emoji is backed by an image, or `None` for an
    /// alias.
    #[must_use]
    pub fn image(&self) -> Option<&EmojiImage> {
        match &self.source {
            EmojiSource::Image(image) => Some(image),
            EmojiSource::Alias { .. } => None,
        }
    }

    /// Returns the target short name when this emoji is an alias, or `None` for an image emoji.
    #[must_use]
    pub fn alias_target(&self) -> Option<&str> {
        match &self.source {
            EmojiSource::Image(_) => None,
            EmojiSource::Alias { target } => Some(target.as_str()),
        }
    }
}

/// Whether `name` is a built-in Unicode emoji short name (such as `tada` or `+1`).
#[must_use]
pub fn is_builtin_name(name: &str) -> bool {
    emojis::get_by_shortcode(name).is_some()
}

/// Checks that `input` is a valid emoji short name without colons or skin tones, returning it
/// trimmed.
///
/// Accepts lowercase ASCII letters, digits, `_`, `-`, `+`, and `'`, up to [`MAX_NAME`] bytes.
/// Rejects colons so skin-tone suffixes (such as `wave::skin-tone-3`) and broken `:name:` spans
/// cannot be registered. Never repeats the rejected input in the error message.
///
/// # Errors
///
/// Returns [`ApiError`] with [`ErrorCode::Invalid`](crate::ErrorCode::Invalid) when `input` is
/// empty, too long, contains uppercase letters, colons, or disallowed characters, or uses a
/// reserved `skin-tone-*` modifier name.
pub fn check_name(input: &str) -> Result<&str, ApiError> {
    let name = input.trim();
    if name.is_empty() || name.len() > MAX_NAME || name.contains(':') || name.starts_with("skin-tone-") || !markup::is_emoji_name(name) {
        return Err(ApiError::invalid(
            "Emoji names use lowercase letters, digits, _, -, + or ', up to 100 characters, with no colons or skin tones.",
        ));
    }
    Ok(name)
}

/// Checks that `input` is a valid custom emoji name and does not shadow a built-in emoji short
/// name.
///
/// # Errors
///
/// Returns [`ApiError`] with [`ErrorCode::Invalid`](crate::ErrorCode::Invalid) when `input` fails
/// [`check_name`], or [`ErrorCode::Conflict`](crate::ErrorCode::Conflict) when `input` matches a
/// built-in emoji short name.
pub fn check_custom_name(input: &str) -> Result<&str, ApiError> {
    let name = check_name(input)?;
    if is_builtin_name(name) {
        return Err(ApiError::conflict("That name belongs to a built-in emoji. Choose another name."));
    }
    Ok(name)
}

/// Lists every custom emoji and alias in the workspace, ordered by name.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct List {}
method!(List, "emoji.list", bot: MessagesRead => ListOutput);

/// All custom emoji in a workspace, paired with the event log position of the snapshot.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListOutput {
    /// Custom emoji and aliases in this workspace, ordered by [`CustomEmoji::name`].
    pub emoji: Vec<CustomEmoji>,
    /// The workspace event log position this snapshot reflects.
    pub seq: EventSeq,
}

/// Adds a custom emoji from a freshly uploaded image file.
///
/// The image must be PNG, GIF, JPEG, or WebP by content (never SVG), and is resized to at most
/// 128x128 pixels and 256 KB.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Add {
    /// Short name without colons. Must not shadow a built-in emoji or an existing custom emoji.
    pub name: String,
    /// ID of an unshared image uploaded by the caller through `POST /files`.
    pub file: FileId,
}
method!(Add, "emoji.add" => CustomEmoji);

/// Adds an alias pointing to a built-in emoji or an existing custom emoji in this workspace.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Alias {
    /// Short name for the new alias, without colons.
    pub name: String,
    /// Short name of the built-in or existing custom emoji it points to, without colons.
    pub target: String,
}
method!(Alias, "emoji.alias" => CustomEmoji);

/// Renames a custom emoji or alias, updating any aliases that point to it.
///
/// The member who added the emoji or any workspace admin may rename it. Guests cannot.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Rename {
    /// The custom emoji to rename.
    pub emoji: EmojiId,
    /// New short name without colons.
    pub name: String,
}
method!(Rename, "emoji.rename" => CustomEmoji);

/// Removes a custom emoji and any aliases that point to it.
///
/// The member who added the emoji or any workspace admin may remove it. Guests cannot.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Remove {
    /// The custom emoji to remove.
    pub emoji: EmojiId,
}
method!(Remove, "emoji.remove" => Empty);

/// Unit tests for custom emoji name validation, built-in shadowing checks, and JSON round-trips.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorCode;

    /// Valid custom names pass, while uppercase, colons, skin tones, spaces, and overlong names
    /// fail without echoing bad input.
    #[test]
    fn name_validation_accepts_valid_names_and_refuses_invalid_ones() {
        assert_eq!(check_name("  party_parrot  ").unwrap(), "party_parrot");
        assert_eq!(check_name("ship-it+1's").unwrap(), "ship-it+1's");
        assert_eq!(check_custom_name("party_parrot").unwrap(), "party_parrot");

        let invalid = [
            "",
            "   ",
            "PartyParrot",
            ":party_parrot:",
            "wave::skin-tone-3",
            "skin-tone-4",
            "with space",
            "bad/slash",
            "🎉",
            &"a".repeat(MAX_NAME + 1),
        ];
        for bad in invalid {
            let err = check_name(bad).unwrap_err();
            assert_eq!(err.code, ErrorCode::Invalid, "{bad:?} should be Invalid");
            if !bad.trim().is_empty() {
                assert!(!err.message.contains(bad.trim()), "error leaked input: {}", err.message);
            }
        }
    }

    /// Built-in Unicode emoji shortcodes are detected and rejected for custom emoji names.
    #[test]
    fn builtin_names_cannot_be_shadowed() {
        for builtin in ["tada", "+1", "rocket", "heart", "thumbsup"] {
            assert!(is_builtin_name(builtin), "{builtin} should be recognized as built-in");
            assert_eq!(check_name(builtin).unwrap(), builtin);
            assert_eq!(check_custom_name(builtin).unwrap_err().code, ErrorCode::Conflict);
        }
        assert!(!is_builtin_name("party_parrot"));
        assert!(!is_builtin_name("acme_logo"));
    }

    /// Both image and alias variants of [`CustomEmoji`] round-trip through JSON cleanly.
    #[test]
    fn custom_emoji_json_round_trip() {
        let now = Timestamp::from_second(1_700_000_000).unwrap();
        let img = CustomEmoji {
            id: EmojiId::new(),
            name: "party_parrot".into(),
            source: EmojiSource::Image(EmojiImage {
                media_type: "image/gif".into(),
                size: 12_345,
                width: 128,
                height: 128,
                animated: true,
            }),
            created_by: MemberId::new(),
            created_at: now,
        };
        let alias = CustomEmoji {
            id: EmojiId::new(),
            name: "parrot".into(),
            source: EmojiSource::Alias { target: "party_parrot".into() },
            created_by: MemberId::new(),
            created_at: now,
        };
        assert!(img.image().is_some());
        assert_eq!(img.alias_target(), None);
        assert_eq!(alias.image(), None);
        assert_eq!(alias.alias_target(), Some("party_parrot"));

        for item in [img, alias] {
            let json = serde_json::to_string(&item).unwrap();
            let decoded: CustomEmoji = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, item);
        }
    }
}
