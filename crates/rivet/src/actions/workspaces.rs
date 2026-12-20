//! Actions for workspaces and workspace members.

use rivet_core::member::Member;
use rivet_core::workspace::{Boot, Create, Role, Workspace, WorkspaceEntry};
use rivet_core::{ApiError, Empty, ErrorCode, MemberId, WorkspaceId};
use serde::{Deserialize, Serialize};

use crate::actions::no_secret::impl_no_secret;
use crate::actions::{Action, ActionError, Effect, require_account, require_workspace};
use crate::app::{App, Connection};
use crate::find::{RoleFilter, filter_people};

/// Lists the signed-in account's workspaces and which one is currently open.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListWorkspaces {}
impl_no_secret!(ListWorkspaces {});

/// Workspaces available to the signed-in account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListWorkspacesOutput {
    /// Currently open workspace ID, or `None` when on the workspace chooser.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<WorkspaceId>,
    /// Every workspace the signed-in account belongs to.
    pub workspaces: Vec<WorkspaceEntry>,
}
impl_no_secret!(ListWorkspacesOutput { current, workspaces });

impl Action for ListWorkspaces {
    const NAME: &'static str = "workspaces.list";
    const DESCRIPTION: &'static str = "List the workspaces available to the signed-in account.";
    const EFFECT: Effect = Effect::Read;
    type Output = ListWorkspacesOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = require_account(app) {
            done(Err(error));
            return;
        }
        let current = app.home.as_ref().map(|home| home.store.workspace().id);
        done(Ok(ListWorkspacesOutput { current, workspaces: app.workspaces.clone() }));
    }
}

/// Reads metadata and current member state for the open workspace.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CurrentWorkspace {}
impl_no_secret!(CurrentWorkspace {});

/// Snapshot of the currently open workspace and signed-in member.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CurrentWorkspaceOutput {
    /// Open workspace metadata and policies.
    pub workspace: Workspace,
    /// Signed-in member's profile and role in this workspace.
    pub me: Member,
    /// Whether the signed-in member is manually set to away.
    pub away: bool,
    /// Whether the live gateway connection is currently online.
    pub online: bool,
}
impl_no_secret!(CurrentWorkspaceOutput { workspace, me, away, online });

impl Action for CurrentWorkspace {
    const NAME: &'static str = "workspaces.current";
    const DESCRIPTION: &'static str = "Read metadata and current member details for the open workspace.";
    const EFFECT: Effect = Effect::Read;
    type Output = CurrentWorkspaceOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = require_workspace(app) {
            done(Err(error));
            return;
        }
        let Some(home) = &app.home else {
            done(Err(ActionError::no_workspace()));
            return;
        };
        done(Ok(CurrentWorkspaceOutput {
            workspace: home.store.workspace().clone(),
            me: home.store.me().clone(),
            away: home.store.away(),
            online: home.connection == Connection::Online,
        }));
    }
}

/// Creates a new workspace for the signed-in account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CreateWorkspace {
    /// Display name for the new workspace.
    pub name: String,
    /// Optional organisation ID; when `None`, the server creates a new organisation.
    #[serde(default)]
    pub org_id: Option<rivet_core::OrgId>,
}
impl_no_secret!(CreateWorkspace { name, org_id });

impl Action for CreateWorkspace {
    const NAME: &'static str = "workspaces.create";
    const DESCRIPTION: &'static str = "Create a new workspace for the signed-in account.";
    const EFFECT: Effect = Effect::Write;
    type Output = WorkspaceEntry;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = require_account(app) {
            done(Err(error));
            return;
        }
        let name = self.name.trim().to_owned();
        if name.is_empty() {
            done(Err(ActionError::invalid("Give the workspace a name.")));
            return;
        }
        let (id, completion) = app.actions.register(None, done);
        dispatch_create(app, Create { name, org_id: self.org_id }, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Switches the window to workspace `workspace` after booting it from the server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OpenWorkspace {
    /// Workspace ID to open in the window.
    pub workspace: WorkspaceId,
}
impl_no_secret!(OpenWorkspace { workspace });

/// Summary returned once a workspace finishes booting and opens in the window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OpenWorkspaceOutput {
    /// Opened workspace metadata.
    pub workspace: Workspace,
    /// Signed-in member's ID in the opened workspace.
    pub me: MemberId,
}
impl_no_secret!(OpenWorkspaceOutput { workspace, me });

impl Action for OpenWorkspace {
    const NAME: &'static str = "workspaces.open";
    const DESCRIPTION: &'static str = "Switch the window to another workspace.";
    const EFFECT: Effect = Effect::Window;
    type Output = OpenWorkspaceOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = require_account(app) {
            done(Err(error));
            return;
        }
        let (id, completion) = app.actions.register(None, done);
        dispatch_open(app, self.workspace, false, Some(id), move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer);
        });
    }
}

/// Returns the window to the workspace chooser without signing out.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LeaveWorkspaceView {}
impl_no_secret!(LeaveWorkspaceView {});

impl Action for LeaveWorkspaceView {
    const NAME: &'static str = "workspaces.leave_view";
    const DESCRIPTION: &'static str = "Close the current workspace view and return to the workspace chooser.";
    const EFFECT: Effect = Effect::Window;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = require_account(app) {
            done(Err(error));
            return;
        }
        app.leave_workspace();
        done(Ok(Empty {}));
    }
}

/// Lists people and apps in the open workspace, matching the People directory.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListMembers {
    /// Optional search text matched against display name, full name, title, and status.
    #[serde(default)]
    pub query: String,
    /// Optional role filter (`owner`, `admin`, `member`, or `guest`).
    #[serde(default)]
    pub role: Option<Role>,
    /// Include deactivated and expired members when `true`.
    #[serde(default)]
    pub include_deactivated: bool,
    /// Include workspace bot users when `true` (defaults to `true`).
    #[serde(default)]
    pub include_bots: Option<bool>,
}
impl_no_secret!(ListMembers { query, role, include_deactivated, include_bots });

/// One member entry returned by [`ListMembers`] and [`GetMember`], including live presence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MemberView {
    /// Member profile, role, and active status fields.
    pub member: Member,
    /// Whether this member is currently active on the gateway.
    pub active: bool,
    /// Whether notifications are currently paused for this member at the app's clock time.
    pub paused: bool,
}
impl_no_secret!(MemberView { member, active, paused });

/// Matching workspace members returned by [`ListMembers`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListMembersOutput {
    /// Members matching the query and filters, sorted by display name.
    pub members: Vec<MemberView>,
}
impl_no_secret!(ListMembersOutput { members });

impl Action for ListMembers {
    const NAME: &'static str = "members.list";
    const DESCRIPTION: &'static str = "List people and apps in the open workspace with presence.";
    const EFFECT: Effect = Effect::Read;
    type Output = ListMembersOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = require_workspace(app) {
            done(Err(error));
            return;
        }
        let Some(home) = &app.home else {
            done(Err(ActionError::no_workspace()));
            return;
        };
        let include_bots = self.include_bots.unwrap_or(true);
        let members: Vec<MemberView> = if self.include_deactivated {
            let mut list: Vec<&Member> = home
                .store
                .members()
                .filter(|m| include_bots || !m.bot)
                .filter(|m| self.role.is_none_or(|role| m.role == role))
                .filter(|m| {
                    if self.query.trim().is_empty() {
                        return true;
                    }
                    let q = crate::find::fold_text(self.query.trim());
                    crate::find::match_rank(&q, &m.display_name).is_some()
                        || crate::find::match_rank(&q, &m.full_name).is_some()
                        || crate::find::match_rank(&q, &m.title).is_some()
                })
                .collect();
            list.sort_by(|a, b| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()).then_with(|| a.id.cmp(&b.id)));
            list.into_iter()
                .map(|m| MemberView { member: m.clone(), active: home.store.is_active(m.id), paused: m.is_paused(app.now) })
                .collect()
        } else {
            let role_filter = match self.role {
                None => RoleFilter::All,
                Some(Role::Owner | Role::Admin) => RoleFilter::Admin,
                Some(Role::Member) => RoleFilter::Member,
                Some(Role::Guest) => RoleFilter::Guest,
            };
            filter_people(home.store.members(), &self.query, role_filter, app.now)
                .into_iter()
                .filter(|m| include_bots || !m.bot)
                .filter(|m| self.role.is_none_or(|role| m.role == role))
                .map(|m| MemberView { member: m.clone(), active: home.store.is_active(m.id), paused: m.is_paused(app.now) })
                .collect()
        };
        done(Ok(ListMembersOutput { members }));
    }
}

/// Reads one workspace member's profile and presence by ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GetMember {
    /// Member ID to look up in the open workspace.
    pub member: MemberId,
}
impl_no_secret!(GetMember { member });

impl Action for GetMember {
    const NAME: &'static str = "members.get";
    const DESCRIPTION: &'static str = "Read one workspace member's profile and presence by ID.";
    const EFFECT: Effect = Effect::Read;
    type Output = MemberView;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = require_workspace(app) {
            done(Err(error));
            return;
        }
        let Some(home) = &app.home else {
            done(Err(ActionError::no_workspace()));
            return;
        };
        let Some(member) = home.store.member(self.member) else {
            done(Err(ActionError::not_found("That member wasn't found in this workspace.")));
            return;
        };
        done(Ok(MemberView { member: member.clone(), active: home.store.is_active(member.id), paused: member.is_paused(app.now) }));
    }
}

/// Shared path for `workspaces.create`: sends the request, appends the new workspace to
/// [`App::workspaces`], and delivers the answer to `on_done`.
pub(crate) fn dispatch_create(
    app: &mut App,
    request: Create,
    on_done: impl FnOnce(&mut App, Result<WorkspaceEntry, ApiError>) + Send + 'static,
) {
    app.backend.call(request, move |app, answer| {
        if let Ok(entry) = &answer
            && app.workspaces.iter().all(|known| known.workspace.id != entry.workspace.id)
        {
            app.workspaces.push(entry.clone());
        }
        on_done(app, answer);
    });
}

/// Shared path for opening `workspace`: loads from the encrypted disk cache first when
/// available, or falls back to `workspaces.boot` without disturbing the currently open workspace
/// until it succeeds.
///
/// Guarantees `on_done` runs at most once: on disk cache hit, on server boot completion or error,
/// or with [`ActionError::workspace_changed`] if a newer workspace switch replaces this attempt.
pub(crate) fn dispatch_open(
    app: &mut App,
    id: WorkspaceId,
    ui_feedback: bool,
    action_id: Option<u64>,
    on_done: impl FnOnce(&mut App, Result<OpenWorkspaceOutput, ActionError>) + Send + 'static,
) {
    if app.canvases.dirty() {
        on_done(app, Err(ActionError::invalid("Save or close the canvas first.")));
        return;
    }
    let attempt = app.begin_workspace_switch(ui_feedback, action_id);

    if let (Some(store_cfg), Some((server, account))) = (app.cache_store.clone(), app.cache_identity()) {
        app.backend.background(
            move || crate::cache::load_existing_workspace(&store_cfg, &server, account, id),
            move |app, loaded| {
                if let Some(loaded) = loaded {
                    if !app.is_active_switch(attempt) {
                        on_done(app, Err(ActionError::workspace_changed()));
                        return;
                    }
                    if app.open_workspace_from_cache(id, loaded) {
                        let _ = app.finish_workspace_switch_attempt(attempt);
                        if let Some(home) = &app.home {
                            let output = OpenWorkspaceOutput { workspace: home.store.workspace().clone(), me: home.store.me().id };
                            on_done(app, Ok(output));
                        } else {
                            on_done(app, Err(ActionError::workspace_changed()));
                        }
                        return;
                    }
                } else if !app.is_active_switch(attempt) {
                    on_done(app, Err(ActionError::workspace_changed()));
                    return;
                }
                dispatch_boot_workspace(app, id, attempt, ui_feedback, on_done);
            },
        );
        return;
    }
    dispatch_boot_workspace(app, id, attempt, ui_feedback, on_done);
}

/// Calls `workspaces.boot` for `id` under tracked switch `attempt` when no cached copy was opened.
fn dispatch_boot_workspace(
    app: &mut App,
    id: WorkspaceId,
    attempt: u64,
    ui_feedback: bool,
    on_done: impl FnOnce(&mut App, Result<OpenWorkspaceOutput, ActionError>) + Send + 'static,
) {
    app.backend.call_in(id, Boot {}, move |app, answer| {
        if !app.is_active_switch(attempt) {
            on_done(app, Err(ActionError::workspace_changed()));
            return;
        }
        match answer.and_then(rivet_client::store::Store::new) {
            Ok(store) => {
                let output = OpenWorkspaceOutput { workspace: store.workspace().clone(), me: store.me().id };
                app.activate_booted_workspace(id, store);
                app.finish_workspace_switch_attempt(attempt);
                on_done(app, Ok(output));
            }
            Err(error) => {
                app.finish_workspace_switch_attempt(attempt);
                if app.pending_link.is_some_and(|link| link.workspace() == id) {
                    app.pending_link = None;
                }
                if matches!(error.code, ErrorCode::Forbidden | ErrorCode::NotFound) {
                    app.removed_from_workspace(id, None);
                }
                if ui_feedback {
                    // The notice would be gone before anyone who's signing in had read it.
                    if app.home.is_none() {
                        app.sign_in.error = Some(error.message.clone());
                    } else {
                        app.toast_error(error.message.clone());
                    }
                }
                on_done(app, Err(ActionError::from(error)));
            }
        }
    });
}
