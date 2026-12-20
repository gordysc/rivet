//! Workspace data actions. Only the desktop forms can supply a Slack credential.

use std::path::PathBuf;

use rivet_client::{Api, download, upload};
use rivet_core::admin::UpdateWorkspaceSettings;
use rivet_core::compliance::{self, RetentionPolicy};
use rivet_core::imports::{self, WorkspaceImport};
use rivet_core::workspace::{Role, Workspace};
use rivet_core::{ApiError, Empty, ExportId, ImportId, Method};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use uuid::Uuid;

use super::{Action, ActionError, Effect, require_workspace, workspace_callback};
use crate::app::App;
use crate::files::downloads_dir;

/// Checks local permissions before opening a file. The server checks them again on every request.
fn permitted(app: &App, role: Role) -> Result<(), ActionError> {
    require_workspace(app)?;
    if app.home.as_ref().is_some_and(|h| crate::workspace_settings::allowed(h, app.now) && h.store.me().role >= role) {
        Ok(())
    } else {
        Err(ApiError::forbidden("You do not have permission to manage this data. Contact a workspace owner.").into())
    }
}

/// Uses the exact API types whenever neither side of the call contains a credential.
macro_rules! action {
    ($input:ty, $name:literal, $effect:ident, $role:ident, $description:literal) => {
        impl Action for $input {
            const NAME: &'static str = $name;
            const DESCRIPTION: &'static str = $description;
            const EFFECT: Effect = Effect::$effect;
            type Output = <$input as Method>::Output;

            fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
                if let Err(error) = permitted(app, Role::$role) {
                    return done(Err(error));
                }
                if let Some(reply) = workspace_callback(app, done) {
                    // An owner can lose access before a pending answer reaches the window.
                    let role = app.home.as_ref().map(|h| h.store.me().role);
                    app.backend.query(self, move |app, answer| {
                        if permitted(app, Role::$role).is_ok() && role == app.home.as_ref().map(|h| h.store.me().role) {
                            reply(app, answer);
                        } else {
                            reply(app, Err(ApiError::forbidden("Your workspace permissions changed. Check your access and try again.")));
                        }
                    });
                }
            }
        }
    };
}

action!(imports::ListImports, "imports.list", Read, Owner, "List Slack imports in this workspace.");
action!(imports::GetImport, "imports.get", Read, Owner, "Read import progress and the check or final report.");
action!(imports::CheckImport, "imports.check", Write, Owner, "Check an uploaded archive and save the report.");
action!(imports::StopImport, "imports.stop", Write, Owner, "Pause a Slack import at its saved position.");
action!(imports::DeleteImport, "imports.delete", Destroy, Owner, "Delete an inactive import record and its ZIP.");
action!(compliance::ListExports, "exports.list", Read, Admin, "List available workspace exports.");
action!(compliance::GetExport, "exports.get", Read, Admin, "Read the progress of a workspace export.");
action!(compliance::StartExport, "exports.start", Write, Admin, "Request a Slack-compatible workspace ZIP.");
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
            app.backend.call(UpdateWorkspaceSettings { message_retention: Some(self.retention), ..Default::default() }, reply);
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

impl Action for StartImport {
    const NAME: &'static str = "imports.start";
    const DESCRIPTION: &'static str = "Import Slack people, conversations, messages and files into the workspace.";
    const EFFECT: Effect = Effect::Write;
    type Output = WorkspaceImport;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = permitted(app, Role::Owner) {
            return done(Err(error));
        }
        if let Some(reply) = workspace_callback(app, done) {
            app.backend.call(
                imports::StartImport {
                    import: self.import,
                    download_files: self.download_files,
                    source_team: self.source_team,
                    skip_unverified_matches: self.skip_unverified_matches,
                    slack_token: None,
                },
                reply,
            );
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

impl Action for ContinueImport {
    const NAME: &'static str = "imports.continue";
    const DESCRIPTION: &'static str = "Resume an import from its saved position.";
    const EFFECT: Effect = Effect::Write;
    type Output = WorkspaceImport;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = permitted(app, Role::Owner) {
            return done(Err(error));
        }
        if let Some(reply) = workspace_callback(app, done) {
            app.backend.call(imports::ContinueImport { import: self.import, slack_token: None }, reply);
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
        if let Some(reply) = workspace_callback(app, done) {
            upload_zip(app, self.path.into(), reply);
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
        if let Some(reply) = workspace_callback(app, done) {
            download_zip(app, self.export, reply);
        }
    }
}

/// Cancels the current local ZIP transfer.
#[derive(Serialize, Deserialize, schemars::JsonSchema)]
pub struct CancelTransfer {}

impl Action for CancelTransfer {
    const NAME: &'static str = "archives.cancel_transfer";
    const DESCRIPTION: &'static str = "Stop the local ZIP upload or download.";
    const EFFECT: Effect = Effect::Write;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = permitted(app, Role::Admin) {
            return done(Err(error));
        }
        app.cancel_archive();
        done(Ok(Empty {}));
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

/// Runs one cancellable ZIP transfer per workspace and checks its identity before delivery.
fn transfer<T: Send + 'static, F: Future<Output = Result<T, ApiError>> + Send + 'static>(
    app: &mut App,
    export: Option<ExportId>,
    work: impl FnOnce(Api, watch::Sender<(u64, u64)>) -> F + Send + 'static,
    done: impl FnOnce(&mut App, Result<T, ApiError>) + Send + 'static,
) {
    let role = if export.is_some() { Role::Admin } else { Role::Owner };
    if permitted(app, role).is_err() {
        return done(app, Err(ApiError::forbidden("You cannot transfer this archive.")));
    }
    let (Some(home), Some(api)) = (&mut app.home, app.backend.api().cloned()) else {
        return done(app, Err(ApiError::invalid("Reconnect to transfer the archive.")));
    };
    if home.archive.is_some() {
        return done(app, Err(ApiError::invalid("Wait for the current ZIP transfer or cancel it.")));
    }
    let id = Uuid::new_v4();
    let (tx, progress) = watch::channel((0, 0));
    home.archive = Some(Transfer { id, export, progress, role: home.store.me().role });
    app.backend.spawn(
        async move {
            tokio::select! {
                biased;
                () = tx.closed() => Err(ApiError::invalid("The transfer stopped.")),
                answer = work(api, tx.clone()) => answer,
            }
        },
        move |app, answer| {
            if let Some(home) = &mut app.home
                && home.archive.as_ref().is_some_and(|t| t.id == id)
            {
                home.archive = None;
                done(app, answer);
            } else {
                done(app, Err(ApiError::invalid("The transfer stopped.")));
            }
        },
    );
}

/// Both the native picker and the upload action stream the chosen file.
pub(crate) fn upload_zip(app: &mut App, path: PathBuf, done: impl FnOnce(&mut App, Result<WorkspaceImport, ApiError>) + Send + 'static) {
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
pub(crate) fn download_zip(app: &mut App, export: ExportId, done: impl FnOnce(&mut App, Result<String, ApiError>) + Send + 'static) {
    if permitted(app, Role::Admin).is_err() {
        return done(app, Err(ApiError::forbidden("You cannot download this archive.")));
    }
    app.backend.call(compliance::DownloadExport { export }, move |app, answer| {
        let link = match answer {
            Ok(link) => link,
            Err(error) => return done(app, Err(error)),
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
