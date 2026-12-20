//! Uploaded files, their previews, and listing or managing them.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{ApiError, ChannelId, Empty, EventSeq, FileId, MemberId, MessageId, method};

/// The longest name a file can have, in characters.
pub const MAX_NAME: usize = 255;

/// The most files one message can carry.
pub const MAX_PER_MESSAGE: usize = 10;

/// Default maximum size of one uploaded file, in bytes (1 GiB).
pub const DEFAULT_MAX_FILE_BYTES: u64 = 1024 * 1024 * 1024;

/// What sort of file something is, worked out from its bytes.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type), sqlx(type_name = "text", rename_all = "snake_case"))]
pub enum FileKind {
    /// A raster image that can be shown inline.
    Image,
    /// A video.
    Video,
    /// Sound.
    Audio,
    /// Plain text, markup or source code.
    Text,
    /// A PDF document.
    Pdf,
    /// Anything else, sent as a download.
    Other,
}

/// Something uploaded to a workspace, before or after it's shared in a message.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct File {
    /// Its ID.
    pub id: FileId,
    /// What the uploader called it.
    pub name: String,
    /// Its size, in bytes.
    pub size: i64,
    /// Its MIME type, sniffed from the bytes rather than believed from the client.
    pub media_type: String,
    /// What sort of file it is.
    pub kind: FileKind,
    /// An image's width after EXIF rotation, in pixels.
    pub width: Option<i32>,
    /// An image's height after EXIF rotation, in pixels.
    pub height: Option<i32>,
    /// Whether a smaller preview is ready at `/files/{id}/thumbnail`.
    pub has_thumbnail: bool,
    /// Who uploaded it.
    pub uploaded_by: MemberId,
    /// When it was uploaded.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
}

/// Cleans a file's display name: strips control characters and path separators, and checks its
/// length.
///
/// # Errors
///
/// When nothing usable is left, or the result is longer than [`MAX_NAME`] characters.
pub fn clean_name(input: &str) -> Result<String, ApiError> {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\r' | '\n' | '\t' => out.push(' '),
            c if c.is_control() => {}
            '/' | '\\' => out.push('_'),
            c => out.push(c),
        }
    }
    let name = out.trim();
    if name.is_empty() {
        return Err(ApiError::invalid("Give the file a name."));
    }
    if name.chars().count() > MAX_NAME {
        return Err(ApiError::invalid(format!("File names can be up to {MAX_NAME} characters.")));
    }
    Ok(name.to_owned())
}

/// Files shared in channels the caller may read, newest first.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct List {
    /// Only files shared in this channel.
    #[serde(default)]
    pub channel: Option<ChannelId>,
    /// Only files uploaded by this member.
    #[serde(default)]
    pub from: Option<MemberId>,
    /// Only files of this kind.
    #[serde(default)]
    pub kind: Option<FileKind>,
    /// Only files whose display name contains this text (case-insensitive).
    #[serde(default)]
    pub query: Option<String>,
    /// Where the last page stopped.
    #[serde(default)]
    pub after: Option<FileId>,
}
method!(List, "files.list", bot: FilesRead => ListOutput);

/// Where a listed file was shared, so clients can show its channel and jump to its message.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileShare {
    /// The file's ID.
    pub file: FileId,
    /// The channel where the file is readable.
    pub channel: ChannelId,
    /// The message that carries or forwards the file.
    pub message: MessageId,
    /// The thread root message when shared in a thread reply, or `None` for a channel message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<MessageId>,
    /// Workspace event sequence of [`message`](Self::message), for jumping to older history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<EventSeq>,
}

/// A page of files.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListOutput {
    /// Shared files, newest first.
    pub files: Vec<File>,
    /// Ask with this as [`List::after`] for more. `None` at the end.
    pub next: Option<FileId>,
    /// Where each file in [`files`](Self::files) was shared, when known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shares: Vec<FileShare>,
}

/// Deletes a file: the uploader's own, or anyone's for an admin.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Delete {
    /// The file to delete.
    pub file: FileId,
}
method!(Delete, "files.delete", bot: FilesWrite => Empty);

/// Gives a file a new name: the uploader's own, or anyone's for an admin.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Rename {
    /// The file to rename.
    pub file: FileId,
    /// What to call it instead.
    pub name: String,
}
method!(Rename, "files.rename", bot: FilesWrite => File);

/// Unit tests for filename sanitisation.
#[cfg(test)]
mod tests {
    use super::*;

    /// Control characters and slashes are cleaned while quotes and emoji stay intact.
    #[test]
    fn names_strip_controls_and_slashes_but_keep_quotes_and_emoji() {
        assert_eq!(clean_name("  report \"q1\"\r\n🎉.pdf ").unwrap(), "report \"q1\"  🎉.pdf");
        assert_eq!(clean_name("../dir/pic.png").unwrap(), ".._dir_pic.png");
        assert!(clean_name(" \r\n\0 ").is_err());
        assert!(clean_name(&"a".repeat(MAX_NAME + 1)).is_err());
    }
}
