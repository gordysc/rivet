//! Workspace commands and callback settings. Only the active editor can receive a signing secret.

use super::{Action, ActionError, Effect, ReadTarget, workspace_callback};
use crate::app::App;
use rivet_core::commands::{AppCommand, AppCommandList, GetInteractionsOutput, ListOutput};
pub use rivet_core::commands::{CreateCommand, DeleteCommand, GetInteractions, List, ListAppCommands, Run, SetInteractions, UpdateCommand};
use rivet_core::{ApiError, BotAppId, Empty, Method};

/// Shares command dispatch between the composer and action callers.
/// An app can supply arbitrary text. Never copy it into an error.
pub(crate) fn dispatch_run(app: &mut App, request: Run, done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static) {
    let workspace = app.home.as_ref().map(|h| h.store.workspace().id);
    app.backend.call(request, move |app, answer| {
        if app.home.as_ref().map(|h| h.store.workspace().id) != workspace {
            return;
        }
        let result = answer
            // The backend has already added a private answer to the conversation. Channel posts
            // and dialogs arrive through the gateway.
            .map(|_| Empty {})
            .map_err(|e| ApiError {
                code: e.code,
                message: "The app could not run this command. Check the arguments and try again.".into(),
            });
        done(app, result);
    });
}

impl Action for Run {
    const NAME: &'static str = "commands.run";
    const DESCRIPTION: &'static str = "Run an app command in a channel or thread.";
    const EFFECT: Effect = Effect::Send;
    type Output = Empty;
    fn execute(self, app: &mut App, done: impl FnOnce(Result<Empty, ActionError>) + Send + 'static) {
        if let Some(reply) = workspace_callback(app, done) {
            dispatch_run(app, self, reply);
        }
    }
}

/// Reads through the workspace tracker without changing the window or read receipts.
macro_rules! read {
    ($req:ident,$name:literal,$description:literal,$out:ty) => {
        impl Action for $req {
            const NAME: &'static str = $name;
            const DESCRIPTION: &'static str = $description;
            const EFFECT: Effect = Effect::Read;
            type Output = $out;
            fn execute(self, app: &mut App, done: impl FnOnce(Result<$out, ActionError>) + Send + 'static) {
                if let Some(reply) = workspace_callback(app, done) {
                    ReadTarget::Action.dispatch(app, self, reply);
                }
            }
        }
    };
}
read!(List, "commands.list", "List available slash commands.", ListOutput);
read!(ListAppCommands, "apps.list_commands", "List the commands registered by an app.", AppCommandList);
read!(GetInteractions, "apps.get_interactions", "Read an app's interaction URL.", GetInteractionsOutput);

/// Refresh the menu after a successful write, even if the editor has closed.
pub(crate) fn dispatch_change<M: Method>(
    app: &mut App,
    request: M,
    done: impl FnOnce(&mut App, Result<M::Output, ApiError>) + Send + 'static,
) {
    let workspace = app.home.as_ref().map(|h| h.store.workspace().id);
    app.backend.call(request, move |app, answer| {
        if app.home.as_ref().map(|h| h.store.workspace().id) != workspace {
            return;
        }
        if answer.is_ok() {
            app.refresh_commands();
        }
        done(app, answer);
    });
}

/// Explicitly select public answer fields before crossing the action boundary.
macro_rules! change {
    ($req:ident,$name:literal,$description:literal,$effect:ident,$out:ty,$value:ident => $safe:expr) => {
        impl Action for $req {
            const NAME: &'static str = $name;
            const DESCRIPTION: &'static str = $description;
            const EFFECT: Effect = Effect::$effect;
            type Output = $out;
            fn execute(self, app: &mut App, done: impl FnOnce(Result<$out, ActionError>) + Send + 'static) {
                if let Some(reply) = workspace_callback(app, done) {
                    dispatch_change(app, self, move |app, result| reply(app, result.map(|$value| $safe)));
                }
            }
        }
    };
}

change!(CreateCommand,"apps.create_command","Register a slash command.",Access,AppCommand,out=>out.command);
change!(UpdateCommand,"apps.update_command","Edit a slash command.",Access,AppCommand,out=>out);
change!(DeleteCommand,"apps.delete_command","Delete a slash command.",Destroy,Empty,out=>out);
change!(SetInteractions,"apps.set_interactions","Set or clear an app's interaction URL.",Access,GetInteractionsOutput,out=>GetInteractionsOutput{app:out.app,url:out.url});

/// Opens an app's command editor after checking current access.
#[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct OpenAppCommands {
    /// Workspace app to manage.
    pub app: BotAppId,
}

impl Action for OpenAppCommands {
    const NAME: &'static str = "window.open_app_commands";
    const DESCRIPTION: &'static str = "Open an app's commands and interaction settings.";
    const EFFECT: Effect = Effect::Window;
    type Output = Empty;
    fn execute(self, app: &mut App, done: impl FnOnce(Result<Empty, ActionError>) + Send + 'static) {
        super::call_workspace_api(
            app,
            rivet_core::apps::List { include_disabled: true },
            move |app, result| {
                let Some(bot) = result?.apps.into_iter().find(|bot| bot.id == self.app) else {
                    return Err(ActionError::not_found("This app is unavailable. Choose another app."));
                };
                let Some(home) = &mut app.home else { return Err(ActionError::no_workspace()) };
                home.apps.upsert_app(bot);
                if !app.show_app_detail(self.app, crate::pages::apps::DetailTab::Commands) {
                    return Err(ActionError::not_found("You cannot manage this app. Ask a workspace administrator."));
                }
                Ok(Empty {})
            },
            done,
        );
    }
}
