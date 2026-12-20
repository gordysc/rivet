//! Actions for listing, uploading, downloading, renaming, and deleting workspace files.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use rivet_client::download::{Destination, DownloadProgress, safe_download_name};
use rivet_client::upload::{UploadSource, open_without_links};
use rivet_core::file::{Delete, File, FileKind, List, ListOutput, Rename, clean_name};
use rivet_core::{ApiError, ChannelId, Empty, ErrorCode, FileId, MemberId};
use rune::Tx;
use serde::{Deserialize, Serialize};

use crate::actions::no_secret::impl_no_secret;
use crate::actions::{Action, ActionError, Effect, require_workspace};
use crate::app::{App, Home};
use crate::attach::format_bytes;
use crate::files::{FileOrigin, downloads_dir};

/// Lists files shared in readable workspace channels via `files.list`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListFiles {
    /// Restrict to files shared in this channel.
    #[serde(default)]
    pub channel: Option<ChannelId>,
    /// Restrict to files uploaded by this member.
    #[serde(default)]
    pub from: Option<MemberId>,
    /// Restrict to one [`FileKind`].
    #[serde(default)]
    pub kind: Option<FileKind>,
    /// Case-insensitive substring filter on the file display name.
    #[serde(default)]
    pub query: Option<String>,
    /// Pagination cursor from a previous [`ListOutput::next`].
    #[serde(default)]
    pub after: Option<FileId>,
}
impl_no_secret!(ListFiles { channel, from, kind, query, after });

impl Action for ListFiles {
    const NAME: &'static str = "files.list";
    const DESCRIPTION: &'static str = "List shared files in readable channels, with optional filters.";
    const EFFECT: Effect = Effect::Read;
    type Output = ListOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let query = self.query.map(|q| q.trim().to_owned()).filter(|q| !q.is_empty());
        let req = List { channel: self.channel, from: self.from, kind: self.kind, query, after: self.after };
        super::call_workspace_api(
            app,
            req,
            |app, answer| {
                let page = answer?;
                if let Some(home) = &mut app.home {
                    record_files(home, &page);
                }
                Ok(page)
            },
            done,
        );
    }
}

/// Uploads a local file from a filesystem path to the open workspace without touching any draft.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UploadFile {
    /// Path to a readable file on this computer.
    pub path: String,
    /// Optional display filename sent to the server; defaults to the file name from `path`.
    #[serde(default)]
    pub name: Option<String>,
}
impl_no_secret!(UploadFile { path, name });

/// Result of inspecting a local file path off the UI thread before uploading.
enum InspectedUpload {
    /// File exists, is not a directory, and has `size` bytes.
    Ready {
        /// The path to read, or the open file for an agent.
        source: UploadSource,
        /// Sanitized display name.
        name: String,
        /// Exact byte size read from filesystem metadata.
        size: u64,
    },
    /// The path points to a directory.
    Folder,
    /// The path could not be read or had an invalid name.
    Error(ActionError),
}

impl Action for UploadFile {
    const NAME: &'static str = "files.upload";
    const DESCRIPTION: &'static str = "Upload a file from a local path to the open workspace.";
    const EFFECT: Effect = Effect::Access;
    type Output = File;

    /// Uploads exactly the file that the person saw in the question.
    fn execute_external(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        self.upload(app, inspect_direct_path, done);
    }

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        self.upload(app, inspect_upload_path, done);
    }
}

impl UploadFile {
    /// Reads the size and the name with `inspect` on a background thread, then uploads the file.
    ///
    /// `inspect` is `Send` because it runs on that thread.
    fn upload(
        self,
        app: &mut App,
        inspect: impl FnOnce(PathBuf, Option<String>) -> InspectedUpload + Send + 'static,
        done: impl FnOnce(Result<File, ActionError>) + Send + 'static,
    ) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let trimmed = self.path.trim();
        if trimmed.is_empty() {
            done(Err(ActionError::invalid("Provide a path to the file to upload.")));
            return;
        }
        let path = PathBuf::from(trimmed);
        let chosen_name = match self.name {
            Some(raw) => match clean_name(&raw) {
                Ok(clean) => Some(clean),
                Err(error) => {
                    done(Err(ActionError::from(error)));
                    return;
                }
            },
            None => None,
        };
        let limit = app.home.as_ref().and_then(|home| home.store.max_file_bytes());
        let (id, completion) = app.actions.register(Some(workspace), done);

        // Inspect filesystem metadata off the UI thread so slow disks never stall the window.
        app.backend.background(
            move || inspect(path, chosen_name),
            move |app, inspected| {
                if completion.is_resolved() || app.home.as_ref().is_none_or(|home| home.store.workspace().id != workspace) {
                    app.actions.finish(id);
                    completion.resolve(Err(ActionError::workspace_changed()));
                    return;
                }
                let (source, name, size) = match inspected {
                    InspectedUpload::Ready { source, name, size } => (source, name, size),
                    InspectedUpload::Folder => {
                        app.actions.finish(id);
                        completion.resolve(Err(ActionError::invalid("Folders can't be uploaded. Choose a file instead.")));
                        return;
                    }
                    InspectedUpload::Error(error) => {
                        app.actions.finish(id);
                        completion.resolve(Err(error));
                        return;
                    }
                };
                if let Some(max_bytes) = limit
                    && size > max_bytes
                {
                    app.actions.finish(id);
                    completion.resolve(Err(ActionError::invalid(format!(
                        "That file is larger than the {} workspace limit.",
                        format_bytes(max_bytes),
                    ))));
                    return;
                }
                let transfer_id = app.actions.next_transfer_id();
                app.backend.upload(
                    transfer_id,
                    name,
                    size,
                    source,
                    |_, _| {},
                    move |app, answer| {
                        app.actions.finish(id);
                        completion.resolve(answer.map_err(ActionError::from));
                    },
                );
            },
        );
    }
}

/// Refuses a path that can lead to another file than its text says.
///
/// The person approves the text of the path. A link in it, or `..`, would hide the real file.
fn direct_path(path: &Path) -> Result<(), ActionError> {
    let plain = path.is_absolute() && !path.components().any(|part| part == Component::ParentDir);
    if !plain || path.ancestors().any(|part| part.symlink_metadata().is_ok_and(|meta| meta.file_type().is_symlink())) {
        return Err(ActionError::invalid("Use the full path of the file. The path can't contain a link or \"..\"."));
    }
    Ok(())
}

/// Opens the file that an agent named, on a background thread.
///
/// The upload then reads this open file. Another program can't put a link in its place after the check.
fn inspect_direct_path(path: PathBuf, chosen_name: Option<String>) -> InspectedUpload {
    if let Err(error) = direct_path(&path) {
        return InspectedUpload::Error(error);
    }
    let opened = open_without_links(&path).and_then(|file| Ok((file.metadata()?.len(), file)));
    let (size, file) = match opened {
        Ok(opened) => opened,
        Err(error) if error.kind() == std::io::ErrorKind::IsADirectory => return InspectedUpload::Folder,
        Err(_) => {
            return InspectedUpload::Error(ActionError::io("Couldn't read that file. Check that it exists and is readable."));
        }
    };
    match upload_name(&path, chosen_name) {
        Ok(name) => InspectedUpload::Ready { source: UploadSource::Open(Arc::new(file)), name, size },
        Err(error) => InspectedUpload::Error(error),
    }
}

/// The name that the server stores: the chosen one, or the name of the file at `path`.
///
/// # Errors
/// Returns an error when the file has a name that the server can't store.
fn upload_name(path: &Path, chosen: Option<String>) -> Result<String, ActionError> {
    if let Some(name) = chosen {
        return Ok(name);
    }
    let raw = path.file_name().map_or_else(|| "file".to_owned(), |name| name.to_string_lossy().into_owned());
    clean_name(&raw).map_err(ActionError::from)
}

/// Inspects `path` on a background thread and resolves its display name and byte size.
fn inspect_upload_path(path: PathBuf, chosen_name: Option<String>) -> InspectedUpload {
    let meta = match std::fs::metadata(&path) {
        Ok(meta) => meta,
        Err(_) => {
            return InspectedUpload::Error(ActionError::io("Couldn't read that file. Check that it exists and is readable."));
        }
    };
    if meta.is_dir() {
        return InspectedUpload::Folder;
    }
    match upload_name(&path, chosen_name) {
        Ok(name) => InspectedUpload::Ready { source: UploadSource::Path(path), name, size: meta.len() },
        Err(error) => InspectedUpload::Error(error),
    }
}

/// Downloads a workspace file to disk without opening it in an external application.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DownloadFile {
    /// File ID to download.
    pub file: FileId,
    /// Optional filename to save as; looked up from local state or defaulted to the file ID.
    #[serde(default)]
    pub name: Option<String>,
    /// Optional destination directory; defaults to the user's Downloads folder.
    #[serde(default)]
    pub dest_dir: Option<String>,
    /// Optional expected byte size; looked up from local state when omitted.
    #[serde(default)]
    pub expected_size: Option<u64>,
}
impl_no_secret!(DownloadFile { file, name, dest_dir, expected_size });

/// Saved location returned by [`DownloadFile`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DownloadFileOutput {
    /// Downloaded file ID.
    pub file: FileId,
    /// The typed window caller can open this path. JSON callers receive only the file ID.
    #[serde(skip)]
    pub path: String,
}
impl_no_secret!(DownloadFileOutput { file, path });

impl Action for DownloadFile {
    const NAME: &'static str = "files.download";
    const DESCRIPTION: &'static str = "Download a workspace file to a folder on this computer.";
    const EFFECT: Effect = Effect::Write;
    type Output = DownloadFileOutput;

    fn execute_external(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let folder = app.agents.book.download_folder.clone();
        let Some(folder) = folder.filter(|p| p.is_absolute()) else {
            return done(Err(ActionError::new(super::ActionErrorCode::DownloadFolder, super::DOWNLOAD_FOLDER)));
        };
        if self.dest_dir.is_some() || self.name.as_ref().is_some_and(|name| safe_download_name(name) != *name) {
            return done(Err(ActionError::invalid("Use a plain file name and omit the destination folder.")));
        }
        self.save(app, Destination::Confined(folder), done);
    }

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let folder = self.dest_dir.as_deref().map(str::trim).filter(|dir| !dir.is_empty()).map_or_else(downloads_dir, PathBuf::from);
        self.save(app, Destination::Folder(folder), done);
    }
}

impl DownloadFile {
    /// Both paths share session cancellation and file access loss handling.
    fn save(self, app: &mut App, dest_dir: Destination, done: impl FnOnce(Result<DownloadFileOutput, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        if app.home.as_ref().is_some_and(|home| home.files.is_deleted(self.file)) {
            done(Err(ActionError::not_found("That file isn't available any more.")));
            return;
        }
        let file_id = self.file;
        app.sync_known_origins_for(file_id);
        let known = app.home.as_ref().and_then(|home| find_known_file(home, app, file_id));
        let raw_name = self.name.or_else(|| known.as_ref().map(|f| f.name.clone())).unwrap_or_else(|| file_id.to_string());
        let name = match clean_name(&raw_name) {
            Ok(clean) => clean,
            Err(error) => {
                done(Err(ActionError::from(error)));
                return;
            }
        };
        let expected_size = self.expected_size.or_else(|| known.as_ref().and_then(|f| u64::try_from(f.size).ok()));

        let transfer_id = app.actions.next_transfer_id();
        let (id, completion) = app.actions.register_file_download(workspace, file_id, transfer_id, done);
        dispatch_download(
            app,
            transfer_id,
            file_id,
            dest_dir,
            name,
            expected_size,
            |_, _| {},
            move |app, answer, _| {
                app.actions.finish(id);
                if let Err(error) = &answer
                    && matches!(error.code, ErrorCode::NotFound | ErrorCode::Forbidden)
                    && app.home.as_ref().is_some_and(|home| home.store.workspace().id == workspace)
                {
                    app.evict_lost_file(file_id, error.code == ErrorCode::NotFound);
                }
                let mapped = answer
                    .map(|path| DownloadFileOutput { file: file_id, path: path.to_string_lossy().into_owned() })
                    .map_err(ActionError::from);
                completion.resolve(mapped);
            },
        );
    }
}

/// Renames a workspace file via `files.rename`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RenameFile {
    /// File ID to rename.
    pub file: FileId,
    /// New display filename, sanitized via [`clean_name`].
    pub name: String,
}
impl_no_secret!(RenameFile { file, name });

impl Action for RenameFile {
    const NAME: &'static str = "files.rename";
    const DESCRIPTION: &'static str = "Rename an uploaded workspace file.";
    const EFFECT: Effect = Effect::Write;
    type Output = File;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        if app.home.as_ref().is_some_and(|home| home.files.is_deleted(self.file)) {
            done(Err(ActionError::not_found("That file was already deleted.")));
            return;
        }
        let name = match clean_name(&self.name) {
            Ok(clean) => clean,
            Err(error) => {
                done(Err(ActionError::from(error)));
                return;
            }
        };
        let file = self.file;
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_rename(app, file, name, move |app, answer| {
            app.actions.finish(id);
            if let Err(error) = &answer
                && error.code == ErrorCode::NotFound
                && app.home.as_ref().is_some_and(|home| home.store.workspace().id == workspace)
            {
                app.evict_lost_file(file, true);
            }
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Permanently deletes a workspace file via `files.delete`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DeleteFile {
    /// File ID to delete permanently.
    pub file: FileId,
}
impl_no_secret!(DeleteFile { file });

impl Action for DeleteFile {
    const NAME: &'static str = "files.delete";
    const DESCRIPTION: &'static str = "Permanently delete a workspace file.";
    const EFFECT: Effect = Effect::Destroy;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        if app.home.as_ref().is_some_and(|home| home.files.is_deleted(self.file)) {
            done(Err(ActionError::not_found("That file was already deleted.")));
            return;
        }
        let file = self.file;
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_delete(app, file, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Searches already-loaded metadata, timelines, pins, file browser items, search hits, and channel
/// details for `file_id`.
fn find_known_file(home: &Home, app: &App, file_id: FileId) -> Option<File> {
    if let Some(found) = home.files.known_file(file_id) {
        return Some(found.clone());
    }
    if let Some(found) = app.file_browser.items.iter().find(|item| item.file.id == file_id) {
        return Some(found.file.clone());
    }
    if let Some(found) = app.details.files.files.iter().find(|f| f.id == file_id) {
        return Some(found.clone());
    }
    if let Some(found) = app.search.files.hits.iter().find(|hit| hit.file.id == file_id) {
        return Some(found.file.clone());
    }
    for entry in home.store.channels() {
        if let Some(timeline) = home.store.timeline(entry.channel.id) {
            for item in timeline.items() {
                if let rivet_client::store::Item::Message(msg) = item
                    && let Some(file) = msg.files.iter().find(|f| f.id == file_id)
                {
                    return Some(file.clone());
                }
            }
        }
        if let Some(pins) = home.store.pins(entry.channel.id) {
            for pin in pins {
                if let Some(file) = pin.message.files.iter().find(|f| f.id == file_id) {
                    return Some(file.clone());
                }
            }
        }
    }
    None
}

// Shared dispatch helpers called by both actions and existing `App` UI methods.

/// Records download origins so a later access change can cancel transfers.
fn record_files(home: &mut crate::app::Home, page: &ListOutput) {
    for share in &page.shares {
        home.files.record_origin(share.file, FileOrigin::from_share(share));
    }
    for file in &page.files {
        let share_lost = page.shares.iter().any(|s| s.file == file.id)
            && !page.shares.iter().any(|s| s.file == file.id && !home.files.is_channel_lost(s.channel));
        if !share_lost {
            home.files.record_file(file.clone());
        }
    }
}

/// Shared path for `files.list`, recording returned share origins and file metadata in
/// [`crate::files::FilesState`] only when the workspace still matches and `should_apply` allows it.
pub(crate) fn dispatch_list(
    app: &mut App,
    request: List,
    should_apply: impl FnOnce(&App) -> bool + Send + 'static,
    on_done: impl FnOnce(&mut App, Result<ListOutput, ApiError>) + Send + 'static,
) {
    let workspace = app.home.as_ref().map(|home| home.store.workspace().id);
    app.backend.call(request, move |app, answer| {
        if let Ok(page) = &answer
            && app.home.as_ref().is_some_and(|home| Some(home.store.workspace().id) == workspace)
            && should_apply(app)
            && let Some(home) = &mut app.home
        {
            record_files(home, page);
        }
        on_done(app, answer);
    });
}

/// Shared streaming download path used by both [`DownloadFile`] and UI download buttons.
#[expect(clippy::too_many_arguments, reason = "forwards the backend download parameters alongside progress and completion callbacks")]
pub(crate) fn dispatch_download(
    app: &mut App,
    transfer_id: u64,
    file: FileId,
    dest_dir: impl Into<Destination>,
    name: String,
    expected_size: Option<u64>,
    on_progress: impl Fn(&mut App, DownloadProgress) + Send + Sync + 'static,
    on_done: impl FnOnce(&mut App, Result<PathBuf, ApiError>, Option<&mut Tx>) + Send + 'static,
) {
    app.backend.download_file(transfer_id, file, dest_dir, name, expected_size, on_progress, on_done);
}

/// Records the server's chosen filename before the caller can start a download.
pub(crate) fn dispatch_rename(
    app: &mut App,
    file: FileId,
    name: String,
    on_done: impl FnOnce(&mut App, Result<File, ApiError>) + Send + 'static,
) {
    app.backend.call(Rename { file, name }, move |app, answer| {
        if let Ok(file) = &answer
            && let Some(home) = &mut app.home
        {
            home.files.record_file(file.clone());
        }
        on_done(app, answer);
    });
}

/// Shared path for `files.delete`, evicting the deleted file from local caches on success or
/// `NotFound`.
pub(crate) fn dispatch_delete(app: &mut App, file: FileId, on_done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static) {
    let workspace = app.home.as_ref().map(|home| home.store.workspace().id);
    app.backend.call(Delete { file }, move |app, answer| {
        if (answer.is_ok() || answer.as_ref().is_err_and(|e| e.code == ErrorCode::NotFound))
            && app.home.as_ref().is_some_and(|home| Some(home.store.workspace().id) == workspace)
        {
            app.evict_lost_file(file, true);
        }
        on_done(app, answer);
    });
}
