//! App callbacks and private answers. The UI and action callers share the same in-flight guards.

use rivet_core::commands::{ActOutput, ModalView, SubmitModalOutput};
use rivet_core::{Empty, EphemeralMessageId, ErrorCode};
use serde::{Deserialize, Serialize};

use super::{Action, ActionError, Effect, call_workspace_api};
use crate::app::App;
use crate::ui::blocks::{self, Control, Owner};

pub use rivet_core::commands::{Act, ActModal, CloseModal, GetModal, SubmitModal};

/// Hides one answer in this session, including a duplicate still in transit.
#[derive(Serialize, Deserialize, schemars::JsonSchema)]
pub struct Dismiss {
    /// The ID supplied by the app gateway.
    pub message: EphemeralMessageId,
}

impl Action for Dismiss {
    const NAME: &'static str = "messages.dismiss_ephemeral";
    const DESCRIPTION: &'static str = "Dismiss a private app answer in this window.";
    const EFFECT: Effect = Effect::Window;
    type Output = ();
    fn execute(self, app: &mut App, done: impl FnOnce(Result<(), ActionError>) + Send + 'static) {
        let Some(home) = &mut app.home else { return done(Err(ActionError::no_workspace())) };
        home.store.dismiss_ephemeral(self.message);
        app.changed();
        done(Ok(()));
    }
}

impl Action for Act {
    const NAME: &'static str = "interactions.act";
    const DESCRIPTION: &'static str = "Send a message control to its app.";
    const EFFECT: Effect = Effect::Send;
    type Output = ActOutput;
    fn execute(self, app: &mut App, done: impl FnOnce(Result<ActOutput, ActionError>) + Send + 'static) {
        let Some(home) = &mut app.home else { return done(Err(ActionError::no_workspace())) };
        let key = Control::new(Owner::Message(self.message), &self.block_id, &self.action_id);
        if !home.blocks.begin(key.clone()) {
            return done(Err(busy()));
        }
        let since = home.store.seq();
        let value = self.value.clone();
        call_workspace_api(
            app,
            self,
            move |app, result| {
                if let Some(home) = &mut app.home {
                    home.blocks.finish(key, value, result.is_ok());
                    if let Ok(answer) = &result {
                        if let Some(reply) = &answer.ephemeral {
                            home.store.add_ephemeral(reply.clone());
                        }
                        if let Some(message) = &answer.message {
                            home.store.apply_local_message_update(message.clone(), since);
                        }
                        if let Some(view) = &answer.modal {
                            blocks::open(app, view.clone());
                        }
                    } else {
                        app.toast_error("The app could not use that control. Try again.");
                    }
                }
                Ok(result?)
            },
            done,
        );
    }
}

/// Rejects a repeat press before sending a second callback.
fn busy() -> ActionError {
    ActionError::invalid("Wait for the app to finish.")
}

impl Action for ActModal {
    const NAME: &'static str = "modals.act";
    const DESCRIPTION: &'static str = "Send a dialog control to its app.";
    const EFFECT: Effect = Effect::Send;
    type Output = Empty;
    fn execute(self, app: &mut App, done: impl FnOnce(Result<Empty, ActionError>) + Send + 'static) {
        let Some(home) = &mut app.home else { return done(Err(ActionError::no_workspace())) };
        let modal = self.modal;
        let key = Control::new(Owner::Modal(modal, self.revision), &self.block_id, &self.action_id);
        if !home.blocks.current(key.owner) || !home.blocks.begin(key.clone()) {
            return done(Err(busy()));
        }
        let value = self.value.clone();
        call_workspace_api(
            app,
            self,
            move |app, result| {
                if let Some(home) = &mut app.home {
                    home.blocks.finish(key, value, result.is_ok());
                }
                if let Err(error) = &result {
                    blocks::failed(app, modal, error.code);
                }
                Ok(result?)
            },
            done,
        );
    }
}

impl Action for SubmitModal {
    const NAME: &'static str = "modals.submit";
    const DESCRIPTION: &'static str = "Send the completed form to its app.";
    const EFFECT: Effect = Effect::Send;
    type Output = SubmitModalOutput;
    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let modal = self.modal;
        let Some(revision) = blocks::start_form_call(app, modal) else { return done(Err(busy())) };
        call_workspace_api(
            app,
            self,
            move |app, result| {
                if let Some(form) = blocks::finish_form_call(app, modal, revision) {
                    match &result {
                        Ok(SubmitModalOutput::Closed) => blocks::closed(app, modal),
                        Ok(SubmitModalOutput::Updated { modal }) => blocks::update(app, modal.clone()),
                        Ok(SubmitModalOutput::Errors { errors }) => form.errors = errors.clone(),
                        Err(error) => blocks::failed(app, modal, error.code),
                    }
                }
                Ok(result?)
            },
            done,
        );
    }
}

impl Action for CloseModal {
    const NAME: &'static str = "modals.close";
    const DESCRIPTION: &'static str = "Cancel an app dialog and notify its app if requested.";
    const EFFECT: Effect = Effect::Write;
    type Output = Empty;
    fn execute(self, app: &mut App, done: impl FnOnce(Result<Empty, ActionError>) + Send + 'static) {
        let modal = self.modal;
        let Some(revision) = blocks::start_form_call(app, modal) else { return done(Err(busy())) };
        call_workspace_api(
            app,
            self,
            move |app, result| {
                if blocks::finish_form_call(app, modal, revision).is_some() {
                    match &result {
                        Ok(_) => blocks::closed(app, modal),
                        Err(error) => blocks::failed(app, modal, error.code),
                    }
                }
                Ok(result?)
            },
            done,
        );
    }
}

impl Action for GetModal {
    const NAME: &'static str = "modals.get";
    const DESCRIPTION: &'static str = "Refresh an app dialog after reconnecting.";
    const EFFECT: Effect = Effect::Read;
    type Output = ModalView;
    fn execute(self, app: &mut App, done: impl FnOnce(Result<ModalView, ActionError>) + Send + 'static) {
        let modal = self.modal;
        call_workspace_api(
            app,
            self,
            move |app, result| {
                match &result {
                    Ok(view) => blocks::update(app, view.clone()),
                    Err(error) if error.code == ErrorCode::NotFound => blocks::failed(app, modal, error.code),
                    Err(_) => app.toast_error("Could not refresh the dialog. Check your connection."),
                }
                Ok(result?)
            },
            done,
        );
    }
}
