//! Actions for workspace apps, bot token metadata, and incoming webhook metadata.
//!
//! Creating bot tokens (`apps.createToken`), creating incoming webhooks (`apps.createWebhook`),
//! and rotating webhooks (`apps.rotateWebhook`) are intentionally excluded because they return
//! one-time bearer secrets.

use rivet_core::apps::{
    BotApp, BotScope, Create, List, ListOutput, ListTokens, ListWebhooks, RevokeToken, RevokeWebhook, SetEnabled, TokenList, Update,
    WebhookList, check_description, check_name, normalize_scopes,
};
use rivet_core::{ApiError, BotAppId, BotTokenId, Empty, WebhookId};
use serde::{Deserialize, Serialize};

use crate::actions::no_secret::impl_no_secret;
use crate::actions::{Action, ActionError, Effect, call_workspace_api, require_workspace};
use crate::app::App;

/// Lists workspace apps via `apps.list`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListApps {
    /// Include disabled apps when `true`.
    #[serde(default)]
    pub include_disabled: bool,
}
impl_no_secret!(ListApps { include_disabled });

impl Action for ListApps {
    const NAME: &'static str = "apps.list";
    const DESCRIPTION: &'static str = "List workspace apps and their bot scopes.";
    const EFFECT: Effect = Effect::Read;
    type Output = ListOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        call_workspace_api(app, List { include_disabled: self.include_disabled }, |_, answer| answer.map_err(ActionError::from), done);
    }
}

/// Creates a workspace app and its bot member via `apps.create`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CreateApp {
    /// Display name for the app and its bot user.
    pub name: String,
    /// Optional short description of what the app does.
    #[serde(default)]
    pub description: String,
    /// Bot scopes granted to tokens belonging to this app.
    #[serde(default)]
    pub scopes: Vec<BotScope>,
}
impl_no_secret!(CreateApp { name, description, scopes });

impl Action for CreateApp {
    const NAME: &'static str = "apps.create";
    const DESCRIPTION: &'static str = "Create a workspace app and its bot user.";
    const EFFECT: Effect = Effect::Access;
    type Output = BotApp;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let name = match check_name(&self.name) {
            Ok(clean) => clean,
            Err(error) => {
                done(Err(ActionError::from(error)));
                return;
            }
        };
        let description = match check_description(&self.description) {
            Ok(clean) => clean,
            Err(error) => {
                done(Err(ActionError::from(error)));
                return;
            }
        };
        let req = Create { name, description, scopes: normalize_scopes(&self.scopes) };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_create(app, req, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Updates a workspace app's name, description, or scopes via `apps.update`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UpdateApp {
    /// App ID to update.
    pub app: BotAppId,
    /// Replacement name, or `None` to leave unchanged.
    #[serde(default)]
    pub name: Option<String>,
    /// Replacement description (empty string clears it), or `None` to leave unchanged.
    #[serde(default)]
    pub description: Option<String>,
    /// Replacement scope list, or `None` to leave unchanged.
    #[serde(default)]
    pub scopes: Option<Vec<BotScope>>,
}
impl_no_secret!(UpdateApp { app, name, description, scopes });

impl Action for UpdateApp {
    const NAME: &'static str = "apps.update";
    const DESCRIPTION: &'static str = "Update a workspace app's name, description, or scopes.";
    const EFFECT: Effect = Effect::Access;
    type Output = BotApp;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let name = match self.name {
            Some(raw) => match check_name(&raw) {
                Ok(clean) => Some(clean),
                Err(error) => {
                    done(Err(ActionError::from(error)));
                    return;
                }
            },
            None => None,
        };
        let description = match self.description {
            Some(raw) => match check_description(&raw) {
                Ok(clean) => Some(clean),
                Err(error) => {
                    done(Err(ActionError::from(error)));
                    return;
                }
            },
            None => None,
        };
        let scopes = self.scopes.map(|s| normalize_scopes(&s));
        if name.is_none() && description.is_none() && scopes.is_none() {
            done(Err(ActionError::invalid("Provide at least one app field to update.")));
            return;
        }
        let req = Update { app: self.app, name, description, scopes };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_update(app, req, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Enables or disables a workspace app via `apps.setEnabled`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SetAppEnabled {
    /// App ID to enable or disable.
    pub app: BotAppId,
    /// `true` to turn the app on, `false` to turn it off.
    pub enabled: bool,
}
impl_no_secret!(SetAppEnabled { app, enabled });

impl Action for SetAppEnabled {
    const NAME: &'static str = "apps.set_enabled";
    const DESCRIPTION: &'static str = "Enable or disable a workspace app and its bot.";
    const EFFECT: Effect = Effect::Access;
    type Output = BotApp;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_set_enabled(app, self.app, self.enabled, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Lists bot token metadata for an app via `apps.listTokens`. Never returns token secrets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListAppTokens {
    /// App ID whose tokens to list.
    pub app: BotAppId,
    /// Include revoked tokens when `true`.
    #[serde(default)]
    pub include_revoked: bool,
}
impl_no_secret!(ListAppTokens { app, include_revoked });

impl Action for ListAppTokens {
    const NAME: &'static str = "apps.list_tokens";
    const DESCRIPTION: &'static str = "List bot token metadata for a workspace app without secrets.";
    const EFFECT: Effect = Effect::Read;
    type Output = TokenList;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        call_workspace_api(
            app,
            ListTokens { app: self.app, include_revoked: self.include_revoked },
            |_, answer| answer.map_err(ActionError::from),
            done,
        );
    }
}

/// Permanently revokes a bot token via `apps.revokeToken`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RevokeAppToken {
    /// Token ID to revoke permanently.
    pub token: BotTokenId,
}
impl_no_secret!(RevokeAppToken { token });

impl Action for RevokeAppToken {
    const NAME: &'static str = "apps.revoke_token";
    const DESCRIPTION: &'static str = "Permanently revoke a bot token.";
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
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_revoke_token(app, self.token, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Lists incoming webhook metadata for an app via `apps.listWebhooks`. Never returns secrets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListAppWebhooks {
    /// App ID whose incoming webhooks to list.
    pub app: BotAppId,
    /// Include revoked webhooks when `true`.
    #[serde(default)]
    pub include_revoked: bool,
}
impl_no_secret!(ListAppWebhooks { app, include_revoked });

impl Action for ListAppWebhooks {
    const NAME: &'static str = "apps.list_webhooks";
    const DESCRIPTION: &'static str = "List incoming webhook metadata for a workspace app without secrets.";
    const EFFECT: Effect = Effect::Read;
    type Output = WebhookList;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        call_workspace_api(
            app,
            ListWebhooks { app: self.app, include_revoked: self.include_revoked },
            |_, answer| answer.map_err(ActionError::from),
            done,
        );
    }
}

/// Permanently revokes an incoming webhook via `apps.revokeWebhook`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RevokeAppWebhook {
    /// Webhook ID to revoke permanently.
    pub webhook: WebhookId,
}
impl_no_secret!(RevokeAppWebhook { webhook });

impl Action for RevokeAppWebhook {
    const NAME: &'static str = "apps.revoke_webhook";
    const DESCRIPTION: &'static str = "Permanently revoke an incoming webhook.";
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
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_revoke_webhook(app, self.webhook, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

// Shared dispatch helpers called by both actions and `pages/apps.rs`.

/// Shared path for `apps.list`.
pub(crate) fn dispatch_list(
    app: &mut App,
    include_disabled: bool,
    on_done: impl FnOnce(&mut App, Result<ListOutput, ApiError>) + Send + 'static,
) {
    app.backend.call(List { include_disabled }, on_done);
}

/// Shared path for `apps.create`, upserting the created app into local [`crate::pages::apps::AppsState`].
pub(crate) fn dispatch_create(app: &mut App, request: Create, on_done: impl FnOnce(&mut App, Result<BotApp, ApiError>) + Send + 'static) {
    app.backend.call(request, move |app, answer| {
        if let Ok(bot_app) = &answer
            && let Some(home) = &mut app.home
        {
            home.apps.upsert_app(bot_app.clone());
            app.refresh_commands();
        }
        on_done(app, answer);
    });
}

/// Shared path for `apps.update`, upserting the updated app into local [`crate::pages::apps::AppsState`].
pub(crate) fn dispatch_update(app: &mut App, request: Update, on_done: impl FnOnce(&mut App, Result<BotApp, ApiError>) + Send + 'static) {
    app.backend.call(request, move |app, answer| {
        if let Ok(bot_app) = &answer
            && let Some(home) = &mut app.home
        {
            home.apps.upsert_app(bot_app.clone());
            app.refresh_commands();
        }
        on_done(app, answer);
    });
}

/// Shared path for `apps.setEnabled`, upserting the updated app into local [`crate::pages::apps::AppsState`].
pub(crate) fn dispatch_set_enabled(
    app: &mut App,
    app_id: BotAppId,
    enabled: bool,
    on_done: impl FnOnce(&mut App, Result<BotApp, ApiError>) + Send + 'static,
) {
    app.backend.call(SetEnabled { app: app_id, enabled }, move |app, answer| {
        if let Ok(updated) = &answer
            && let Some(home) = &mut app.home
        {
            home.apps.upsert_app(updated.clone());
            app.refresh_commands();
        }
        on_done(app, answer);
    });
}

/// Shared path for `apps.listTokens`.
pub(crate) fn dispatch_list_tokens(
    app: &mut App,
    app_id: BotAppId,
    include_revoked: bool,
    on_done: impl FnOnce(&mut App, Result<TokenList, ApiError>) + Send + 'static,
) {
    app.backend.call(ListTokens { app: app_id, include_revoked }, on_done);
}

/// Shared path for `apps.revokeToken`.
pub(crate) fn dispatch_revoke_token(
    app: &mut App,
    token: BotTokenId,
    on_done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static,
) {
    app.backend.call(RevokeToken { token }, on_done);
}

/// Shared path for `apps.listWebhooks`.
pub(crate) fn dispatch_list_webhooks(
    app: &mut App,
    app_id: BotAppId,
    include_revoked: bool,
    on_done: impl FnOnce(&mut App, Result<WebhookList, ApiError>) + Send + 'static,
) {
    app.backend.call(ListWebhooks { app: app_id, include_revoked }, on_done);
}

/// Shared path for `apps.revokeWebhook`.
pub(crate) fn dispatch_revoke_webhook(
    app: &mut App,
    webhook: WebhookId,
    on_done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static,
) {
    app.backend.call(RevokeWebhook { webhook }, on_done);
}
