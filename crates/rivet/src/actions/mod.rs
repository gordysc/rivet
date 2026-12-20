//! Every action the desktop app can perform, defined in one canonical list.
//!
//! Each action implements [`Action`] with a stable dotted name (such as `"messages.send"`), a
//! short description, serde input and output types guaranteed free of secrets by
//! [`no_secret::NoSecret`], and an [`Effect`] declaring what kind of change it makes.
//!
//! Call [`run`] (typed) or [`run_json`] (dynamic by name) to execute any action on [`App`] without
//! blocking the window. Callers pass a completion callback that runs on the UI thread when the
//! action finishes, and receives an [`ActionError`] immediately if the workspace switches, the
//! account signs out, or the window closes, so no caller waits forever.

pub mod activity;
pub mod admin;
pub mod agents;
pub mod apps;
pub mod blocks;
pub mod bookmarks;
pub mod canvases;
pub mod channels;
pub mod commands;
pub mod data;
pub mod emoji;
pub mod files;
pub mod groups;
pub mod later;
pub mod lists;
pub mod messages;
pub mod news;
pub mod no_secret;
pub mod preferences;
pub mod profile;
pub mod search;
pub mod sections;
pub mod threads;
pub mod window;
pub mod workspaces;

use std::fmt;
use std::sync::{Arc, Mutex};

use rivet_core::{ApiError, ErrorCode, FileId, Method, WorkspaceId};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::actions::no_secret::NoSecret;
use crate::app::App;

/// Top bit reserved for action-initiated upload and download IDs so they never collide with
/// composer attachments (`1..`), UI downloads (`1..`), or custom emoji uploads (`1 << 62..`).
const ACTION_TRANSFER_ID_BASE: u64 = 1 << 63;

/// What kind of side effect an action produces.
///
/// Later layers (such as an MCP server) use this classification to decide which actions may run
/// automatically and which require explicit confirmation from the person.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// Reads data from the local store or the server without changing anything.
    Read,
    /// Changes only what this window shows.
    Window,
    /// Writes data for the signed-in member or workspace without messaging other people.
    Write,
    /// Posts, edits, or forwards a message visible to other people in a conversation.
    Send,
    /// Permanently deletes, revokes, or irreversibly narrows access to workspace data.
    Destroy,
    /// Changes the audience, membership or access rights.
    Access,
    /// Only a person at this window can change these local controls.
    Local,
}

impl Effect {
    /// Short lowercase identifier matching the serialized JSON form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Window => "window",
            Self::Write => "write",
            Self::Send => "send",
            Self::Destroy => "destroy",
            Self::Access => "access",
            Self::Local => "local",
        }
    }
}

/// Fixed advice never includes a path supplied by the agent.
pub(crate) const DOWNLOAD_FOLDER: &str = "Choose a download folder in Preferences under Agents.";

/// Machine-readable reason an action did not succeed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionErrorCode {
    /// The server rejected the request or could not be reached.
    Api(ErrorCode),
    /// The action input failed validation or JSON decoding.
    InvalidInput,
    /// No action with the requested name exists in [`ACTIONS`].
    UnknownAction,
    /// No account is signed in, or the account signed out before the action finished.
    SignedOut,
    /// No workspace is currently open.
    NoWorkspace,
    /// The open workspace changed or closed before the action finished.
    WorkspaceChanged,
    /// The app window closed before the action finished.
    WindowClosed,
    /// The requested item does not exist in the current workspace state.
    NotFound,
    /// The person has not chosen a folder for agent downloads.
    DownloadFolder,
    /// A local file could not be inspected or read.
    Io,
    /// The person or the permission level of the agent refused the call.
    NotAllowed,
    /// Another question is open, so the person can't answer this one yet.
    Asking,
    /// The change was made, but its result names something that the agent may not see.
    ResultHidden,
    /// An earlier call with the same key has no known result.
    Unsure,
    /// A name in the input fits more than one item.
    SeveralMatches,
}

/// Error returned to an action caller when an action fails or is cancelled.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionError {
    /// Machine-readable category.
    pub code: ActionErrorCode,
    /// Plain-English sentence explaining what went wrong and what to do.
    pub message: String,
}

impl ActionError {
    /// Builds an error from a code and a plain user-facing sentence.
    #[must_use]
    pub fn new(code: ActionErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    /// Input failed local validation or JSON decoding.
    #[must_use]
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ActionErrorCode::InvalidInput, message)
    }

    /// No action with the requested name exists.
    #[must_use]
    pub fn unknown_action() -> Self {
        Self::new(ActionErrorCode::UnknownAction, "That action doesn't exist. Check the action name and try again.")
    }

    /// No account is signed in, or the session ended while the action ran.
    #[must_use]
    pub fn signed_out() -> Self {
        Self::new(ActionErrorCode::SignedOut, "You're signed out. Sign in and try again.")
    }

    /// No workspace is open for a workspace-scoped action.
    #[must_use]
    pub fn no_workspace() -> Self {
        Self::new(ActionErrorCode::NoWorkspace, "Open a workspace first and try again.")
    }

    /// The open workspace changed or closed while the action was running.
    #[must_use]
    pub fn workspace_changed() -> Self {
        Self::new(ActionErrorCode::WorkspaceChanged, "The open workspace changed before the action finished.")
    }

    /// The window closed before the action finished.
    #[must_use]
    pub fn window_closed() -> Self {
        Self::new(ActionErrorCode::WindowClosed, "The window closed before the action finished.")
    }

    /// The target item was not found in local workspace state.
    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ActionErrorCode::NotFound, message)
    }

    /// A local file could not be read or prepared.
    #[must_use]
    pub fn io(message: impl Into<String>) -> Self {
        Self::new(ActionErrorCode::Io, message)
    }
}

impl fmt::Display for ActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ActionError {}

impl From<ApiError> for ActionError {
    fn from(error: ApiError) -> Self {
        Self { code: ActionErrorCode::Api(error.code), message: error.message }
    }
}

/// One typed action that can run on [`App`].
///
/// The [`NoSecret`] bounds on both `Self` and [`Self::Output`] guarantee at compile time that no
/// action input or answer can carry a password, session token, invite code, bot token secret, or
/// webhook secret.
pub trait Action: Serialize + DeserializeOwned + schemars::JsonSchema + NoSecret + Send + 'static {
    /// Stable dotted identifier, such as `"messages.send"` or `"channels.create"`.
    const NAME: &'static str;
    /// Short sentence describing what this action does, for both people and agents.
    const DESCRIPTION: &'static str;
    /// Side-effect classification for this action.
    const EFFECT: Effect;
    /// Typed answer delivered to the caller when the action succeeds.
    type Output: Serialize + DeserializeOwned + schemars::JsonSchema + NoSecret + Send + 'static;

    /// Runs a dynamic call without the cache updates that a window request can require.
    fn execute_external(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        self.execute(app, done);
    }

    /// Runs this action against `app` and passes its result or error to `done`.
    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static);
}

/// Type-erased completion callback used by [`run_json`].
type JsonDone = Box<dyn FnOnce(Result<serde_json::Value, ActionError>) + Send>;

/// Static entry in [`ACTIONS`] describing one registered action and its dynamic JSON dispatcher.
#[derive(Clone, Copy)]
pub struct ActionSpec {
    /// Stable dotted name, unique across [`ACTIONS`].
    pub name: &'static str,
    /// Short plain description for people and agents.
    pub description: &'static str,
    /// Side-effect classification.
    pub effect: Effect,
    /// Returns the Rust type name of the action's input struct, for diagnostics and tests.
    input_type: fn() -> &'static str,
    /// Returns the Rust type name of the action's output type, for diagnostics and tests.
    output_type: fn() -> &'static str,
    /// Produces the input and result schemas without an instance of the action.
    pub(crate) schemas: fn() -> (schemars::Schema, schemars::Schema),
    /// Decodes a JSON input value, runs the typed action, and encodes the answer as JSON.
    run_json: fn(&mut App, serde_json::Value, JsonDone),
}

impl ActionSpec {
    /// The effect of one call, which can be stronger than the effect of its action.
    ///
    /// Sharing attachments expands the audience even on an otherwise ordinary send or schedule.
    pub(crate) fn effect_for(&self, arguments: &serde_json::Value) -> Effect {
        // The provider that refines drafts receives their text, so only the person chooses it.
        if self.name == "preferences.set" && arguments.get("refine_with").is_some() {
            Effect::Local
        } else if matches!(self.effect, Effect::Send | Effect::Write) && arguments["files"].as_array().is_some_and(|ids| !ids.is_empty()) {
            Effect::Access
        } else {
            self.effect
        }
    }

    /// Returns the Rust type name of this action's input struct.
    #[must_use]
    pub fn input_type(&self) -> &'static str {
        (self.input_type)()
    }

    /// Returns the Rust type name of this action's output type.
    #[must_use]
    pub fn output_type(&self) -> &'static str {
        (self.output_type)()
    }
}

impl fmt::Debug for ActionSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActionSpec")
            .field("name", &self.name)
            .field("description", &self.description)
            .field("effect", &self.effect)
            .finish_non_exhaustive()
    }
}

/// Builds an [`ActionSpec`] entry for concrete [`Action`] type `A` at compile time.
const fn spec<A: Action>() -> ActionSpec {
    ActionSpec {
        name: A::NAME,
        description: A::DESCRIPTION,
        effect: A::EFFECT,
        schemas: crate::mcp::schemas::<A>,
        input_type: std::any::type_name::<A>,
        output_type: std::any::type_name::<A::Output>,
        run_json: run_typed_json::<A>,
    }
}

/// Decodes `input` into `A`, runs it on `app`, and encodes `A::Output` back to JSON.
fn run_typed_json<A: Action>(app: &mut App, input: serde_json::Value, done: JsonDone) {
    let parsed: A = match serde_json::from_value(input) {
        Ok(value) => value,
        // Never echo raw deserialization text so sensitive user values cannot leak into errors.
        Err(_) => {
            done(Err(ActionError::invalid("The action input didn't match the expected format. Check the required fields and types.")));
            return;
        }
    };
    parsed.execute_external(app, move |answer| {
        let encoded = answer
            .and_then(|out| serde_json::to_value(out).map_err(|_| ActionError::invalid("The action output couldn't be encoded as JSON.")));
        done(encoded);
    });
}

/// One in-flight action completion tracked by [`ActionTracker`] so switching workspaces, signing
/// out, or closing the window delivers an error immediately instead of hanging.
struct PendingAction {
    /// Unique identifier for removing this entry on normal completion.
    id: u64,
    /// Workspace that owned this action when it started, or `None` for account-scoped actions.
    workspace: Option<WorkspaceId>,
    /// Optional `(file, transfer_id)` for an in-flight `files.download` action so losing access to
    /// `file` cancels its transfer and fails the waiting caller immediately.
    file_download: Option<(FileId, u64)>,
    /// Cancels the shared completion callback with the given reason if still unresolved.
    abort: Box<dyn FnOnce(ActionError) + Send>,
}

/// Tracks in-flight action completions on [`App`].
///
/// Dropping [`ActionTracker`] (when [`App`] and its window close) delivers
/// [`ActionErrorCode::WindowClosed`] to every unresolved caller.
pub(crate) struct ActionTracker {
    /// Monotonic counter assigning unique IDs to tracked actions.
    next_id: u64,
    /// Monotonic counter assigning non-colliding IDs to action file uploads and downloads.
    next_transfer_id: u64,
    /// Unresolved in-flight actions.
    pending: Vec<PendingAction>,
}

impl Default for ActionTracker {
    fn default() -> Self {
        Self { next_id: 0, next_transfer_id: ACTION_TRANSFER_ID_BASE, pending: Vec::new() }
    }
}

impl Drop for ActionTracker {
    fn drop(&mut self) {
        let _ = self.fail_all(ActionError::window_closed());
    }
}

impl ActionTracker {
    /// Allocates a fresh transfer ID in the action-reserved range (`>= 1 << 63`).
    pub(crate) fn next_transfer_id(&mut self) -> u64 {
        self.next_transfer_id = self.next_transfer_id.wrapping_add(1) | ACTION_TRANSFER_ID_BASE;
        self.next_transfer_id
    }

    /// Registers `done` as an in-flight completion scoped to `workspace` and returns its tracking
    /// ID alongside a [`Completion`] guard.
    pub(crate) fn register<T: Send + 'static>(
        &mut self,
        workspace: Option<WorkspaceId>,
        done: impl FnOnce(Result<T, ActionError>) + Send + 'static,
    ) -> (u64, Completion<T>) {
        self.register_inner(workspace, None, done)
    }

    /// Registers an in-flight `files.download` completion for `(file, transfer_id)` so access loss
    /// cancels the backend transfer and resolves the waiting caller immediately.
    pub(crate) fn register_file_download<T: Send + 'static>(
        &mut self,
        workspace: WorkspaceId,
        file: FileId,
        transfer_id: u64,
        done: impl FnOnce(Result<T, ActionError>) + Send + 'static,
    ) -> (u64, Completion<T>) {
        self.register_inner(Some(workspace), Some((file, transfer_id)), done)
    }

    /// Shared registration helper creating one [`PendingAction`] and its [`Completion`] handle.
    fn register_inner<T: Send + 'static>(
        &mut self,
        workspace: Option<WorkspaceId>,
        file_download: Option<(FileId, u64)>,
        done: impl FnOnce(Result<T, ActionError>) + Send + 'static,
    ) -> (u64, Completion<T>) {
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        // Share the `FnOnce` callback between the normal completion handle and the tracker's abort
        // closure via `Arc<Mutex<Option<...>>>` so exactly one path invokes it.
        let slot: SharedCallback<T> = Arc::new(Mutex::new(Some(Box::new(done))));
        let abort_slot = Arc::clone(&slot);
        self.pending.push(PendingAction {
            id,
            workspace,
            file_download,
            abort: Box::new(move |reason| {
                // Take the closure out and release the mutex before invoking it so callbacks can
                // never deadlock if they re-enter or drop state.
                let callback = abort_slot.lock().ok().and_then(|mut guard| guard.take());
                if let Some(callback) = callback {
                    callback(Err(reason));
                }
            }),
        });
        (id, Completion { slot, fallback: ActionError::window_closed() })
    }

    /// Identifies the last registration so a caller can distinguish an immediate answer.
    pub(crate) fn last_id(&self) -> u64 {
        self.next_id
    }

    /// Releases one callback and returns its download ID, if it has one.
    pub(crate) fn cancel(&mut self, id: u64) -> Option<u64> {
        let index = self.pending.iter().position(|entry| entry.id == id)?;
        let entry = self.pending.swap_remove(index);
        (entry.abort)(ActionError::window_closed());
        entry.file_download.map(|(_, transfer)| transfer)
    }

    /// Unregisters action `id` after its normal completion has run.
    pub(crate) fn finish(&mut self, id: u64) {
        if let Some(pos) = self.pending.iter().position(|entry| entry.id == id) {
            self.pending.remove(pos);
        }
    }

    /// Fails one pending action `id` with `reason` when it is superseded before finishing.
    pub(crate) fn fail_one(&mut self, id: u64, reason: ActionError) {
        if let Some(pos) = self.pending.iter().position(|entry| entry.id == id) {
            let entry = self.pending.remove(pos);
            (entry.abort)(reason);
        }
    }

    /// Fails every pending `files.download` action targeting `file` and returns their backend
    /// transfer IDs so the caller can cancel them on [`crate::backend::Backend`].
    pub(crate) fn fail_file_downloads(&mut self, file: FileId, reason: ActionError) -> Vec<u64> {
        self.fail_matching(reason, |entry| entry.file_download.is_some_and(|(id, _)| id == file))
    }

    /// Cancels downloads before a reload discards the record of where each file was shared.
    pub(crate) fn fail_downloads(&mut self) -> Vec<u64> {
        let reason = ActionError::new(ActionErrorCode::WorkspaceChanged, "The workspace reloaded. Start the download again.");
        self.fail_matching(reason, |entry| entry.file_download.is_some())
    }

    /// Fails actions that belong to the workspace being replaced.
    pub(crate) fn fail_workspace_actions(&mut self, reason: ActionError) -> Vec<u64> {
        self.fail_matching(reason, |entry| entry.workspace.is_some())
    }

    /// Ends requests whose replies the backend will discard when it changes sessions.
    /// The action that opens the new workspace still needs to report its result.
    pub(crate) fn fail_previous_session(&mut self, opening: Option<u64>) {
        // The backend cancels all transfers when it changes sessions.
        let _ = self.fail_matching(ActionError::workspace_changed(), |entry| Some(entry.id) != opening);
    }

    /// Fails all pending actions and returns the download IDs to cancel.
    pub(crate) fn fail_all(&mut self, reason: ActionError) -> Vec<u64> {
        self.fail_matching(reason, |_| true)
    }

    /// Removes matching actions before calling their completions and returns the download IDs to cancel.
    fn fail_matching(&mut self, reason: ActionError, matches: impl Fn(&PendingAction) -> bool) -> Vec<u64> {
        let mut transfers = Vec::new();
        for entry in self.pending.extract_if(.., |entry| matches(entry)) {
            if let Some((_, transfer_id)) = entry.file_download {
                transfers.push(transfer_id);
            }
            (entry.abort)(reason.clone());
        }
        transfers
    }
}

/// Shared single-use completion slot protected by a mutex so at most one code path runs it.
type SharedCallback<T> = Arc<Mutex<Option<Box<dyn FnOnce(Result<T, ActionError>) + Send>>>>;

/// Guard ensuring an action caller always receives a result or an error, even if the backend task
/// or window drops before invoking the normal callback.
pub(crate) struct Completion<T: Send + 'static> {
    /// Shared callback slot also referenced by [`ActionTracker`] for immediate cancellation.
    slot: SharedCallback<T>,
    /// Error delivered from [`Drop`] if nothing resolved the callback earlier.
    fallback: ActionError,
}

impl<T: Send + 'static> Completion<T> {
    /// Delivers `result` to the caller if the callback has not already been invoked.
    pub(crate) fn resolve(self, result: Result<T, ActionError>) {
        // Release the mutex before running the caller's closure.
        let callback = self.slot.lock().ok().and_then(|mut guard| guard.take());
        if let Some(callback) = callback {
            callback(result);
        }
    }

    /// Returns `true` when the callback has already been invoked (for example by cancellation).
    pub(crate) fn is_resolved(&self) -> bool {
        self.slot.lock().map_or(true, |guard| guard.is_none())
    }
}

impl<T: Send + 'static> Drop for Completion<T> {
    fn drop(&mut self) {
        let callback = self.slot.lock().ok().and_then(|mut guard| guard.take());
        if let Some(callback) = callback {
            callback(Err(self.fallback.clone()));
        }
    }
}

/// Single canonical list of every action the desktop app can run.
pub const ACTIONS: &[ActionSpec] = &[
    spec::<news::Location>(),
    spec::<news::WaitForNews>(),
    // Workspaces and members
    spec::<workspaces::ListWorkspaces>(),
    spec::<workspaces::CurrentWorkspace>(),
    spec::<workspaces::CreateWorkspace>(),
    spec::<workspaces::OpenWorkspace>(),
    spec::<workspaces::LeaveWorkspaceView>(),
    spec::<workspaces::ListMembers>(),
    spec::<workspaces::GetMember>(),
    // Member access, invites, settings and the audit log
    spec::<rivet_core::admin::SetRole>(),
    spec::<rivet_core::admin::Deactivate>(),
    spec::<rivet_core::admin::Reactivate>(),
    spec::<rivet_core::admin::SetGuestAccess>(),
    spec::<rivet_core::admin::TransferOwnership>(),
    spec::<rivet_core::admin::ListInvites>(),
    spec::<rivet_core::admin::SendInvite>(),
    spec::<rivet_core::admin::RevokeInvite>(),
    spec::<admin::UpdateSettings>(),
    spec::<rivet_core::admin::ListAuditLog>(),
    // Workspace data
    spec::<rivet_core::imports::ListImports>(),
    spec::<rivet_core::imports::GetImport>(),
    spec::<rivet_core::imports::CheckImport>(),
    spec::<rivet_core::imports::StopImport>(),
    spec::<rivet_core::imports::DeleteImport>(),
    spec::<rivet_core::compliance::ListExports>(),
    spec::<rivet_core::compliance::GetExport>(),
    spec::<rivet_core::compliance::StartExport>(),
    spec::<rivet_core::compliance::CancelExport>(),
    spec::<rivet_core::compliance::DeleteExport>(),
    spec::<rivet_core::compliance::SetChannelRetention>(),
    spec::<rivet_core::compliance::ListHolds>(),
    spec::<rivet_core::compliance::ListHoldItems>(),
    spec::<rivet_core::compliance::CreateHold>(),
    spec::<rivet_core::compliance::UpdateHold>(),
    spec::<rivet_core::compliance::ReleaseHold>(),
    spec::<data::SetRetention>(),
    spec::<data::StartImport>(),
    spec::<data::ContinueImport>(),
    spec::<data::UploadImport>(),
    spec::<data::DownloadExport>(),
    spec::<data::CancelTransfer>(),
    // Channels and channel members
    spec::<channels::ListChannels>(),
    spec::<channels::BrowseChannels>(),
    spec::<channels::CreateChannel>(),
    spec::<channels::JoinChannel>(),
    spec::<channels::LeaveChannel>(),
    spec::<channels::OpenDirectChannel>(),
    spec::<channels::UpdateChannel>(),
    spec::<channels::ArchiveChannel>(),
    spec::<channels::UnarchiveChannel>(),
    spec::<channels::MakeChannelPrivate>(),
    spec::<channels::DeleteChannel>(),
    spec::<channels::ListChannelMembers>(),
    spec::<channels::InviteToChannel>(),
    spec::<channels::RemoveChannelMember>(),
    spec::<channels::MarkChannelRead>(),
    spec::<channels::SetChannelPreferences>(),
    // Bookmarks
    spec::<rivet_core::bookmarks::List>(),
    spec::<rivet_core::bookmarks::Add>(),
    spec::<rivet_core::bookmarks::Update>(),
    spec::<rivet_core::bookmarks::Move>(),
    spec::<rivet_core::bookmarks::Remove>(),
    // Messages, pins, saved items, and link previews
    spec::<messages::GetMessageHistory>(),
    spec::<messages::SendMessage>(),
    spec::<messages::EditMessage>(),
    spec::<messages::DeleteMessage>(),
    spec::<messages::ReactToMessage>(),
    spec::<messages::ForwardMessage>(),
    spec::<messages::GetMessageLink>(),
    spec::<messages::MarkUnreadFromMessage>(),
    spec::<messages::ListPins>(),
    spec::<messages::AddPin>(),
    spec::<messages::RemovePin>(),
    spec::<messages::ListSaved>(),
    spec::<messages::SaveMessage>(),
    spec::<messages::UpdateSaved>(),
    spec::<messages::RemoveSaved>(),
    spec::<messages::RemoveLinkPreview>(),
    // Activity
    spec::<activity::ListActivity>(),
    spec::<activity::MarkActivityRead>(),
    spec::<activity::MarkAllActivityRead>(),
    // Threads
    spec::<threads::ListThreads>(),
    spec::<threads::GetThread>(),
    spec::<threads::GetThreadMessages>(),
    spec::<threads::FollowThread>(),
    spec::<threads::UnfollowThread>(),
    spec::<threads::MarkThreadRead>(),
    // Canvases
    spec::<canvases::Open>(),
    spec::<canvases::Layout>(),
    spec::<canvases::List>(),
    spec::<canvases::Get>(),
    spec::<canvases::GetForChannel>(),
    spec::<canvases::Canvases>(),
    spec::<canvases::Create>(),
    spec::<canvases::Rename>(),
    spec::<canvases::Duplicate>(),
    spec::<canvases::Delete>(),
    spec::<canvases::Share>(),
    spec::<canvases::Apply>(),
    spec::<canvases::Comments>(),
    spec::<canvases::CommentAdd>(),
    spec::<canvases::CommentResolve>(),
    spec::<canvases::Versions>(),
    spec::<canvases::GetVersion>(),
    spec::<canvases::SaveVersion>(),
    spec::<canvases::RestoreVersion>(),
    // Files
    spec::<files::ListFiles>(),
    spec::<files::UploadFile>(),
    spec::<files::DownloadFile>(),
    spec::<files::RenameFile>(),
    spec::<files::DeleteFile>(),
    // Lists, saved views, items and discussions
    spec::<lists::Open>(),
    spec::<lists::ListTemplates>(),
    spec::<lists::Create>(),
    spec::<lists::Get>(),
    spec::<lists::List>(),
    spec::<lists::Update>(),
    spec::<lists::Archive>(),
    spec::<lists::Unarchive>(),
    spec::<lists::Delete>(),
    spec::<lists::Duplicate>(),
    spec::<lists::Share>(),
    spec::<lists::Unshare>(),
    spec::<lists::ListShares>(),
    spec::<lists::AddField>(),
    spec::<lists::UpdateField>(),
    spec::<lists::ReorderFields>(),
    spec::<lists::DeleteField>(),
    spec::<lists::AddOption>(),
    spec::<lists::UpdateOption>(),
    spec::<lists::ReorderOptions>(),
    spec::<lists::DeleteOption>(),
    spec::<lists::CreateView>(),
    spec::<lists::UpdateView>(),
    spec::<lists::DeleteView>(),
    spec::<lists::CreateItem>(),
    spec::<lists::GetItem>(),
    spec::<lists::UpdateItem>(),
    spec::<lists::MoveItem>(),
    spec::<lists::DeleteItem>(),
    spec::<lists::ListItems>(),
    spec::<lists::AddComment>(),
    spec::<lists::EditComment>(),
    spec::<lists::DeleteComment>(),
    spec::<lists::ListComments>(),
    // Reminders, scheduled messages, drafts, and sent messages
    spec::<later::ListReminders>(),
    spec::<later::CreateReminder>(),
    spec::<later::CompleteReminder>(),
    spec::<later::DeleteReminder>(),
    spec::<later::ListScheduled>(),
    spec::<later::CreateScheduled>(),
    spec::<later::EditScheduled>(),
    spec::<later::SendScheduledNow>(),
    spec::<later::CancelScheduled>(),
    spec::<later::ListDrafts>(),
    spec::<later::SetDraft>(),
    spec::<later::ClearDraft>(),
    spec::<later::ListSentMessages>(),
    // Search
    spec::<search::SearchMessages>(),
    spec::<search::SearchFiles>(),
    spec::<search::QuickSearch>(),
    // Sidebar sections
    spec::<sections::ListSections>(),
    spec::<sections::CreateSection>(),
    spec::<sections::UpdateSection>(),
    spec::<sections::UpdateBuiltInSection>(),
    spec::<sections::DeleteSection>(),
    spec::<sections::ReorderSections>(),
    spec::<sections::MoveChannelToSection>(),
    // User groups
    spec::<groups::ListGroups>(),
    spec::<groups::ListGroupMembers>(),
    spec::<groups::CreateGroup>(),
    spec::<groups::UpdateGroup>(),
    spec::<groups::SetGroupMembers>(),
    spec::<groups::DisableGroup>(),
    spec::<groups::EnableGroup>(),
    // Custom emoji
    spec::<emoji::ListEmoji>(),
    spec::<emoji::AddEmoji>(),
    spec::<emoji::AddEmojiAlias>(),
    spec::<emoji::RenameEmoji>(),
    spec::<emoji::RemoveEmoji>(),
    // Profile, presence, status, scheduled status, and do not disturb
    spec::<profile::GetProfile>(),
    spec::<profile::UpdateProfile>(),
    spec::<profile::SetPresence>(),
    spec::<profile::SetStatus>(),
    spec::<profile::ClearStatus>(),
    spec::<profile::ListScheduledStatuses>(),
    spec::<profile::ScheduleStatus>(),
    spec::<profile::EditScheduledStatus>(),
    spec::<profile::CancelScheduledStatus>(),
    spec::<profile::SetDnd>(),
    // Notification and local preferences
    spec::<preferences::GetNotifications>(),
    spec::<preferences::SetNotifications>(),
    spec::<preferences::SetChannelNotifications>(),
    spec::<preferences::GetPreferences>(),
    spec::<preferences::SetPreferences>(),
    spec::<preferences::SetMcp>(),
    // Local agent permissions and exclusions
    spec::<agents::SetPermission>(),
    spec::<agents::ClearDownloadFolder>(),
    spec::<agents::SetWorkspaceHidden>(),
    spec::<agents::SetChannelHidden>(),
    spec::<agents::TestConnection>(),
    // Workspace apps, bot tokens, and incoming webhooks
    spec::<apps::ListApps>(),
    spec::<apps::CreateApp>(),
    spec::<apps::UpdateApp>(),
    spec::<apps::SetAppEnabled>(),
    spec::<apps::ListAppTokens>(),
    spec::<apps::RevokeAppToken>(),
    spec::<apps::ListAppWebhooks>(),
    spec::<apps::RevokeAppWebhook>(),
    // Interactive messages and app dialogs
    spec::<blocks::Act>(),
    spec::<blocks::ActModal>(),
    spec::<blocks::SubmitModal>(),
    spec::<blocks::CloseModal>(),
    spec::<blocks::GetModal>(),
    spec::<blocks::Dismiss>(),
    spec::<commands::List>(),
    spec::<commands::Run>(),
    spec::<commands::OpenAppCommands>(),
    spec::<commands::ListAppCommands>(),
    spec::<commands::CreateCommand>(),
    spec::<commands::UpdateCommand>(),
    spec::<commands::DeleteCommand>(),
    spec::<commands::GetInteractions>(),
    spec::<commands::SetInteractions>(),
    // Window navigation
    spec::<window::OpenChannel>(),
    spec::<window::OpenThread>(),
    spec::<window::CloseThread>(),
    spec::<window::OpenProfile>(),
    spec::<window::CloseProfile>(),
    spec::<window::OpenPage>(),
    spec::<window::OpenChannelDetails>(),
    spec::<window::OpenPreferences>(),
    spec::<window::ToggleSidebar>(),
    spec::<window::StepChannel>(),
    spec::<window::ToggleUnreadOnly>(),
    spec::<window::OpenMessageLink>(),
];

/// Looks up one registered action in [`ACTIONS`] by its stable dotted `name`.
#[must_use]
pub fn find(name: &str) -> Option<&'static ActionSpec> {
    ACTIONS.iter().find(|entry| entry.name == name)
}

/// Runs typed action `input` on `app` and delivers its result or error to `done` on the UI thread.
///
/// For local or validation failures, `done` runs synchronously before `run` returns. For network,
/// file, or workspace-boot actions, `done` runs on the UI thread when the work finishes, or
/// immediately with an [`ActionError`] if the workspace switches, the account signs out, or the
/// window closes.
pub fn run<A: Action>(app: &mut App, input: A, done: impl FnOnce(Result<A::Output, ActionError>) + Send + 'static) {
    input.execute(app, done);
}

/// Runs the action named `name` with JSON `input` on `app`, delivering the JSON output or error to
/// `done`.
///
/// Uses [`Action::execute_external`] to keep background reads separate from page updates.
pub fn run_json(
    app: &mut App,
    name: &str,
    input: serde_json::Value,
    done: impl FnOnce(Result<serde_json::Value, ActionError>) + Send + 'static,
) {
    let Some(spec) = find(name) else {
        done(Err(ActionError::unknown_action()));
        return;
    };
    (spec.run_json)(app, input, Box::new(done));
}

/// Checks that an account is signed in, returning [`ActionErrorCode::SignedOut`] otherwise.
pub(crate) fn require_account(app: &App) -> Result<(), ActionError> {
    if app.account.is_some() { Ok(()) } else { Err(ActionError::signed_out()) }
}

/// Checks that a workspace is currently open, returning its [`WorkspaceId`].
pub(crate) fn require_workspace(app: &App) -> Result<WorkspaceId, ActionError> {
    if let Some(home) = &app.home {
        return Ok(home.store.workspace().id);
    }
    if app.account.is_none() { Err(ActionError::signed_out()) } else { Err(ActionError::no_workspace()) }
}

/// The window owns page state and read receipts. A query from an action only needs its answer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadTarget {
    /// Update the window after the page receives its answer.
    Window,
    /// Leave the visible page and read positions alone.
    Action,
}

impl ReadTarget {
    /// Sends the same request for either caller. Only a window request runs [`App::changed`].
    fn dispatch<M: Method>(self, app: &mut App, request: M, done: impl FnOnce(&mut App, Result<M::Output, ApiError>) + Send + 'static) {
        let Some(workspace) = app.home.as_ref().map(|home| home.store.workspace().id) else { return };
        // A replacement store can start its page counters at the same values as the old one.
        let deliver = move |app: &mut App, answer| {
            if app.home.as_ref().is_some_and(|home| home.store.workspace().id == workspace) {
                done(app, answer);
            }
        };
        match self {
            Self::Window => app.backend.call(request, deliver),
            Self::Action => app.backend.read(request, deliver),
        }
    }
}

/// Registers one caller for a workspace request and returns its single-use reply handler.
///
/// A missing workspace fails the caller immediately. The tracker also answers if the session ends
/// before the backend can deliver the reply.
fn workspace_callback<T: Send + 'static>(
    app: &mut App,
    done: impl FnOnce(Result<T, ActionError>) + Send + 'static,
) -> Option<impl FnOnce(&mut App, Result<T, ApiError>) + Send + 'static> {
    let workspace = match require_workspace(app) {
        Ok(id) => id,
        Err(error) => {
            done(Err(error));
            return None;
        }
    };
    let (id, completion) = app.actions.register(Some(workspace), done);
    // Move the guard into the callback so cancellation and delivery share one result slot.
    Some(move |app: &mut App, answer: Result<T, ApiError>| {
        app.actions.finish(id);
        completion.resolve(answer.map_err(ActionError::from));
    })
}

/// Shares the desktop session and access checks without applying an answer to any page.
fn read_workspace<M: Method>(app: &mut App, request: M, done: impl FnOnce(Result<M::Output, ActionError>) + Send + 'static) {
    call_workspace_api(app, request, |_, answer| answer.map_err(ActionError::from), done);
}

/// Checks the workspace again on delivery without calling `App::changed`.
pub(crate) fn call_workspace_api<M, T>(
    app: &mut App,
    request: M,
    apply: impl FnOnce(&mut App, Result<M::Output, ApiError>) -> Result<T, ActionError> + Send + 'static,
    done: impl FnOnce(Result<T, ActionError>) + Send + 'static,
) where
    M: Method,
    T: Send + 'static,
{
    let workspace = match require_workspace(app) {
        Ok(id) => id,
        Err(error) => {
            done(Err(error));
            return;
        }
    };
    let (id, completion) = app.actions.register(Some(workspace), done);
    app.backend.read(request, move |app, answer| {
        if app.home.as_ref().is_none_or(|home| home.store.workspace().id != workspace) {
            app.actions.finish(id);
            completion.resolve(Err(ActionError::workspace_changed()));
            return;
        }
        let outcome = apply(app, answer);
        app.actions.finish(id);
        completion.resolve(outcome);
    });
}
