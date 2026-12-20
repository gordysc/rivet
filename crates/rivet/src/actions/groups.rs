//! Actions for workspace user groups (`@handle`).

use rivet_core::group::{Create, Disable, Enable, Group, List, ListOutput, Members, MembersOutput, SetMembers, Update, normalize_handle};
use rivet_core::{ApiError, ChannelId, EventSeq, GroupId, MemberId};
use serde::{Deserialize, Serialize};

use crate::actions::no_secret::impl_no_secret;
use crate::actions::{Action, ActionError, Effect, call_workspace_api, require_workspace};
use crate::app::App;

/// Lists user groups in the open workspace via `groups.list`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListGroups {
    /// Include disabled user groups when `true`.
    #[serde(default)]
    pub include_disabled: bool,
}
impl_no_secret!(ListGroups { include_disabled });

impl Action for ListGroups {
    const NAME: &'static str = "groups.list";
    const DESCRIPTION: &'static str = "List user groups in the open workspace.";
    const EFFECT: Effect = Effect::Read;
    type Output = ListOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        call_workspace_api(app, List { include_disabled: self.include_disabled }, |_, answer| answer.map_err(ActionError::from), done);
    }
}

/// Lists members of a user group via `groups.members`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListGroupMembers {
    /// User group ID whose members to list.
    pub group: GroupId,
    /// Optional search filter matched against display name or full name.
    #[serde(default)]
    pub query: String,
    /// Pagination cursor from a previous [`MembersOutput::next`].
    #[serde(default)]
    pub after: Option<String>,
}
impl_no_secret!(ListGroupMembers { group, query, after });

impl Action for ListGroupMembers {
    const NAME: &'static str = "groups.members";
    const DESCRIPTION: &'static str = "List the members of a user group.";
    const EFFECT: Effect = Effect::Read;
    type Output = MembersOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        call_workspace_api(
            app,
            Members { group: self.group, query: self.query, after: self.after },
            |_, answer| answer.map_err(ActionError::from),
            done,
        );
    }
}

/// Creates a workspace user group via `groups.create`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CreateGroup {
    /// Display name for the group.
    pub name: String,
    /// Mention handle (without `@`), normalized via [`normalize_handle`].
    pub handle: String,
    /// Optional description of who the group reaches.
    #[serde(default)]
    pub description: String,
    /// Public channels new members of the group join automatically.
    #[serde(default)]
    pub default_channels: Vec<ChannelId>,
    /// Initial member IDs to add to the group.
    #[serde(default)]
    pub members: Vec<MemberId>,
}
impl_no_secret!(CreateGroup { name, handle, description, default_channels, members });

impl Action for CreateGroup {
    const NAME: &'static str = "groups.create";
    const DESCRIPTION: &'static str = "Create a workspace user group.";
    const EFFECT: Effect = Effect::Access;
    type Output = Group;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let name = self.name.trim().to_owned();
        if name.is_empty() {
            done(Err(ActionError::invalid("Give the group a name.")));
            return;
        }
        let handle = match normalize_handle(&self.handle) {
            Ok(handle) => handle,
            Err(error) => {
                done(Err(ActionError::from(error)));
                return;
            }
        };
        let since = app.home.as_ref().map_or(EventSeq::ZERO, |home| home.store.seq());
        let req = Create {
            name,
            handle,
            description: self.description.trim().to_owned(),
            default_channels: self.default_channels,
            members: self.members,
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_create(app, req, since, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Updates a user group's name, handle, description, or default channels via `groups.update`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UpdateGroup {
    /// Group ID to update.
    pub group: GroupId,
    /// Replacement display name, or `None` to leave unchanged.
    #[serde(default)]
    pub name: Option<String>,
    /// Replacement mention handle, or `None` to leave unchanged.
    #[serde(default)]
    pub handle: Option<String>,
    /// Replacement description, or `None` to leave unchanged.
    #[serde(default)]
    pub description: Option<String>,
    /// Replacement list of default public channels, or `None` to leave unchanged.
    #[serde(default)]
    pub default_channels: Option<Vec<ChannelId>>,
}
impl_no_secret!(UpdateGroup { group, name, handle, description, default_channels });

impl Action for UpdateGroup {
    const NAME: &'static str = "groups.update";
    const DESCRIPTION: &'static str = "Update a user group's name, handle, description, or default channels.";
    const EFFECT: Effect = Effect::Access;
    type Output = Group;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let name = match self.name {
            Some(raw) => {
                let clean = raw.trim().to_owned();
                if clean.is_empty() {
                    done(Err(ActionError::invalid("Give the group a name.")));
                    return;
                }
                Some(clean)
            }
            None => None,
        };
        let handle = match self.handle {
            Some(raw) => match normalize_handle(&raw) {
                Ok(clean) => Some(clean),
                Err(error) => {
                    done(Err(ActionError::from(error)));
                    return;
                }
            },
            None => None,
        };
        let description = self.description.map(|d| d.trim().to_owned());
        if name.is_none() && handle.is_none() && description.is_none() && self.default_channels.is_none() {
            done(Err(ActionError::invalid("Provide at least one group field to update.")));
            return;
        }
        let since = app.home.as_ref().map_or(EventSeq::ZERO, |home| home.store.seq());
        let req = Update { group: self.group, name, handle, description, default_channels: self.default_channels };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_update(app, req, since, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Replaces the member list of a user group via `groups.setMembers`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SetGroupMembers {
    /// Group ID to update.
    pub group: GroupId,
    /// Complete replacement list of member IDs.
    pub members: Vec<MemberId>,
}
impl_no_secret!(SetGroupMembers { group, members });

impl Action for SetGroupMembers {
    const NAME: &'static str = "groups.set_members";
    const DESCRIPTION: &'static str = "Replace the member list of a user group.";
    const EFFECT: Effect = Effect::Access;
    type Output = Group;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let since = app.home.as_ref().map_or(EventSeq::ZERO, |home| home.store.seq());
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_set_members(app, SetMembers { group: self.group, members: self.members }, since, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Disables a user group so it can no longer be mentioned via `groups.disable`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DisableGroup {
    /// Group ID to disable.
    pub group: GroupId,
}
impl_no_secret!(DisableGroup { group });

impl Action for DisableGroup {
    const NAME: &'static str = "groups.disable";
    const DESCRIPTION: &'static str = "Disable a user group.";
    const EFFECT: Effect = Effect::Access;
    type Output = Group;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_set_disabled(app, self.group, true, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Re-enables a disabled user group via `groups.enable`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EnableGroup {
    /// Group ID to re-enable.
    pub group: GroupId,
}
impl_no_secret!(EnableGroup { group });

impl Action for EnableGroup {
    const NAME: &'static str = "groups.enable";
    const DESCRIPTION: &'static str = "Re-enable a disabled user group.";
    const EFFECT: Effect = Effect::Access;
    type Output = Group;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_set_disabled(app, self.group, false, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

// Shared dispatch helpers called by both actions and `pages/groups.rs`.

/// Shared path for `groups.members`.
pub(crate) fn dispatch_members(
    app: &mut App,
    request: Members,
    on_done: impl FnOnce(&mut App, Result<MembersOutput, ApiError>) + Send + 'static,
) {
    app.backend.call(request, on_done);
}

/// Shared path for `groups.create`.
pub(crate) fn dispatch_create(
    app: &mut App,
    request: Create,
    since: EventSeq,
    on_done: impl FnOnce(&mut App, Result<Group, ApiError>) + Send + 'static,
) {
    app.backend.call(request, move |app, answer| {
        if let Ok(group) = &answer
            && let Some(home) = &mut app.home
        {
            home.store.upsert_group(group.clone(), since);
        }
        on_done(app, answer);
    });
}

/// Shared path for `groups.update`.
pub(crate) fn dispatch_update(
    app: &mut App,
    request: Update,
    since: EventSeq,
    on_done: impl FnOnce(&mut App, Result<Group, ApiError>) + Send + 'static,
) {
    app.backend.call(request, move |app, answer| {
        if let Ok(group) = &answer
            && let Some(home) = &mut app.home
        {
            home.store.upsert_group(group.clone(), since);
        }
        on_done(app, answer);
    });
}

/// Shared path for `groups.setMembers`.
pub(crate) fn dispatch_set_members(
    app: &mut App,
    request: SetMembers,
    since: EventSeq,
    on_done: impl FnOnce(&mut App, Result<Group, ApiError>) + Send + 'static,
) {
    app.backend.call(request, move |app, answer| {
        if let Ok(group) = &answer
            && let Some(home) = &mut app.home
        {
            home.store.upsert_group(group.clone(), since);
        }
        on_done(app, answer);
    });
}

/// Shared optimistic path for `groups.disable` and `groups.enable`.
pub(crate) fn dispatch_set_disabled(
    app: &mut App,
    group: GroupId,
    disabled: bool,
    on_done: impl FnOnce(&mut App, Result<Group, ApiError>) + Send + 'static,
) {
    let pending = app.home.as_mut().and_then(|home| home.store.begin_group_disabled(group, disabled));
    let finish = move |app: &mut App, answer: Result<Group, ApiError>| {
        if let (Some(home), Some(pid)) = (&mut app.home, pending) {
            match &answer {
                Ok(updated) => home.store.finish_group_disabled(pid, updated.clone()),
                Err(_) => home.store.fail_pending(pid),
            }
        }
        on_done(app, answer);
    };
    if disabled {
        app.backend.call(Disable { group }, finish);
    } else {
        app.backend.call(Enable { group }, finish);
    }
}
