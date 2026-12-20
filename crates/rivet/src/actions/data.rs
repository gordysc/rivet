//! Workspace data actions. Only the desktop forms can supply a Slack credential.

use std::path::PathBuf;

use rivet_client::{Api, download, upload};
use rivet_core::account::Secret;
use rivet_core::admin::UpdateWorkspaceSettings;
use rivet_core::compliance::{self, RetentionPolicy};
use rivet_core::imports::{self, WorkspaceImport};
use rivet_core::workspace::{Role, Workspace};
use rivet_core::{AccountId, ApiError, Empty, ExportId, ImportId, Method, WorkspaceId};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use uuid::Uuid;

use super::{Action, ActionError, Effect, ReadTarget, require_workspace, workspace_callback};
use crate::app::App;
use crate::files::downloads_dir;

/// Admin data API requests that carry no credentials and map one-to-one to a registered action.
pub(crate) trait DataRequest: Method {
    /// Minimum workspace role allowed to send this request.
    const ROLE: Role;
    /// Whether only people with that role may see the answer.
    ///
    /// False for a change that can lower the caller's own role and gives back only a public profile.
    /// The caller must still learn that the change was made.
    const PRIVATE: bool = true;
}

/// Checks local permissions before opening a file or sending a request. The server checks them again.
pub(super) fn permitted(app: &App, role: Role) -> Result<(), ActionError> {
    require_workspace(app)?;
    permitted_api(app, role).map_err(ActionError::from)
}

/// Same local access check as [`permitted`], returning an [`ApiError`] for shared dispatch paths.
fn permitted_api(app: &App, role: Role) -> Result<(), ApiError> {
    if app.home.as_ref().is_some_and(|h| crate::workspace_settings::allowed(h, app.now) && h.store.me().role >= role) {
        Ok(())
    } else {
        Err(ApiError::forbidden("You do not have permission to manage this data. Contact a workspace owner."))
    }
}

/// Runs one admin data API call after checking workspace access before sending and again on delivery.
pub(super) fn dispatch_checked<M: Method>(
    app: &mut App,
    role: Role,
    target: ReadTarget,
    request: M,
    done: impl FnOnce(&mut App, Result<M::Output, ApiError>) + Send + 'static,
) {
    if let Err(error) = permitted_api(app, role) {
        return done(app, Err(error));
    }
    // An owner or admin can lose access before a pending answer reaches the window.
    let current_role = app.home.as_ref().map(|h| h.store.me().role);
    target.dispatch(app, request, move |app, answer| {
        if permitted_api(app, role).is_ok() && current_role == app.home.as_ref().map(|h| h.store.me().role) {
            done(app, answer);
        } else {
            done(app, Err(ApiError::forbidden("Your workspace permissions changed. Check your access and try again.")));
        }
    });
}

/// Sends a registered admin data request through the shared permission checks.
pub(crate) fn dispatch_request<M: DataRequest>(
    app: &mut App,
    request: M,
    target: ReadTarget,
    done: impl FnOnce(&mut App, Result<M::Output, ApiError>) + Send + 'static,
) {
    if M::PRIVATE {
        dispatch_checked(app, M::ROLE, target, request, done);
    } else if let Err(error) = permitted_api(app, M::ROLE) {
        done(app, Err(error));
    } else {
        target.dispatch(app, request, done);
    }
}

/// Uses the exact API types whenever neither side of the call contains a credential.
macro_rules! action {
    ($input:ty, $name:literal, $effect:ident, $role:ident, $description:literal $(, PRIVATE = $private:literal)?) => {
        impl DataRequest for $input {
            const ROLE: Role = Role::$role;
            $(const PRIVATE: bool = $private;)?
        }

        impl Action for $input {
            const NAME: &'static str = $name;
            const DESCRIPTION: &'static str = $description;
            const EFFECT: Effect = Effect::$effect;
            type Output = <$input as Method>::Output;

            fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
                if let Err(error) = permitted(app, Self::ROLE) {
                    return done(Err(error));
                }
                if let Some(reply) = workspace_callback(app, done) {
                    dispatch_request(app, self, ReadTarget::Action, reply);
                }
            }
        }
    };
}
// `admin.rs` registers its requests in the same way.
pub(super) use action;

action!(imports::ListImports, "imports.list", Read, Owner, "List Slack imports in this workspace.");
action!(imports::GetImport, "imports.get", Read, Owner, "Read import progress and the check or final report.");
action!(imports::CheckImport, "imports.check", Write, Owner, "Check an uploaded archive and save the report.");
action!(imports::StopImport, "imports.stop", Write, Owner, "Pause a Slack import at its saved position.");
action!(imports::DeleteImport, "imports.delete", Destroy, Owner, "Delete an inactive import record and its ZIP.");
action!(compliance::ListExports, "exports.list", Read, Admin, "List available workspace exports.");
action!(compliance::GetExport, "exports.get", Read, Admin, "Read the progress of a workspace export.");
action!(compliance::StartExport, "exports.start", Access, Admin, "Request a Slack-compatible workspace ZIP.");
action!(compliance::CancelExport, "exports.cancel", Destroy, Admin, "Cancel an export and discard its partial archive.");
action!(compliance::DeleteExport, "exports.delete", Destroy, Admin, "Delete an export record and its ZIP.");
action!(
    compliance::SetChannelRetention,
    "channels.set_retention",
    Destroy,
    Admin,
    "Set or clear a channel retention rule. Cleanup can permanently delete messages and files."
);
action!(compliance::ListHolds, "holds.list", Read, Owner, "List workspace legal holds.");
action!(compliance::ListHoldItems, "holds.items", Read, Owner, "Read preserved messages and file details for a hold.");
action!(compliance::CreateHold, "holds.create", Write, Owner, "Preserve content for a member or channel.");
action!(compliance::UpdateHold, "holds.update", Write, Owner, "Change the name or reason for an active hold.");
action!(compliance::ReleaseHold, "holds.release", Destroy, Owner, "Release a hold and delete copies that no other hold protects.");

/// Changes only the default retention policy.
#[derive(Serialize, Deserialize, schemars::JsonSchema)]
pub struct SetRetention {
    /// Channels with their own rule keep that rule.
    pub retention: RetentionPolicy,
}

/// Sends a workspace default retention change through the shared validation and access checks.
pub(crate) fn dispatch_set_retention(
    app: &mut App,
    input: SetRetention,
    target: ReadTarget,
    done: impl FnOnce(&mut App, Result<Workspace, ApiError>) + Send + 'static,
) {
    let retention = match input.retention.validate() {
        Ok(policy) => policy,
        Err(error) => return done(app, Err(error)),
    };
    dispatch_checked(app, Role::Admin, target, UpdateWorkspaceSettings { message_retention: Some(retention), ..Default::default() }, done);
}

impl Action for SetRetention {
    const NAME: &'static str = "workspaces.set_retention";
    const DESCRIPTION: &'static str = "Set default retention. Cleanup can permanently delete messages and files.";
    const EFFECT: Effect = Effect::Destroy;
    type Output = Workspace;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = permitted(app, Role::Admin) {
            return done(Err(error));
        }
        if let Some(reply) = workspace_callback(app, done) {
            dispatch_set_retention(app, self, ReadTarget::Action, reply);
        }
    }
}

/// Starts an import without passing Slack credentials through automation.
#[derive(Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StartImport {
    /// Checked archive to import.
    pub import: ImportId,
    /// Fetch remote files that Slack serves without authentication.
    #[serde(default)]
    pub download_files: bool,
    /// Override the Slack team ID used to skip duplicates.
    #[serde(default)]
    pub source_team: Option<String>,
    /// Create unlinked profiles when a matching member has an unverified email.
    #[serde(default)]
    pub skip_unverified_matches: bool,
}

/// Sends `imports.start` through the shared permission checks, accepting an optional UI token.
pub(crate) fn dispatch_start_import(
    app: &mut App,
    input: StartImport,
    slack_token: Option<Secret>,
    target: ReadTarget,
    done: impl FnOnce(&mut App, Result<WorkspaceImport, ApiError>) + Send + 'static,
) {
    dispatch_checked(
        app,
        Role::Owner,
        target,
        imports::StartImport {
            import: input.import,
            download_files: input.download_files,
            source_team: input.source_team,
            skip_unverified_matches: input.skip_unverified_matches,
            slack_token,
        },
        done,
    );
}

impl Action for StartImport {
    const NAME: &'static str = "imports.start";
    const DESCRIPTION: &'static str = "Import Slack people, conversations, messages and files into the workspace.";
    const EFFECT: Effect = Effect::Access;
    type Output = WorkspaceImport;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = permitted(app, Role::Owner) {
            return done(Err(error));
        }
        if let Some(reply) = workspace_callback(app, done) {
            dispatch_start_import(app, self, None, ReadTarget::Action, reply);
        }
    }
}

/// Continues with the credential already stored by the server, if any.
#[derive(Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContinueImport {
    /// A stopped or failed import.
    pub import: ImportId,
}

/// Sends `imports.continue` through the shared permission checks, accepting an optional UI token.
pub(crate) fn dispatch_continue_import(
    app: &mut App,
    input: ContinueImport,
    slack_token: Option<Secret>,
    target: ReadTarget,
    done: impl FnOnce(&mut App, Result<WorkspaceImport, ApiError>) + Send + 'static,
) {
    dispatch_checked(app, Role::Owner, target, imports::ContinueImport { import: input.import, slack_token }, done);
}

impl Action for ContinueImport {
    const NAME: &'static str = "imports.continue";
    const DESCRIPTION: &'static str = "Resume an import from its saved position.";
    const EFFECT: Effect = Effect::Access;
    type Output = WorkspaceImport;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = permitted(app, Role::Owner) {
            return done(Err(error));
        }
        if let Some(reply) = workspace_callback(app, done) {
            dispatch_continue_import(app, self, None, ReadTarget::Action, reply);
        }
    }
}

/// Uploads an archive without starting the import.
#[derive(Serialize, Deserialize, schemars::JsonSchema)]
pub struct UploadImport {
    /// Local path to a Slack export ZIP.
    pub path: String,
}

impl Action for UploadImport {
    const NAME: &'static str = "imports.upload";
    const DESCRIPTION: &'static str = "Upload a local Slack ZIP for review.";
    const EFFECT: Effect = Effect::Write;
    type Output = WorkspaceImport;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = permitted(app, Role::Owner) {
            return done(Err(error));
        }
        if let Some(reply) = workspace_callback(app, done) {
            upload_zip(app, self.path.into(), move |app, outcome| reply(app, outcome.into_api_result()));
        }
    }
}

/// Saves one export without exposing the short-lived link to the caller.
#[derive(Serialize, Deserialize, schemars::JsonSchema)]
pub struct DownloadExport {
    /// A ready export in this workspace.
    pub export: ExportId,
}

impl Action for DownloadExport {
    const NAME: &'static str = "exports.download";
    const DESCRIPTION: &'static str = "Save an export in the Downloads folder and return its local path.";
    const EFFECT: Effect = Effect::Write;
    type Output = String;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = permitted(app, Role::Admin) {
            return done(Err(error));
        }
        if let Some(reply) = workspace_callback(app, done) {
            download_zip(app, self.export, move |app, outcome| reply(app, outcome.into_api_result()));
        }
    }
}

/// Cancels the current local ZIP transfer.
#[derive(Serialize, Deserialize, schemars::JsonSchema)]
pub struct CancelTransfer {}

/// Stops the active archive transfer after checking workspace admin access.
pub(crate) fn dispatch_cancel_transfer(app: &mut App) -> Result<(), ActionError> {
    permitted(app, Role::Admin)?;
    app.cancel_archive();
    Ok(())
}

impl Action for CancelTransfer {
    const NAME: &'static str = "archives.cancel_transfer";
    const DESCRIPTION: &'static str = "Stop the local ZIP upload or download.";
    const EFFECT: Effect = Effect::Write;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        done(dispatch_cancel_transfer(app).map(|()| Empty {}));
    }
}

/// Outcome of a local ZIP upload or download, separating failures from cancellation and session changes.
pub(crate) enum TransferOutcome<T> {
    /// The transfer completed in the same workspace and account.
    Done(T),
    /// The transfer failed while the same workspace, account and role remained active.
    Failed(ApiError),
    /// The person cancelled the transfer themselves.
    Cancelled,
    /// The workspace, account or access changed before the transfer finished.
    Stale,
}

impl<T> TransferOutcome<T> {
    /// Converts a transfer outcome into an API result for action callers.
    fn into_api_result(self) -> Result<T, ApiError> {
        match self {
            Self::Done(value) => Ok(value),
            Self::Failed(error) => Err(error),
            Self::Cancelled => Err(ApiError::invalid("The transfer stopped.")),
            Self::Stale => Err(ApiError::forbidden("Your workspace permissions changed. Check your access and try again.")),
        }
    }
}

/// A transfer belongs to the open workspace. Dropping its receiver stops the worker.
pub(crate) struct Transfer {
    /// Distinguishes a late answer from a new attempt.
    id: Uuid,
    /// Uploads have no server ID until they finish.
    pub export: Option<ExportId>,
    /// Latest byte counts. The window reads these on its regular clock tick.
    pub progress: watch::Receiver<(u64, u64)>,
    /// Discard the transfer if the person loses privileges.
    pub role: Role,
}

impl Transfer {
    /// A fixed byte count for the upload scene. No worker opens a file.
    pub(crate) fn example(role: Role) -> Self {
        let (_, progress) = watch::channel((38_000_000, 72_600_000));
        Self { id: Uuid::nil(), export: None, progress, role }
    }
}

impl App {
    /// Dropping the only receiver wakes the cancellation branch in the worker.
    pub(crate) fn cancel_archive(&mut self) {
        if let Some(home) = &mut self.home {
            home.archive = None;
        }
    }
}

/// Returns `true` when the same account, workspace and active admin role are still open.
fn same_transfer_session(app: &App, account: AccountId, workspace: WorkspaceId, role: Role) -> bool {
    app.account.as_ref().is_some_and(|a| a.id == account)
        && app.home.as_ref().is_some_and(|h| {
            h.store.workspace().id == workspace && h.store.me().role == role && crate::workspace_settings::allowed(h, app.now)
        })
}

/// Classifies a completed transfer so stale or cancelled answers never raise an error notice.
fn finish_transfer<T>(
    app: &mut App,
    account: AccountId,
    workspace: WorkspaceId,
    role: Role,
    id: Uuid,
    answer: Result<T, ApiError>,
) -> TransferOutcome<T> {
    if !same_transfer_session(app, account, workspace, role) {
        if let Some(home) = &mut app.home
            && home.archive.as_ref().is_some_and(|t| t.id == id)
        {
            home.archive = None;
        }
        return TransferOutcome::Stale;
    }
    if let Some(home) = &mut app.home
        && home.archive.as_ref().is_some_and(|t| t.id == id)
    {
        home.archive = None;
        match answer {
            Ok(value) => TransferOutcome::Done(value),
            Err(error) => TransferOutcome::Failed(error),
        }
    } else {
        TransferOutcome::Cancelled
    }
}

/// Runs one cancellable ZIP transfer per workspace and checks its identity before delivery.
fn transfer<T, F>(
    app: &mut App,
    export: Option<ExportId>,
    work: impl FnOnce(Api, watch::Sender<(u64, u64)>) -> F + Send + 'static,
    done: impl FnOnce(&mut App, TransferOutcome<T>) + Send + 'static,
) where
    T: DeserializeOwned + Send + 'static,
    F: Future<Output = Result<T, ApiError>> + Send + 'static,
{
    let required = if export.is_some() { Role::Admin } else { Role::Owner };
    if let Err(error) = permitted_api(app, required) {
        return done(app, TransferOutcome::Failed(error));
    }
    if !app.backend.can_transfer() {
        return done(app, TransferOutcome::Failed(ApiError::invalid("Reconnect to transfer the archive.")));
    }
    let (Some(account), Some(home)) = (app.account.as_ref().map(|a| a.id), &mut app.home) else {
        return done(app, TransferOutcome::Failed(ApiError::invalid("Reconnect to transfer the archive.")));
    };
    if home.archive.is_some() {
        return done(app, TransferOutcome::Failed(ApiError::invalid("Wait for the current ZIP transfer or cancel it.")));
    }
    let workspace = home.store.workspace().id;
    let role = home.store.me().role;
    let id = Uuid::new_v4();
    let (tx, progress) = watch::channel((0, 0));
    home.archive = Some(Transfer { id, export, progress, role });
    app.backend.spawn_archive(
        export,
        move |api| async move {
            tokio::select! {
                biased;
                () = tx.closed() => Err(ApiError::invalid("The transfer stopped.")),
                answer = work(api, tx.clone()) => answer,
            }
        },
        move |app, answer| {
            let outcome = finish_transfer(app, account, workspace, role, id, answer);
            done(app, outcome);
        },
    );
}

/// Both the native picker and the upload action stream the chosen file.
pub(crate) fn upload_zip(app: &mut App, path: PathBuf, done: impl FnOnce(&mut App, TransferOutcome<WorkspaceImport>) + Send + 'static) {
    transfer(
        app,
        None,
        move |api, tx| async move {
            upload::upload_import(api, path, move |p| {
                tx.send_replace((p.sent, p.total));
            })
            .await
        },
        done,
    );
}

/// Requests a fresh link for each download. Only the final local path reaches the caller.
pub(crate) fn download_zip(app: &mut App, export: ExportId, done: impl FnOnce(&mut App, TransferOutcome<String>) + Send + 'static) {
    if let Err(error) = permitted_api(app, Role::Admin) {
        return done(app, TransferOutcome::Failed(error));
    }
    let (Some(account), Some(home)) = (app.account.as_ref().map(|a| a.id), &app.home) else {
        return done(app, TransferOutcome::Failed(ApiError::invalid("Reconnect to transfer the archive.")));
    };
    if home.archive.is_some() {
        return done(app, TransferOutcome::Failed(ApiError::invalid("Wait for the current ZIP transfer or cancel it.")));
    }
    let workspace = home.store.workspace().id;
    let role = home.store.me().role;
    app.backend.call(compliance::DownloadExport { export }, move |app, answer| {
        if !same_transfer_session(app, account, workspace, role) {
            return done(app, TransferOutcome::Stale);
        }
        let link = match answer {
            Ok(link) => link,
            Err(error) => return done(app, TransferOutcome::Failed(error)),
        };
        transfer(
            app,
            Some(export),
            move |api, tx| async move {
                let path = download::download_export(api, export, link, downloads_dir(), move |p| {
                    tx.send_replace((p.received, p.total.unwrap_or_default()));
                })
                .await?;
                Ok(path.to_string_lossy().into_owned())
            },
            done,
        );
    });
}
