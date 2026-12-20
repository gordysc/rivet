//! Actions for custom sidebar sections and built-in sidebar group settings.

use rivet_core::sections::{
    BuiltInGroup, BuiltInSectionOutput, Create, Delete, MoveChannel, MoveChannelOutput, Reorder, ReorderOutput, SectionOutput, SectionSort,
    SidebarSections, Update, UpdateBuiltIn, check_emoji, check_name,
};
use rivet_core::{ApiError, ChannelId, Empty, SectionId};
use serde::{Deserialize, Serialize};

use crate::actions::no_secret::impl_no_secret;
use crate::actions::{Action, ActionError, Effect, require_workspace};
use crate::app::App;

/// Reads the signed-in member's sidebar sections and built-in group settings.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListSections {}
impl_no_secret!(ListSections {});

impl Action for ListSections {
    const NAME: &'static str = "sections.list";
    const DESCRIPTION: &'static str = "List custom sidebar sections and built-in sidebar group settings.";
    const EFFECT: Effect = Effect::Read;
    type Output = SidebarSections;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = require_workspace(app) {
            done(Err(error));
            return;
        }
        let Some(home) = &app.home else {
            done(Err(ActionError::no_workspace()));
            return;
        };
        let sections = SidebarSections {
            built_in: vec![
                home.store.sections().built_in(BuiltInGroup::Starred),
                home.store.sections().built_in(BuiltInGroup::Channels),
                home.store.sections().built_in(BuiltInGroup::DirectMessages),
            ],
            custom: home.store.sections().custom().to_vec(),
        };
        done(Ok(sections));
    }
}

/// Creates a new custom sidebar section via `sections.create`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CreateSection {
    /// Display name for the section.
    pub name: String,
    /// Optional short emoji prefix.
    #[serde(default)]
    pub emoji: Option<String>,
    /// Sort mode for conversations inside this section (defaults to alphabetical).
    #[serde(default)]
    pub sort: SectionSort,
}
impl_no_secret!(CreateSection { name, emoji, sort });

impl Action for CreateSection {
    const NAME: &'static str = "sections.create";
    const DESCRIPTION: &'static str = "Create a custom sidebar section.";
    const EFFECT: Effect = Effect::Write;
    type Output = SectionOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let name = match check_name(&self.name) {
            Ok(name) => name.to_owned(),
            Err(error) => {
                done(Err(ActionError::from(error)));
                return;
            }
        };
        let emoji = match self.emoji.as_deref() {
            Some(raw) => match check_emoji(raw) {
                Ok(clean) => clean.map(str::to_owned),
                Err(error) => {
                    done(Err(ActionError::from(error)));
                    return;
                }
            },
            None => None,
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_create(app, Create { name, emoji, sort: self.sort }, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Updates a custom sidebar section's name, emoji, collapsed state, or sort order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UpdateSection {
    /// Custom section ID to update.
    pub section: SectionId,
    /// Replacement section name, or `None` to leave unchanged.
    #[serde(default)]
    pub name: Option<String>,
    /// Replacement emoji (empty string clears it), or `None` to leave unchanged.
    #[serde(default)]
    pub emoji: Option<String>,
    /// Replacement collapsed state, or `None` to leave unchanged.
    #[serde(default)]
    pub collapsed: Option<bool>,
    /// Replacement sort order, or `None` to leave unchanged.
    #[serde(default)]
    pub sort: Option<SectionSort>,
}
impl_no_secret!(UpdateSection { section, name, emoji, collapsed, sort });

impl Action for UpdateSection {
    const NAME: &'static str = "sections.update";
    const DESCRIPTION: &'static str = "Update a custom sidebar section's name, emoji, collapsed state, or sort order.";
    const EFFECT: Effect = Effect::Write;
    type Output = SectionOutput;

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
                Ok(clean) => Some(clean.to_owned()),
                Err(error) => {
                    done(Err(ActionError::from(error)));
                    return;
                }
            },
            None => None,
        };
        let emoji = match self.emoji {
            Some(raw) => match check_emoji(&raw) {
                Ok(clean) => Some(clean.map(str::to_owned)),
                Err(error) => {
                    done(Err(ActionError::from(error)));
                    return;
                }
            },
            None => None,
        };
        if name.is_none() && emoji.is_none() && self.collapsed.is_none() && self.sort.is_none() {
            done(Err(ActionError::invalid("Provide at least one section field to update.")));
            return;
        }
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_update(app, self.section, name, emoji, self.collapsed, self.sort, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Updates a built-in sidebar group's collapsed state or sort order via `sections.updateBuiltIn`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UpdateBuiltInSection {
    /// Built-in sidebar group (`starred`, `channels`, or `direct_messages`).
    pub group: BuiltInGroup,
    /// Replacement collapsed state, or `None` to leave unchanged.
    #[serde(default)]
    pub collapsed: Option<bool>,
    /// Replacement sort order, or `None` to leave unchanged.
    #[serde(default)]
    pub sort: Option<SectionSort>,
}
impl_no_secret!(UpdateBuiltInSection { group, collapsed, sort });

impl Action for UpdateBuiltInSection {
    const NAME: &'static str = "sections.update_built_in";
    const DESCRIPTION: &'static str = "Update a built-in sidebar group's collapsed state or sort order.";
    const EFFECT: Effect = Effect::Write;
    type Output = BuiltInSectionOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        if self.collapsed.is_none() && self.sort.is_none() {
            done(Err(ActionError::invalid("Provide collapsed or sort to update.")));
            return;
        }
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_update_built_in(app, self.group, self.collapsed, self.sort, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Deletes a custom sidebar section via `sections.delete`, returning its channels to built-in groups.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DeleteSection {
    /// Custom section ID to delete.
    pub section: SectionId,
}
impl_no_secret!(DeleteSection { section });

impl Action for DeleteSection {
    const NAME: &'static str = "sections.delete";
    const DESCRIPTION: &'static str = "Delete a custom sidebar section.";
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
        dispatch_delete(app, self.section, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Reorders custom sidebar sections via `sections.reorder`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReorderSections {
    /// Complete ordered list of custom section IDs.
    pub order: Vec<SectionId>,
}
impl_no_secret!(ReorderSections { order });

impl Action for ReorderSections {
    const NAME: &'static str = "sections.reorder";
    const DESCRIPTION: &'static str = "Reorder custom sidebar sections.";
    const EFFECT: Effect = Effect::Write;
    type Output = ReorderOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_reorder(app, self.order, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Moves a conversation into a custom sidebar section (or back to built-in groups) via
/// `sections.moveChannel`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MoveChannelToSection {
    /// Channel or direct message to move.
    pub channel: ChannelId,
    /// Target custom section ID, or `None` to return to Channels / Direct messages.
    #[serde(default)]
    pub section: Option<SectionId>,
    /// Optional manual position within a manually sorted custom section.
    #[serde(default)]
    pub position: Option<u32>,
}
impl_no_secret!(MoveChannelToSection { channel, section, position });

impl Action for MoveChannelToSection {
    const NAME: &'static str = "sections.move_channel";
    const DESCRIPTION: &'static str = "Move a conversation into a custom sidebar section or back to its default group.";
    const EFFECT: Effect = Effect::Write;
    type Output = MoveChannelOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_move_channel(app, self.channel, self.section, self.position, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

// Shared dispatch helpers called by both actions and `sidebar.rs`.

/// Shared path for `sections.create`.
pub(crate) fn dispatch_create(
    app: &mut App,
    request: Create,
    on_done: impl FnOnce(&mut App, Result<SectionOutput, ApiError>) + Send + 'static,
) {
    app.backend.call(request, move |app, answer| {
        if let Ok(created) = &answer
            && let Some(home) = &mut app.home
        {
            home.store.sections_mut().apply_updated_at(created.seq, created.section.meta());
        }
        on_done(app, answer);
    });
}

/// Shared optimistic path for `sections.update`.
pub(crate) fn dispatch_update(
    app: &mut App,
    section: SectionId,
    name: Option<String>,
    emoji: Option<Option<String>>,
    collapsed: Option<bool>,
    sort: Option<SectionSort>,
    on_done: impl FnOnce(&mut App, Result<SectionOutput, ApiError>) + Send + 'static,
) {
    let local = app
        .home
        .as_mut()
        .and_then(|home| home.store.sections_mut().set_local_section(section, name.clone(), emoji.clone(), collapsed, sort));
    let request = Update {
        section,
        name: name.clone(),
        // `Some("")` clears an emoji on the server, while `None` leaves it unchanged.
        emoji: emoji.as_ref().map(|opt| opt.clone().unwrap_or_default()),
        collapsed,
        sort,
    };
    app.backend.call(request, move |app, answer| {
        if let Some(home) = &mut app.home {
            match &answer {
                Ok(updated) => {
                    let _ = home.store.sections_mut().apply_updated_at(updated.seq, updated.section.meta());
                }
                Err(_) => {
                    if let Some((previous, started_at)) = local {
                        home.store.sections_mut().rollback_section(
                            section,
                            started_at,
                            name.as_deref().map(|n| (n, previous.name)),
                            emoji.as_ref().map(|e| (e.as_deref(), previous.emoji)),
                            collapsed.map(|c| (c, previous.collapsed)),
                            sort.map(|s| (s, previous.sort)),
                        );
                    }
                }
            }
        }
        on_done(app, answer);
    });
}

/// Shared optimistic path for `sections.updateBuiltIn`.
pub(crate) fn dispatch_update_built_in(
    app: &mut App,
    group: BuiltInGroup,
    collapsed: Option<bool>,
    sort: Option<SectionSort>,
    on_done: impl FnOnce(&mut App, Result<BuiltInSectionOutput, ApiError>) + Send + 'static,
) {
    let local = app.home.as_mut().map(|home| home.store.sections_mut().set_local_built_in(group, collapsed, sort));
    app.backend.call(UpdateBuiltIn { group, collapsed, sort }, move |app, answer| {
        if let Some(home) = &mut app.home {
            match &answer {
                Ok(updated) => {
                    let _ = home.store.sections_mut().apply_built_in_updated_at(updated.seq, updated.section);
                }
                Err(_) => {
                    if let Some((previous, started_at)) = local {
                        home.store.sections_mut().rollback_built_in(
                            group,
                            started_at,
                            collapsed.map(|c| (c, previous.collapsed)),
                            sort.map(|s| (s, previous.sort)),
                        );
                    }
                }
            }
        }
        on_done(app, answer);
    });
}

/// Shared optimistic path for `sections.delete`.
pub(crate) fn dispatch_delete(app: &mut App, section: SectionId, on_done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static) {
    let local = app.home.as_mut().and_then(|home| home.store.sections_mut().delete_section_local(section));
    app.backend.call(Delete { section }, move |app, answer| {
        if answer.is_err()
            && let Some((removed, started_at)) = local
            && let Some(home) = &mut app.home
        {
            let joined: Vec<ChannelId> = home.store.channels().map(|e| e.channel.id).collect();
            home.store.sections_mut().rollback_deleted(removed, started_at, |ch| joined.contains(&ch));
        }
        on_done(app, answer);
    });
}

/// Shared optimistic path for `sections.reorder`.
pub(crate) fn dispatch_reorder(
    app: &mut App,
    order: Vec<SectionId>,
    on_done: impl FnOnce(&mut App, Result<ReorderOutput, ApiError>) + Send + 'static,
) {
    let local = app.home.as_mut().map(|home| home.store.sections_mut().reorder_local(&order));
    let sent_order = order.clone();
    app.backend.call(Reorder { order }, move |app, answer| {
        if let Some(home) = &mut app.home {
            match &answer {
                Ok(output) => {
                    let _ = home.store.sections_mut().apply_reordered_at(output.seq, &output.order);
                }
                Err(_) => {
                    if let Some((previous_order, started_at)) = local {
                        home.store.sections_mut().rollback_reordered(&sent_order, &previous_order, started_at);
                    }
                }
            }
        }
        on_done(app, answer);
    });
}

/// Shared optimistic path for `sections.moveChannel`.
pub(crate) fn dispatch_move_channel(
    app: &mut App,
    channel: ChannelId,
    section: Option<SectionId>,
    position: Option<u32>,
    on_done: impl FnOnce(&mut App, Result<MoveChannelOutput, ApiError>) + Send + 'static,
) {
    let pos_usize = position.map(|p| p as usize);
    let undo = app.home.as_mut().and_then(|home| home.store.sections_mut().move_channel_local(channel, section, pos_usize));
    app.backend.call(MoveChannel { channel, section, position }, move |app, answer| {
        if let Some(home) = &mut app.home {
            match &answer {
                Ok(output) => {
                    let joined: Vec<ChannelId> = home.store.channels().map(|e| e.channel.id).collect();
                    home.store
                        .sections_mut()
                        .apply_channel_moved_at(output.seq, channel, output.section, &output.order, |id| joined.contains(&id));
                }
                Err(_) => {
                    if let Some(undo) = undo {
                        home.store.sections_mut().rollback_channel_move(undo);
                    }
                }
            }
        }
        on_done(app, answer);
    });
}
