//! Streaming file downloads from `/files/{id}` with progress, cancellation, safe naming, and
//! non-overwriting atomic placement.
//!
//! Downloads stream directly into a sibling temporary `.part` file so an interrupted or cancelled
//! transfer never leaves a half-written target behind. Before placement, file names are cleaned of
//! path traversal, control characters, bidirectional overrides, and platform-reserved device names,
//! and existing files are never overwritten.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::Dir;
use rivet_core::method::WORKSPACE_HEADER;
use rivet_core::{ApiError, ErrorCode, FileId};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::api::{Api, read_bounded, transport_error};

/// Capacity of the event channel carrying download progress and completion snapshots.
const EVENT_BUFFER: usize = 32;
/// Minimum byte delta between progress reports so rapid chunks do not flood the UI.
const PROGRESS_STEP_BYTES: u64 = 32 * 1024;
/// Largest error body read from a failed download response (64 KiB).
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
/// Maximum sanitized file name length in UTF-8 bytes, leaving room under the 255-byte filesystem
/// component limit for collision suffixes such as ` (12)` or ` (10000)`.
pub const MAX_SAFE_NAME_BYTES: usize = 200;
/// Maximum UTF-8 byte length kept for a file extension before treating the whole token as a stem.
const MAX_EXTENSION_BYTES: usize = 32;
/// Maximum numbered collision suffixes (`name (1).ext`, …) tried before falling back to a UUID.
const MAX_COLLISION_TRIES: usize = 10_000;

/// Windows reserved device names that must never be used as a file stem on any platform.
const WINDOWS_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4",
    "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Progress snapshot for a running file download.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DownloadProgress {
    /// Bytes written to the temporary file so far.
    pub received: u64,
    /// Total expected bytes from the response or file metadata, if known.
    pub total: Option<u64>,
}

/// One update emitted by [`download`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadEvent {
    /// Download progress changed.
    Progress(DownloadProgress),
    /// The download finished with the saved local path, or failed with an [`ApiError`].
    Finished(Result<PathBuf, ApiError>),
}

/// Controls a running file download. Dropping it cancels the download and cleans up its temporary
/// `.part` file.
#[derive(Debug)]
pub struct DownloadHandle {
    /// Background task driving the HTTP stream and disk write; aborted on cancel or drop.
    task: JoinHandle<()>,
}

impl DownloadHandle {
    /// Stops the download immediately and deletes any partial temporary file.
    pub fn cancel(self) {
        // Dropping `self` runs `Drop`, aborting the task so its `TempGuard` removes the `.part` file.
        drop(self);
    }
}

impl Drop for DownloadHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The desktop chooses the destination policy before it starts a transfer.
pub enum Destination {
    /// Normal desktop downloads may create a folder and choose a numbered name on collision.
    Folder(PathBuf),
    /// Agent downloads require an existing absolute folder without symbolic links.
    Confined(PathBuf),
}

impl From<PathBuf> for Destination {
    fn from(path: PathBuf) -> Self {
        Self::Folder(path)
    }
}

impl Destination {
    /// The folder for display. Confined writes use the directory handle instead.
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::Folder(path) | Self::Confined(path) => path,
        }
    }
}

/// Opens each component relative to its parent. Never reopen this path to write or clean up.
pub(crate) fn open_folder(path: &Path) -> io::Result<Dir> {
    use std::path::Component;
    if !path.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut root = PathBuf::new();
    let mut dir = None;
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => root.push(prefix.as_os_str()),
            Component::RootDir => {
                root.push(component.as_os_str());
                dir = Some(Dir::open_ambient_dir(&root, cap_std::ambient_authority())?);
            }
            Component::Normal(name) => dir = Some(dir.ok_or(io::ErrorKind::InvalidInput)?.open_dir_nofollow(name)?),
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        }
    }
    dir.ok_or(io::ErrorKind::InvalidInput.into())
}

/// Deletes a temporary `.part` file automatically if a download fails or is cancelled mid-stream.
struct TempGuard {
    /// Path to remove on drop, cleared once the temporary file has been cleaned up or moved away.
    path: Option<PathBuf>,
    /// Relative paths stay tied to the same folder through cancellation and placement.
    folder: Option<Dir>,
}

impl TempGuard {
    /// Tracks `path` for cleanup on drop.
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path), folder: None }
    }

    /// Creates the temporary file and its cleanup guard in the same blocking task.
    fn create(destination: &Destination) -> io::Result<(Self, std::fs::File)> {
        let part = format!(".rivet-download-{}.part", Uuid::new_v4());
        match destination {
            Destination::Folder(path) => {
                std::fs::create_dir_all(path)?;
                let path = path.join(part);
                let file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
                Ok((Self::new(path), file))
            }
            Destination::Confined(path) => {
                let dir = open_folder(path)?;
                let file = dir.open_with(&part, cap_std::fs::OpenOptions::new().write(true).create_new(true).follow(FollowSymlinks::No))?;
                Ok((Self { path: Some(part.into()), folder: Some(dir) }, file.into_std()))
            }
        }
    }

    /// A hard link claims a fresh name atomically. An existing file or link makes the call fail.
    fn place(mut self, dest: &Path, name: &str) -> io::Result<PathBuf> {
        let part = self.path.as_ref().ok_or(io::ErrorKind::InvalidInput)?;
        if let Some(dir) = &self.folder {
            if safe_download_name(name) != name {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            dir.hard_link(part, dir, name)?;
            return Ok(dest.join(name));
        }
        let placed = place_without_overwrite(part, dest, name)?;
        self.disarm();
        Ok(placed)
    }

    /// Disarms the guard after the temporary file has been removed or placed.
    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            if let Some(dir) = &self.folder {
                let _ = dir.remove_file(path);
            } else {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

/// Sanitizes an untrusted display filename into a single safe path component for Linux, macOS,
/// and Windows.
///
/// Strips directory traversal, path separators, drive colons, control characters, bidirectional
/// override characters, and Windows-illegal characters; avoids `.`, `..`, leading/trailing dots
/// or spaces, and Windows reserved device names; and caps length while preserving the extension.
#[must_use]
pub fn safe_download_name(raw: &str) -> String {
    // Take only the final component if a hostile name still carries separators.
    let tail = raw.rsplit(['/', '\\']).find(|seg| !seg.is_empty()).unwrap_or("");
    let mut cleaned = String::with_capacity(tail.len());
    for ch in tail.chars() {
        if ch == '\0' || ch.is_control() || is_bidi_override(ch) {
            continue;
        }
        if matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }

    // Trim whitespace and leading/trailing dots so hidden dotfiles, `.`, `..`, and Windows
    // trailing-dot quirks can never occur.
    let trimmed = cleaned.trim().trim_matches('.').trim();
    if trimmed.is_empty() {
        return "file".to_owned();
    }

    let (stem, ext) = split_stem_ext(trimmed);
    let safe_stem = stem.trim().trim_end_matches('.');
    let mut safe_stem = if safe_stem.is_empty() { "file".to_owned() } else { safe_stem.to_owned() };

    if is_windows_reserved(&safe_stem) {
        safe_stem.insert(0, '_');
    }

    // Cap total UTF-8 byte length at a character boundary while keeping the extension intact and
    // leaving room for collision suffixes like ` (12)` or ` (10000)`.
    let ext_bytes = ext.map_or(0, |e| e.len() + 1);
    let max_stem_bytes = MAX_SAFE_NAME_BYTES.saturating_sub(ext_bytes).max(1);
    if safe_stem.len() > max_stem_bytes {
        safe_stem = truncate_utf8_bytes(&safe_stem, max_stem_bytes).trim_end_matches([' ', '.']).to_owned();
        if safe_stem.is_empty() {
            safe_stem = "file".to_owned();
        }
        // Truncating can expose a Windows reserved device name (for example `CON...` cut to `CON`).
        if is_windows_reserved(&safe_stem) {
            safe_stem.insert(0, '_');
            if safe_stem.len() > max_stem_bytes {
                safe_stem = truncate_utf8_bytes(&safe_stem, max_stem_bytes).trim_end_matches([' ', '.']).to_owned();
            }
        }
    }

    match ext {
        Some(ext) if !ext.is_empty() && safe_stem.len() + 1 + ext.len() <= MAX_SAFE_NAME_BYTES => {
            format!("{safe_stem}.{ext}")
        }
        _ => safe_stem,
    }
}

/// Returns the longest prefix of `s` whose UTF-8 byte length is at most `max_bytes`, always
/// stopping on a valid UTF-8 character boundary.
fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    &s[..s.floor_char_boundary(max_bytes)]
}

/// Returns `true` for Unicode bidirectional formatting characters that can spoof file extensions
/// (such as U+202E RIGHT-TO-LEFT OVERRIDE).
fn is_bidi_override(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Returns `true` when `stem` matches a Windows reserved device name (case-insensitive).
fn is_windows_reserved(stem: &str) -> bool {
    let base = stem.split('.').next().unwrap_or(stem);
    WINDOWS_RESERVED.iter().any(|res| base.eq_ignore_ascii_case(res))
}

/// Splits a cleaned filename into `(stem, Some(ext))` when a sensible short extension exists.
fn split_stem_ext(name: &str) -> (&str, Option<&str>) {
    if let Some((stem, ext)) = name.rsplit_once('.')
        && !stem.is_empty()
        && !ext.is_empty()
        && ext.len() <= MAX_EXTENSION_BYTES
        && ext.chars().count() <= 16
        && !ext.contains(' ')
    {
        return (stem, Some(ext));
    }
    (name, None)
}

/// Formats candidate filename number `attempt` (`0` = original, `1` = `stem (1).ext`, …).
fn numbered_name(safe_name: &str, attempt: usize) -> String {
    if attempt == 0 {
        return safe_name.to_owned();
    }
    match split_stem_ext(safe_name) {
        (stem, Some(ext)) => format!("{stem} ({attempt}).{ext}"),
        (stem, None) => format!("{stem} ({attempt})"),
    }
}

/// Starts a streaming download of `file` from `GET /files/{file}` into `dest_dir` under a cleaned,
/// non-overwriting name derived from `file_name`.
///
/// Writes to a sibling temporary `.part` file first and places it atomically only after the whole
/// transfer finishes. Dropping the returned [`DownloadHandle`] aborts the download and removes the
/// `.part` file.
///
/// # Panics
///
/// When called outside a tokio runtime.
#[must_use]
pub fn download(
    api: Api,
    file: FileId,
    dest_dir: impl Into<Destination>,
    file_name: String,
    expected_size: Option<u64>,
) -> (DownloadHandle, mpsc::Receiver<DownloadEvent>) {
    let dest_dir = dest_dir.into();
    let (events_tx, events_rx) = mpsc::channel(EVENT_BUFFER);
    let task = tokio::spawn(async move {
        let outcome = run_download(api, file, dest_dir, file_name, expected_size, events_tx.clone()).await;
        let _ = events_tx.send(DownloadEvent::Finished(outcome)).await;
    });
    (DownloadHandle { task }, events_rx)
}

impl Api {
    /// Streams `file` to `dest_dir` under a cleaned, non-overwriting filename derived from
    /// `file_name`.
    ///
    /// Dropping the returned [`DownloadHandle`] cancels the download immediately and removes any
    /// partial temporary file.
    ///
    /// # Panics
    ///
    /// When called outside a tokio runtime.
    #[must_use]
    pub fn download(
        &self,
        file: FileId,
        dest_dir: PathBuf,
        file_name: String,
        expected_size: Option<u64>,
    ) -> (DownloadHandle, mpsc::Receiver<DownloadEvent>) {
        download(self.clone(), file, dest_dir, file_name, expected_size)
    }
}

/// Streams the HTTP response to a temporary `.part` file and places it without overwriting.
async fn run_download(
    api: Api,
    file: FileId,
    destination: Destination,
    file_name: String,
    expected_size: Option<u64>,
    events: mpsc::Sender<DownloadEvent>,
) -> Result<PathBuf, ApiError> {
    let token = api.token().ok_or_else(|| ApiError::new(ErrorCode::Unauthenticated, "Sign in first."))?.expose().to_owned();
    let workspace = api.workspace().ok_or_else(|| ApiError::invalid("Choose a workspace first."))?;
    let id_str = file.to_string();
    let url = api.endpoint(&["files", &id_str]);
    let response =
        api.http().get(url).bearer_auth(token).header(WORKSPACE_HEADER, workspace.to_string()).send().await.map_err(transport_error)?;

    save_response(response, destination, file_name, expected_size, |p| {
        let _ = events.try_send(DownloadEvent::Progress(p));
    })
    .await
}

/// Saves an export with the same filename and placement rules as a shared file.
///
/// # Errors
///
/// Returns an error if the link is invalid or expired, the transfer stops or the file cannot be saved.
///
/// # Panics
///
/// The caller must poll this future on a Tokio runtime.
pub async fn download_export(
    api: Api,
    export: rivet_core::ExportId,
    link: rivet_core::compliance::ExportDownload,
    dest_dir: PathBuf,
    progress: impl Fn(DownloadProgress),
) -> Result<PathBuf, ApiError> {
    // Build the URL from the configured origin. Never follow an address supplied in the answer.
    let id = export.to_string();
    let token = link
        .path
        .expose()
        .strip_prefix(&format!("/exports/{id}/download/"))
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
        .ok_or_else(|| ApiError::invalid("The download link is invalid. Request a new one."))?;
    let url = api.endpoint(&["exports", &id, "download", token]);
    let response = api.http().get(url).send().await.map_err(transport_error)?;
    if !response.status().is_success() || response.content_length().is_some_and(|n| n != link.size_bytes) {
        return Err(ApiError::invalid("The archive is unavailable. Refresh the export list and try again."));
    }
    save_response(response, dest_dir.into(), link.file_name, Some(link.size_bytes), progress).await
}

/// Writes each chunk to a temporary file before placing it in the destination folder.
/// The guard removes that file when the transfer fails or stops.
async fn save_response(
    mut response: reqwest::Response,
    destination: Destination,
    file_name: String,
    expected_size: Option<u64>,
    progress: impl Fn(DownloadProgress),
) -> Result<PathBuf, ApiError> {
    let safe_name = safe_download_name(&file_name);

    let status = response.status();
    if !status.is_success() {
        let fallback = if status == reqwest::StatusCode::NOT_FOUND {
            ApiError::not_found("That file is no longer available.")
        } else if status == reqwest::StatusCode::FORBIDDEN {
            ApiError::forbidden("You can't download that file.")
        } else {
            ApiError::new(ErrorCode::Unreachable, "Couldn't download the file. Try again.")
        };
        let body = read_bounded(&mut response, MAX_ERROR_BODY_BYTES, fallback.clone(), fallback.clone()).await.unwrap_or_default();
        let error = serde_json::from_slice::<ApiError>(&body).unwrap_or(fallback);
        return Err(error);
    }

    let total = response.content_length().or(expected_size);
    let dest_dir = destination.path().to_owned();
    let (guard, file) = tokio::task::spawn_blocking(move || TempGuard::create(&destination))
        .await
        .map_err(|_| ApiError::new(ErrorCode::Internal, "Cannot prepare the download. Try again."))?
        .map_err(|_| ApiError::invalid("Cannot create the file. Check the download folder and permissions."))?;
    let mut out = tokio::fs::File::from_std(file);

    progress(DownloadProgress { received: 0, total });
    let mut received: u64 = 0;
    let mut last_reported: u64 = 0;
    let report_step = total.map_or(PROGRESS_STEP_BYTES, |t| (t / 100).max(PROGRESS_STEP_BYTES));

    while let Some(chunk) =
        response.chunk().await.map_err(|_| ApiError::new(ErrorCode::Unreachable, "The download stopped before it finished. Try again."))?
    {
        out.write_all(&chunk)
            .await
            .map_err(|_| ApiError::invalid("Couldn't write the downloaded file. Check available disk space and try again."))?;
        received = received.saturating_add(chunk.len() as u64);
        if received.saturating_sub(last_reported) >= report_step || total.is_some_and(|t| received >= t) {
            last_reported = received;
            progress(DownloadProgress { received, total });
        }
    }

    if total.is_some_and(|size| size != received) {
        return Err(ApiError::new(ErrorCode::Unreachable, "The download ended early. Try again."));
    }
    out.flush().await.map_err(|_| ApiError::invalid("Couldn't finish saving the file. Check available disk space and try again."))?;
    let _ = out.sync_all().await;
    drop(out);

    let placed = tokio::task::spawn_blocking(move || guard.place(&dest_dir, &safe_name))
        .await
        .map_err(|_| ApiError::new(ErrorCode::Internal, "Couldn't finish saving the file."))?
        .map_err(|_| ApiError::invalid("Couldn't save the file to that folder. Check your permissions and try again."))?;
    Ok(placed)
}

/// Places `temp_path` into `dest_dir` under `safe_name` (or a numbered variant) without ever
/// overwriting an existing file, removing `temp_path` after success.
///
/// Uses atomic `hard_link` so concurrent downloads cannot clobber each other, falling back to
/// `create_new` + copy on filesystems that do not support hard links (such as FAT32/exFAT).
///
/// # Errors
///
/// Returns an [`io::Error`] if the destination cannot be created or written.
pub fn place_without_overwrite(temp_path: &Path, dest_dir: &Path, safe_name: &str) -> io::Result<PathBuf> {
    let mut attempt = 0;
    loop {
        let candidate_name = if attempt <= MAX_COLLISION_TRIES {
            numbered_name(safe_name, attempt)
        } else {
            let tag = Uuid::new_v4().simple().to_string();
            match split_stem_ext(safe_name) {
                (stem, Some(ext)) => format!("{stem}-{}.{ext}", &tag[..8]),
                (stem, None) => format!("{stem}-{}", &tag[..8]),
            }
        };
        let candidate = dest_dir.join(&candidate_name);
        match std::fs::hard_link(temp_path, &candidate) {
            Ok(()) => {
                let _ = std::fs::remove_file(temp_path);
                return Ok(candidate);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                attempt += 1;
                if attempt > MAX_COLLISION_TRIES + 16 {
                    return Err(err);
                }
            }
            Err(err) if is_hard_link_unsupported(&err) => {
                return copy_without_overwrite(temp_path, dest_dir, safe_name);
            }
            Err(err) => return Err(err),
        }
    }
}

/// Returns `true` when `hard_link` failed because the filesystem does not support hard links.
fn is_hard_link_unsupported(err: &io::Error) -> bool {
    matches!(err.kind(), io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied)
}

/// Fallback placement when `hard_link` is unsupported: reserves a unique path with `create_new`,
/// copies the completed temporary file into it, and deletes the temporary file.
fn copy_without_overwrite(temp_path: &Path, dest_dir: &Path, safe_name: &str) -> io::Result<PathBuf> {
    let mut attempt = 0;
    loop {
        let candidate_name = numbered_name(safe_name, attempt);
        let candidate = dest_dir.join(&candidate_name);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(mut dst) => {
                let mut src = std::fs::File::open(temp_path)?;
                if let Err(err) = io::copy(&mut src, &mut dst) {
                    drop(dst);
                    let _ = std::fs::remove_file(&candidate);
                    return Err(err);
                }
                let _ = dst.sync_all();
                drop(dst);
                let _ = std::fs::remove_file(temp_path);
                return Ok(candidate);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists && attempt < MAX_COLLISION_TRIES => {
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Formats a concise debug summary of a download without logging filenames or paths.
impl fmt::Display for DownloadProgress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.total {
            Some(total) if total > 0 => {
                let pct = ((self.received.min(total) as f64 / total as f64) * 100.0).round() as u32;
                write!(f, "{pct}%")
            }
            _ => write!(f, "{} bytes", self.received),
        }
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for filename sanitization, non-overwriting placement, and temp cleanup.

    use super::*;

    /// Unsafe filenames (traversal, controls, bidi overrides, Windows reserved names) are cleaned.
    #[test]
    fn safe_download_name_cleans_traversal_bidi_controls_and_reserved() {
        assert_eq!(safe_download_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_download_name("C:\\Windows\\system32\\cmd.exe"), "cmd.exe");
        assert_eq!(safe_download_name("report\u{202E}gpj.exe"), "reportgpj.exe");
        assert_eq!(safe_download_name("CON.txt"), "_CON.txt");
        assert_eq!(safe_download_name("nul"), "_nul");
        assert_eq!(safe_download_name("lpt1.log"), "_lpt1.log");
        assert_eq!(safe_download_name("..."), "file");
        assert_eq!(safe_download_name("   \r\n\0  "), "file");
        assert_eq!(safe_download_name("bad:name*with?chars.pdf"), "bad_name_with_chars.pdf");
        let long = format!("{}.png", "a".repeat(250));
        let cleaned = safe_download_name(&long);
        assert!(cleaned.ends_with(".png"));
        assert!(cleaned.len() <= MAX_SAFE_NAME_BYTES);
    }

    /// Multibyte UTF-8 names (CJK and 4-byte emoji) are truncated by UTF-8 bytes on character
    /// boundaries, keeping the extension and room for collision suffixes like ` (12)` and ` (10000)`.
    #[test]
    fn safe_download_name_caps_utf8_bytes_with_room_for_extension_and_suffix() {
        // 120 3-byte Japanese characters (360 UTF-8 bytes) plus `.png`.
        let cjk = format!("{}.png", "漢".repeat(120));
        let cleaned_cjk = safe_download_name(&cjk);
        assert!(cleaned_cjk.ends_with(".png"));
        assert!(cleaned_cjk.len() <= MAX_SAFE_NAME_BYTES);
        assert!(numbered_name(&cleaned_cjk, 12).len() <= 255);
        assert!(numbered_name(&cleaned_cjk, MAX_COLLISION_TRIES).len() <= 255);

        // 80 4-byte emoji characters (320 UTF-8 bytes) plus `.tar.gz`.
        let emoji = format!("{}.gz", "🚀".repeat(80));
        let cleaned_emoji = safe_download_name(&emoji);
        assert!(cleaned_emoji.ends_with(".gz"));
        assert!(cleaned_emoji.len() <= MAX_SAFE_NAME_BYTES);
        assert!(numbered_name(&cleaned_emoji, 12).len() <= 255);
        assert!(numbered_name(&cleaned_emoji, MAX_COLLISION_TRIES).len() <= 255);
        // Must end on a full emoji before `.gz`.
        let stem = cleaned_emoji.strip_suffix(".gz").unwrap();
        assert!(stem.chars().all(|c| c == '🚀'));

        // Overlong multibyte extension is treated as part of the stem and still capped safely.
        let huge_ext = format!("doc.{}", "é".repeat(40));
        let cleaned_ext = safe_download_name(&huge_ext);
        assert!(cleaned_ext.len() <= MAX_SAFE_NAME_BYTES);
        assert!(numbered_name(&cleaned_ext, MAX_COLLISION_TRIES).len() <= 255);
    }

    /// `place_without_overwrite` never overwrites an existing file and removes the `.part` file.
    #[test]
    fn place_without_overwrite_picks_unique_name_and_removes_part() {
        let dir = std::env::temp_dir().join(format!("rivet-dl-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let existing = dir.join("report.pdf");
        std::fs::write(&existing, b"original").unwrap();

        let part1 = dir.join(".rivet-download-1.part");
        std::fs::write(&part1, b"second").unwrap();
        let saved1 = place_without_overwrite(&part1, &dir, "report.pdf").unwrap();
        assert_eq!(saved1, dir.join("report (1).pdf"));
        assert!(!part1.exists());
        assert_eq!(std::fs::read(&existing).unwrap(), b"original");
        assert_eq!(std::fs::read(&saved1).unwrap(), b"second");

        let part2 = dir.join(".rivet-download-2.part");
        std::fs::write(&part2, b"third").unwrap();
        let saved2 = place_without_overwrite(&part2, &dir, "report.pdf").unwrap();
        assert_eq!(saved2, dir.join("report (2).pdf"));
        assert!(!part2.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Dropping a `TempGuard` removes its partial file automatically.
    #[test]
    fn temp_guard_deletes_aborted_part_file_on_drop() {
        let dir = std::env::temp_dir().join(format!("rivet-dl-guard-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join(".rivet-download-cancel.part");
        std::fs::write(&part, b"partial").unwrap();
        {
            let _guard = TempGuard::new(part.clone());
        }
        assert!(!part.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The chosen folder must exist. Neither an existing name nor a traversal can replace a file.
    #[test]
    fn confined_placement() {
        let dir = std::env::temp_dir().canonicalize().unwrap().join(Uuid::new_v4().to_string());
        let target = Destination::Confined(dir.clone());
        assert!(TempGuard::create(&target).is_err());
        std::fs::create_dir(&dir).unwrap();
        let (guard, file) = TempGuard::create(&target).unwrap();
        drop(file);
        guard.place(&dir, "result").unwrap();
        for name in ["result", "../outside", "sub/file"] {
            let (guard, file) = TempGuard::create(&target).unwrap();
            drop(file);
            assert!(guard.place(&dir, name).is_err());
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Swapping the chosen directory for a link cannot redirect placement or cleanup.
    #[cfg(unix)]
    #[test]
    fn confined_download_stays_in_open_folder() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().canonicalize().unwrap().join(Uuid::new_v4().to_string());
        let inside = root.join("inside");
        let outside = root.join("outside");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let target = Destination::Confined(inside.clone());
        symlink(outside.join("existing"), inside.join("link")).unwrap();
        let (guard, file) = TempGuard::create(&target).unwrap();
        drop(file);
        assert!(guard.place(&inside, "link").is_err());
        let (guard, file) = TempGuard::create(&target).unwrap();
        drop(file);
        std::fs::rename(&inside, root.join("original")).unwrap();
        symlink(&outside, &inside).unwrap();
        assert!(TempGuard::create(&target).is_err());
        guard.place(&inside, "result").unwrap();
        assert!(root.join("original/result").exists());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }
}
