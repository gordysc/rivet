//! Local actions that change agent permissions, exclusions and download state on this computer.
//!
//! Every action in this module has [`Effect::Local`], so agents can never discover or invoke them
//! through MCP. Setting a download folder requires the native folder picker and has no action.

use rivet_core::{ChannelId, Empty, WorkspaceId};
use serde::{Deserialize, Serialize};

use crate::actions::no_secret::impl_no_secret;
use crate::actions::{Action, ActionError, Effect, require_workspace};
use crate::app::App;
pub use crate::mcp::{Agent, Connection, Level};

/// Invalidates in-flight agent calls and saves the updated local policy book.
fn apply_edit(app: &mut App) {
    crate::mcp::revoke_pending(app);
    app.agents.save();
}

/// Changes the remembered permission level for one known local agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SetPermission {
    /// Grant identity (reported name and executable path) of an existing agent entry.
    pub agent: Agent,
    /// New permission level for this agent on this computer.
    pub level: Level,
}
impl_no_secret!(SetPermission { agent, level });

impl Action for SetPermission {
    const NAME: &'static str = "agents.set_permission";
    const DESCRIPTION: &'static str = "Change the permission level for a known local agent.";
    const EFFECT: Effect = Effect::Local;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let Some((index, _)) = app.agents.book.grant(&self.agent) else {
            done(Err(ActionError::not_found("That agent wasn't found. Open Preferences > Agents and try again.")));
            return;
        };
        app.agents.book.grants[index].1 = self.level;
        apply_edit(app);
        done(Ok(Empty {}));
    }
}

/// Clears the chosen agent download folder and turns off agent downloads on this computer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ClearDownloadFolder {}
impl_no_secret!(ClearDownloadFolder {});

impl Action for ClearDownloadFolder {
    const NAME: &'static str = "agents.clear_download_folder";
    const DESCRIPTION: &'static str = "Clear the agent download folder and disable agent downloads.";
    const EFFECT: Effect = Effect::Local;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        app.agents.book.download_folder = None;
        apply_edit(app);
        done(Ok(Empty {}));
    }
}

/// Hides or reveals one workspace from local agents on this computer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SetWorkspaceHidden {
    /// Available workspace ID to hide or reveal.
    pub workspace: WorkspaceId,
    /// `true` to hide this workspace from agents, `false` to allow access again.
    pub hidden: bool,
}
impl_no_secret!(SetWorkspaceHidden { workspace, hidden });

impl Action for SetWorkspaceHidden {
    const NAME: &'static str = "agents.set_workspace_hidden";
    const DESCRIPTION: &'static str = "Hide or reveal a workspace from local agents.";
    const EFFECT: Effect = Effect::Local;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let known = app.workspaces.iter().any(|entry| entry.workspace.id == self.workspace)
            || app.home.as_ref().is_some_and(|home| home.store.workspace().id == self.workspace);
        if !known {
            done(Err(ActionError::not_found("That workspace wasn't found. Choose an available workspace and try again.")));
            return;
        }
        if self.hidden {
            app.agents.book.workspaces.insert(self.workspace);
        } else {
            app.agents.book.workspaces.remove(&self.workspace);
        }
        apply_edit(app);
        done(Ok(Empty {}));
    }
}

/// Hides or reveals one conversation in the open workspace from local agents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SetChannelHidden {
    /// Conversation ID in the open workspace to hide or reveal.
    pub channel: ChannelId,
    /// `true` to hide this conversation from agents, `false` to allow access again.
    pub hidden: bool,
}
impl_no_secret!(SetChannelHidden { channel, hidden });

impl Action for SetChannelHidden {
    const NAME: &'static str = "agents.set_channel_hidden";
    const DESCRIPTION: &'static str = "Hide or reveal a conversation from local agents.";
    const EFFECT: Effect = Effect::Local;
    type Output = Empty;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = require_workspace(app) {
            done(Err(error));
            return;
        }
        // Match both joined conversations and unjoined public channels from the channel browser.
        let known = app.home.as_ref().is_some_and(|home| home.store.channel(self.channel).is_some())
            || app.browser.found().iter().any(|entry| entry.channel.id == self.channel)
            || (!self.hidden && app.agents.book.channels.contains(&self.channel));
        if !known {
            done(Err(ActionError::not_found("That conversation wasn't found in this workspace.")));
            return;
        }
        if self.hidden {
            app.agents.book.channels.insert(self.channel);
        } else {
            app.agents.book.channels.remove(&self.channel);
        }
        apply_edit(app);
        done(Ok(Empty {}));
    }
}

/// Tests whether a local agent can reach the window, as an agent would connect.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TestConnection {}
impl_no_secret!(TestConnection {});
impl_no_secret!(Connection { ready, message });

impl Action for TestConnection {
    const NAME: &'static str = "agents.test_connection";
    const DESCRIPTION: &'static str = "Test whether local agents can reach Rivet, and say which one connected last.";
    const EFFECT: Effect = Effect::Local;
    type Output = Connection;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let (id, completion) = app.actions.register(None, done);
        crate::mcp::test(app, move |app, found| {
            app.actions.finish(id);
            completion.resolve(Ok(found));
        });
    }
}
