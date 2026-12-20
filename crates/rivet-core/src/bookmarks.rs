//! Links pinned to the top of a channel.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{ApiError, BookmarkId, ChannelId, Empty, EventSeq, MemberId, method};

/// The most bookmarks one channel can hold.
pub const MAX_BOOKMARKS: usize = 100;
/// The longest title a bookmark can have, in characters.
pub const MAX_TITLE: usize = 200;
/// The longest URL a bookmark can have, in characters.
pub const MAX_URL: usize = 2000;
/// The longest emoji short name a bookmark can have, in bytes.
pub const MAX_EMOJI: usize = 100;

/// A link shown at the top of a channel.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmark {
    /// Its ID.
    pub id: BookmarkId,
    /// The channel it belongs to.
    pub channel: ChannelId,
    /// The label shown for the link.
    pub title: String,
    /// Where the link points. Always uses `http` or `https`.
    pub url: String,
    /// Optional emoji short name shown beside the title, without colons.
    pub emoji: Option<String>,
    /// Zero-based position in the channel's bookmark bar.
    pub position: u32,
    /// Who added it.
    pub created_by: MemberId,
    /// When it was added.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// When it was last changed.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub updated_at: Timestamp,
}

/// Checks a bookmark's title and returns it trimmed.
///
/// # Errors
///
/// Returns [`ApiError`] when the title is empty, too long, or holds control characters.
pub fn check_title(input: &str) -> Result<&str, ApiError> {
    let title = input.trim();
    if title.is_empty() {
        return Err(ApiError::invalid("Give the bookmark a title."));
    }
    if title.chars().count() > MAX_TITLE {
        return Err(ApiError::invalid(format!("Bookmark titles can be up to {MAX_TITLE} characters.")));
    }
    if title.chars().any(char::is_control) {
        return Err(ApiError::invalid("Bookmark titles must stay on one line."));
    }
    Ok(title)
}

/// Checks a bookmark's URL and returns it trimmed.
///
/// Only `http` and `https` links with a host are accepted. Never repeats the link in errors.
///
/// # Errors
///
/// Returns [`ApiError`] when the link is empty, too long, malformed, or uses another scheme.
pub fn check_url(input: &str) -> Result<&str, ApiError> {
    let link = input.trim();
    if link.is_empty() {
        return Err(ApiError::invalid("Enter a web link."));
    }
    if link.chars().count() > MAX_URL {
        return Err(ApiError::invalid(format!("Bookmark links can be up to {MAX_URL} characters.")));
    }
    // `url::Url::parse` strips ASCII tabs and newlines per WHATWG, so reject control chars first.
    if link.chars().any(char::is_control) {
        return Err(ApiError::invalid("That isn't a valid web link."));
    }
    let parsed = Url::parse(link).map_err(|_| ApiError::invalid("That isn't a valid web link."))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ApiError::invalid("Bookmark links must start with http:// or https://."));
    }
    // WHATWG parsing normalises `http:host`, `http:/host`, `http:///host` and backslashes;
    // require a literal `http://` or `https://` followed directly by the authority.
    let Some((scheme, rest)) = link.split_once("://") else {
        return Err(ApiError::invalid("Bookmark links must start with http:// or https://."));
    };
    if !scheme.eq_ignore_ascii_case(parsed.scheme()) {
        return Err(ApiError::invalid("Bookmark links must start with http:// or https://."));
    }
    if rest.starts_with(['/', '\\']) || parsed.host_str().is_none_or(str::is_empty) {
        return Err(ApiError::invalid("That isn't a valid web link."));
    }
    Ok(link)
}

/// Checks an optional emoji short name for a bookmark.
///
/// Empty or whitespace-only input returns `Ok(None)`, which clears the emoji on an update.
///
/// # Errors
///
/// Returns [`ApiError`] when the name is too long or holds disallowed characters.
pub fn check_emoji(input: &str) -> Result<Option<&str>, ApiError> {
    let emoji = input.trim();
    if emoji.is_empty() {
        return Ok(None);
    }
    let named = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-+':".contains(c);
    if emoji.len() > MAX_EMOJI || !emoji.chars().all(named) {
        return Err(ApiError::invalid("That isn't an emoji's name."));
    }
    Ok(Some(emoji))
}

/// Adds a bookmark to the end of a channel's bookmark bar.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Add {
    /// The channel to add the bookmark to.
    pub channel: ChannelId,
    /// The label shown for the link, up to [`MAX_TITLE`] characters.
    pub title: String,
    /// An `http` or `https` link, up to [`MAX_URL`] characters.
    pub url: String,
    /// Optional emoji short name without colons.
    #[serde(default)]
    pub emoji: Option<String>,
}
method!(Add, "bookmarks.add" => Bookmark);

/// Changes a bookmark's title, link or emoji. `None` leaves a field alone.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Update {
    /// The bookmark to change.
    pub bookmark: BookmarkId,
    /// A new title, up to [`MAX_TITLE`] characters.
    #[serde(default)]
    pub title: Option<String>,
    /// A new `http` or `https` link, up to [`MAX_URL`] characters.
    #[serde(default)]
    pub url: Option<String>,
    /// A new emoji short name. Empty clears it.
    #[serde(default)]
    pub emoji: Option<String>,
}
method!(Update, "bookmarks.update" => Bookmark);

/// Moves a bookmark to a new zero-based position in its channel.
///
/// Positions past the end are clamped to the last slot.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Move {
    /// The bookmark to move.
    pub bookmark: BookmarkId,
    /// The new zero-based position in the channel's bookmark bar.
    pub position: u32,
}
method!(Move, "bookmarks.move" => ListOutput);

/// Removes a bookmark from its channel.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Remove {
    /// The bookmark to remove.
    pub bookmark: BookmarkId,
}
method!(Remove, "bookmarks.remove" => Empty);

/// Lists a channel's bookmarks in display order.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct List {
    /// The channel to list bookmarks for.
    pub channel: ChannelId,
}
method!(List, "bookmarks.list", bot: ChannelsRead => ListOutput);

/// A channel's bookmarks in display order.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListOutput {
    /// Bookmarks ordered by [`Bookmark::position`].
    pub bookmarks: Vec<Bookmark>,
    /// The workspace event log position this snapshot reflects.
    pub seq: EventSeq,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_validation_accepts_http_and_https_and_never_echoes_bad_input() {
        assert_eq!(check_url("  https://example.com/docs?q=1#top  ").unwrap(), "https://example.com/docs?q=1#top");
        assert_eq!(check_url("http://localhost:8080/status").unwrap(), "http://localhost:8080/status");
        assert_eq!(
            check_url("HTTPS://example.com/path?next=https://other.example").unwrap(),
            "HTTPS://example.com/path?next=https://other.example"
        );

        let bad_cases = [
            "",
            "   ",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "ftp://example.com/file",
            "data:text/html,hi",
            "https://",
            "http:///no-host",
            "https:///no-host",
            "http://\\no-host",
            "http:/single-slash",
            "http:no-slashes",
            "http:example.com/?x=://",
            "https://example.com/secret\npath",
            "not a url",
            &format!("https://example.com/{}", "a".repeat(MAX_URL)),
        ];
        for bad in bad_cases {
            let err = check_url(bad).unwrap_err();
            if !bad.trim().is_empty() {
                assert!(!err.message.contains(bad.trim()), "error leaked URL: {}", err.message);
            }
        }
    }

    #[test]
    fn title_and_emoji_validation_refuse_bad_values_without_echoing_them() {
        assert_eq!(check_title("  Runbook  ").unwrap(), "Runbook");
        assert_eq!(check_emoji("  book  ").unwrap(), Some("book"));
        assert_eq!(check_emoji("   ").unwrap(), None);

        for bad in ["", "   ", "line1\nline2", &"x".repeat(MAX_TITLE + 1)] {
            let err = check_title(bad).unwrap_err();
            if !bad.trim().is_empty() {
                assert!(!err.message.contains(bad.trim()), "error leaked title: {}", err.message);
            }
        }
        for bad in ["<script>", "UPPER", "with space", &"a".repeat(MAX_EMOJI + 1)] {
            assert!(check_emoji(bad).is_err(), "{bad:?} should be refused");
        }
    }
}
