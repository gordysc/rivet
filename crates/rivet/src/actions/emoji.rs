//! Actions for custom workspace emoji and emoji aliases.

use rivet_core::emoji::{Add, Alias, CustomEmoji, List, ListOutput, Remove, Rename, check_name};
use rivet_core::{ApiError, EmojiId, Empty, EventSeq, FileId};
use serde::{Deserialize, Serialize};

use crate::actions::no_secret::impl_no_secret;
use crate::actions::{Action, ActionError, Effect, call_workspace_api, require_workspace};
use crate::app::App;

/// Lists custom emoji and aliases in the open workspace via `emoji.list`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListEmoji {}
impl_no_secret!(ListEmoji {});

impl Action for ListEmoji {
    const NAME: &'static str = "emoji.list";
    const DESCRIPTION: &'static str = "List custom emoji and aliases in the open workspace.";
    const EFFECT: Effect = Effect::Read;
    type Output = ListOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        call_workspace_api(app, List {}, |_, answer| answer.map_err(ActionError::from), done);
    }
}

/// Registers an uploaded image file as a custom emoji via `emoji.add`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AddEmoji {
    /// Short name without colons (validated by [`check_name`]).
    pub name: String,
    /// Uploaded image file ID (for example from `files.upload`).
    pub file: FileId,
}
impl_no_secret!(AddEmoji { name, file });

impl Action for AddEmoji {
    const NAME: &'static str = "emoji.add";
    const DESCRIPTION: &'static str = "Register an uploaded image file as a custom workspace emoji.";
    const EFFECT: Effect = Effect::Write;
    type Output = CustomEmoji;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let normalized = self.name.trim().trim_matches(':').to_ascii_lowercase();
        let name = match check_name(&normalized) {
            Ok(clean) => clean.to_owned(),
            Err(error) => {
                done(Err(ActionError::from(error)));
                return;
            }
        };
        let since = app.home.as_ref().map_or(EventSeq::ZERO, |home| home.store.seq());
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_add(app, name, self.file, since, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Creates a custom emoji alias pointing to an existing built-in or custom emoji via `emoji.alias`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AddEmojiAlias {
    /// New alias short name without colons.
    pub name: String,
    /// Existing target emoji short name without colons.
    pub target: String,
}
impl_no_secret!(AddEmojiAlias { name, target });

impl Action for AddEmojiAlias {
    const NAME: &'static str = "emoji.alias";
    const DESCRIPTION: &'static str = "Create a custom emoji alias pointing to an existing emoji.";
    const EFFECT: Effect = Effect::Write;
    type Output = CustomEmoji;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let name_norm = self.name.trim().trim_matches(':').to_ascii_lowercase();
        let name = match check_name(&name_norm) {
            Ok(clean) => clean.to_owned(),
            Err(error) => {
                done(Err(ActionError::from(error)));
                return;
            }
        };
        let target_norm = self.target.trim().trim_matches(':').to_ascii_lowercase();
        let target = match check_name(&target_norm) {
            Ok(clean) => clean.to_owned(),
            Err(error) => {
                done(Err(ActionError::from(error)));
                return;
            }
        };
        let since = app.home.as_ref().map_or(EventSeq::ZERO, |home| home.store.seq());
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_alias(app, name, target, since, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Renames a custom workspace emoji via `emoji.rename`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RenameEmoji {
    /// Custom emoji ID to rename.
    pub emoji: EmojiId,
    /// New short name without colons.
    pub name: String,
}
impl_no_secret!(RenameEmoji { emoji, name });

impl Action for RenameEmoji {
    const NAME: &'static str = "emoji.rename";
    const DESCRIPTION: &'static str = "Rename a custom workspace emoji or alias.";
    const EFFECT: Effect = Effect::Write;
    type Output = CustomEmoji;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let normalized = self.name.trim().trim_matches(':').to_ascii_lowercase();
        let name = match check_name(&normalized) {
            Ok(clean) => clean.to_owned(),
            Err(error) => {
                done(Err(ActionError::from(error)));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_rename(app, self.emoji, name, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Permanently removes a custom workspace emoji (and any aliases pointing to it) via `emoji.remove`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RemoveEmoji {
    /// Custom emoji ID to remove.
    pub emoji: EmojiId,
}
impl_no_secret!(RemoveEmoji { emoji });

impl Action for RemoveEmoji {
    const NAME: &'static str = "emoji.remove";
    const DESCRIPTION: &'static str = "Permanently remove a custom workspace emoji and any aliases pointing to it.";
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
        dispatch_remove(app, self.emoji, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

// Shared dispatch helpers called by both actions and `emoji_manager.rs`.

/// Shared path for `emoji.add`.
pub(crate) fn dispatch_add(
    app: &mut App,
    name: String,
    file: FileId,
    since: EventSeq,
    on_done: impl FnOnce(&mut App, Result<CustomEmoji, ApiError>) + Send + 'static,
) {
    app.backend.call(Add { name, file }, move |app, answer| {
        if let Ok(created) = &answer
            && let Some(home) = &mut app.home
        {
            home.store.apply_local_emoji_added(created.clone(), since);
        }
        on_done(app, answer);
    });
}

/// Shared path for `emoji.alias`.
pub(crate) fn dispatch_alias(
    app: &mut App,
    name: String,
    target: String,
    since: EventSeq,
    on_done: impl FnOnce(&mut App, Result<CustomEmoji, ApiError>) + Send + 'static,
) {
    app.backend.call(Alias { name, target }, move |app, answer| {
        if let Ok(created) = &answer
            && let Some(home) = &mut app.home
        {
            home.store.apply_local_emoji_added(created.clone(), since);
        }
        on_done(app, answer);
    });
}

/// Shared optimistic path for `emoji.rename`.
pub(crate) fn dispatch_rename(
    app: &mut App,
    emoji: EmojiId,
    name: String,
    on_done: impl FnOnce(&mut App, Result<CustomEmoji, ApiError>) + Send + 'static,
) {
    let pending_id = app.home.as_mut().and_then(|home| home.store.begin_emoji_rename(emoji, &name));
    app.backend.call(Rename { emoji, name }, move |app, answer| {
        if let (Some(home), Some(pid)) = (&mut app.home, pending_id) {
            match &answer {
                Ok(updated) => home.store.finish_emoji_rename(pid, updated.clone()),
                Err(_) => home.store.fail_pending(pid),
            }
        }
        on_done(app, answer);
    });
    app.changed();
}

/// Shared optimistic path for `emoji.remove`.
pub(crate) fn dispatch_remove(app: &mut App, emoji: EmojiId, on_done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static) {
    let pending_id = app.home.as_mut().and_then(|home| home.store.begin_emoji_remove(emoji));
    app.backend.call(Remove { emoji }, move |app, answer| {
        if let (Some(home), Some(pid)) = (&mut app.home, pending_id) {
            match &answer {
                Ok(_) => {
                    home.store.finish_emoji_remove(pid);
                    home.emoji_images.remove(emoji);
                }
                Err(_) => home.store.fail_pending(pid),
            }
        }
        on_done(app, answer);
    });
    app.changed();
}
