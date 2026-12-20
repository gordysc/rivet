//! Actions for workspace notification preferences, channel overrides, and local app preferences.

use rivet_client::store::PendingId;
use rivet_core::channel::Membership;
use rivet_core::member::Update;
use rivet_core::notify::{self, ChannelLevel, Get, Level, Preferences as NotificationPreferences, Set, SetChannel};
use rivet_core::{ApiError, ChannelId, WorkspaceId};
use serde::{Deserialize, Serialize};

use crate::actions::no_secret::impl_no_secret;
use crate::actions::{Action, ActionError, Effect, call_workspace_api, require_workspace};
use crate::app::App;
use crate::preferences::{Appearance, Density, EmojiSkinTone, Preferences, ThemeId, snap_text_size};
use crate::providers::Provider;

/// Reads the signed-in member's workspace notification preferences via `notifications.get`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GetNotifications {}
impl_no_secret!(GetNotifications {});

impl Action for GetNotifications {
    const NAME: &'static str = "notifications.get";
    const DESCRIPTION: &'static str = "Read workspace notification preferences for the signed-in member.";
    const EFFECT: Effect = Effect::Read;
    type Output = NotificationPreferences;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        call_workspace_api(app, Get {}, |_, answer| answer.map_err(ActionError::from), done);
    }
}

/// Updates workspace notification preferences (`None` leaves a field unchanged) via
/// `notifications.set`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SetNotifications {
    /// New workspace-wide default notification level (`all`, `mentions`, or `nothing`).
    #[serde(default)]
    pub level: Option<Level>,
    /// Notify for replies in followed threads.
    #[serde(default)]
    pub thread_replies: Option<bool>,
    /// Replacement keyword list (normalized and validated by [`notify::normalize_keywords`]).
    #[serde(default)]
    pub keywords: Option<Vec<String>>,
    /// Show message text in desktop notifications.
    #[serde(default)]
    pub show_preview: Option<bool>,
    /// Play a notification sound.
    #[serde(default)]
    pub sound: Option<bool>,
}
impl_no_secret!(SetNotifications { level, thread_replies, keywords, show_preview, sound });

impl Action for SetNotifications {
    const NAME: &'static str = "notifications.set";
    const DESCRIPTION: &'static str = "Update workspace notification level, keywords, previews, and sound.";
    const EFFECT: Effect = Effect::Write;
    type Output = NotificationPreferences;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        if self.level.is_none()
            && self.thread_replies.is_none()
            && self.keywords.is_none()
            && self.show_preview.is_none()
            && self.sound.is_none()
        {
            done(Err(ActionError::invalid("Provide at least one notification setting to update.")));
            return;
        }
        let keywords = match self.keywords {
            Some(raw) => match notify::normalize_keywords(&raw) {
                Ok(clean) => Some(clean),
                Err(error) => {
                    done(Err(ActionError::from(error)));
                    return;
                }
            },
            None => None,
        };
        let req =
            Set { level: self.level, thread_replies: self.thread_replies, keywords, show_preview: self.show_preview, sound: self.sound };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_set_notifications(app, req, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Updates per-channel notification overrides via `channels.setNotifications`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SetChannelNotifications {
    /// Channel to update.
    pub channel: ChannelId,
    /// Per-channel level override (`default`, `all`, `mentions`, or `nothing`).
    #[serde(default)]
    pub level: Option<ChannelLevel>,
    /// Whether `@channel`, `@here`, and `@everyone` notify in this channel.
    #[serde(default)]
    pub mention_everyone: Option<bool>,
}
impl_no_secret!(SetChannelNotifications { channel, level, mention_everyone });

impl Action for SetChannelNotifications {
    const NAME: &'static str = "notifications.set_channel";
    const DESCRIPTION: &'static str = "Update per-channel notification overrides.";
    const EFFECT: Effect = Effect::Write;
    type Output = Membership;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        if self.level.is_none() && self.mention_everyone.is_none() {
            done(Err(ActionError::invalid("Provide level or mention_everyone to update.")));
            return;
        }
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_set_channel_notifications(app, self.channel, self.level, self.mention_everyone, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Reads the local desktop app preferences kept on this computer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GetPreferences {}
impl_no_secret!(GetPreferences {});

impl Action for GetPreferences {
    const NAME: &'static str = "preferences.get";
    const DESCRIPTION: &'static str = "Read local desktop appearance, layout, and accessibility preferences.";
    const EFFECT: Effect = Effect::Read;
    type Output = Preferences;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        done(Ok(app.preferences.clone()));
    }
}

/// Updates any subset of local desktop preferences kept on this computer and saves them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SetPreferences {
    /// Light, dark, or system colour mode.
    #[serde(default)]
    pub appearance: Option<Appearance>,
    /// Sidebar and accent colour theme.
    #[serde(default)]
    pub theme: Option<ThemeId>,
    /// Message list layout density.
    #[serde(default)]
    pub density: Option<Density>,
    /// Text scale percentage (snapped to supported steps from 85 to 150).
    #[serde(default)]
    pub text_size: Option<u16>,
    /// Reduced-motion override: omit to keep, `null` to follow system, or `true`/`false`.
    #[serde(default, skip_serializing_if = "Update::is_keep")]
    pub reduced_motion: Update<bool>,
    /// Always underline links in messages.
    #[serde(default)]
    pub underline_links: Option<bool>,
    /// Draft-refining AI provider: omit to keep, `null` to turn off, or a [`Provider`].
    #[serde(default, skip_serializing_if = "Update::is_keep")]
    pub refine_with: Update<Provider>,
    /// Show link preview cards and message expansions below messages.
    #[serde(default)]
    pub show_link_previews: Option<bool>,
    /// Show images inside external link preview cards.
    #[serde(default)]
    pub show_link_preview_images: Option<bool>,
    /// Preferred emoji skin tone.
    #[serde(default)]
    pub emoji_skin_tone: Option<EmojiSkinTone>,
}
impl_no_secret!(SetPreferences {
    appearance,
    theme,
    density,
    text_size,
    reduced_motion,
    underline_links,
    refine_with,
    show_link_previews,
    show_link_preview_images,
    emoji_skin_tone,
});

impl Action for SetPreferences {
    const NAME: &'static str = "preferences.set";
    const DESCRIPTION: &'static str = "Update local appearance, theme, text size, accessibility, and preview preferences.";
    const EFFECT: Effect = Effect::Window;
    type Output = Preferences;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let mut changed = self.appearance.is_some_and(|appearance| app.apply_appearance(appearance, None));
        let mut previews_changed = false;
        if let Some(theme) = self.theme
            && app.preferences.theme != theme
        {
            app.preferences.theme = theme;
            changed = true;
        }
        if let Some(density) = self.density
            && app.preferences.density != density
        {
            app.preferences.density = density;
            changed = true;
        }
        if let Some(size) = self.text_size {
            let snapped = snap_text_size(size);
            if app.preferences.text_size != snapped {
                app.preferences.text_size = snapped;
                changed = true;
            }
        }
        match self.reduced_motion {
            Update::Keep => {}
            Update::Clear => {
                if app.preferences.reduced_motion.is_some() {
                    app.preferences.reduced_motion = None;
                    changed = true;
                }
            }
            Update::Set(on) => {
                if app.preferences.reduced_motion != Some(on) {
                    app.preferences.reduced_motion = Some(on);
                    changed = true;
                }
            }
        }
        if let Some(underline) = self.underline_links
            && app.preferences.underline_links != underline
        {
            app.preferences.underline_links = underline;
            changed = true;
        }
        match self.refine_with {
            Update::Keep => {}
            Update::Clear => {
                if app.preferences.refine_with.is_some() {
                    app.refine_with(None);
                    changed = true;
                }
            }
            Update::Set(provider) => {
                if app.preferences.refine_with != Some(provider) {
                    app.refine_with(Some(provider));
                    changed = true;
                }
            }
        }
        if let Some(show) = self.show_link_previews
            && app.preferences.show_link_previews != show
        {
            app.preferences.show_link_previews = show;
            changed = true;
            previews_changed = true;
        }
        if let Some(show) = self.show_link_preview_images
            && app.preferences.show_link_preview_images != show
        {
            app.preferences.show_link_preview_images = show;
            changed = true;
            previews_changed = true;
        }
        if let Some(tone) = self.emoji_skin_tone
            && app.preferences.emoji_skin_tone != tone
        {
            app.preferences.emoji_skin_tone = tone;
            changed = true;
        }
        if changed {
            app.save_preferences();
        }
        if previews_changed {
            app.request_preview_images();
        }
        done(Ok(app.preferences.clone()));
    }
}

// Shared dispatch helpers called by both actions and `notifications.rs`.

/// Shared optimistic path for `notifications.set`.
pub(crate) fn dispatch_set_notifications(
    app: &mut App,
    request: Set,
    on_done: impl FnOnce(&mut App, Result<NotificationPreferences, ApiError>) + Send + 'static,
) {
    let Some(home) = &mut app.home else {
        on_done(app, Err(ApiError::invalid("Open a workspace first.")));
        return;
    };
    let workspace = home.store.workspace().id;
    let mut pending_ids: Vec<PendingId> = Vec::new();
    if let Some(level) = request.level {
        pending_ids.push(home.store.begin_notifications_level(level));
    }
    if let Some(enabled) = request.thread_replies {
        pending_ids.push(home.store.begin_notifications_thread_replies(enabled));
    }
    if let Some(ref keywords) = request.keywords {
        pending_ids.push(home.store.begin_notifications_keywords(keywords.clone()));
    }
    if let Some(enabled) = request.show_preview {
        pending_ids.push(home.store.begin_notifications_show_preview(enabled));
    }
    if let Some(enabled) = request.sound {
        pending_ids.push(home.store.begin_notifications_sound(enabled));
    }
    app.backend.call(request, move |app, answer| {
        if app.home.as_ref().is_some_and(|home| home.store.workspace().id == workspace)
            && let Some(home) = &mut app.home
        {
            match &answer {
                Ok(_) => {
                    for pid in pending_ids {
                        home.store.finish_notifications(pid);
                    }
                }
                Err(_) => {
                    for pid in pending_ids {
                        home.store.fail_pending(pid);
                    }
                }
            }
        }
        on_done(app, answer);
    });
}

/// Shared optimistic path for `channels.setNotifications`.
pub(crate) fn dispatch_set_channel_notifications(
    app: &mut App,
    channel: ChannelId,
    level: Option<ChannelLevel>,
    mention_everyone: Option<bool>,
    on_done: impl FnOnce(&mut App, Result<Membership, ApiError>) + Send + 'static,
) {
    let Some(home) = &mut app.home else {
        on_done(app, Err(ApiError::invalid("Open a workspace first.")));
        return;
    };
    let workspace = home.store.workspace().id;
    let level_pid = level.and_then(|lvl| home.store.begin_channel_notification_level(channel, lvl));
    let mention_pid = mention_everyone.and_then(|on| home.store.begin_channel_mention_everyone(channel, on));
    app.backend.call(SetChannel { channel, level, mention_everyone }, move |app, answer| {
        settle_channel_notifications(app, workspace, level_pid, mention_pid, &answer);
        on_done(app, answer);
    });
}

/// Settles or rolls back optimistic per-channel notification overrides.
fn settle_channel_notifications(
    app: &mut App,
    workspace: WorkspaceId,
    level_pid: Option<PendingId>,
    mention_pid: Option<PendingId>,
    answer: &Result<Membership, ApiError>,
) {
    if app.home.as_ref().is_none_or(|home| home.store.workspace().id != workspace) {
        return;
    }
    if let Some(home) = &mut app.home {
        match answer {
            Ok(_) => {
                if let Some(pid) = level_pid {
                    home.store.finish_channel_notification_level(pid);
                }
                if let Some(pid) = mention_pid {
                    home.store.finish_channel_mention_everyone(pid);
                }
            }
            Err(_) => {
                if let Some(pid) = level_pid {
                    home.store.fail_pending(pid);
                }
                if let Some(pid) = mention_pid {
                    home.store.fail_pending(pid);
                }
            }
        }
    }
}

/// Changes local agent access. Only the person at the window can use this action.
#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SetMcp {
    /// Whether to serve read tools under this computer account.
    pub enabled: bool,
}
impl_no_secret!(SetMcp { enabled });

impl Action for SetMcp {
    const NAME: &'static str = "preferences.set_mcp";
    const DESCRIPTION: &'static str = "Allow or stop local access through MCP.";
    const EFFECT: Effect = Effect::Local;
    type Output = Preferences;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Preferences, ActionError>) + Send + 'static) {
        app.preferences.mcp = self.enabled;
        // An earlier test says nothing about the new state.
        app.agents.test = None;
        if let Some(service) = &mut app.mcp {
            service.set_enabled(self.enabled);
        }
        if !self.enabled {
            crate::mcp::cancel(app);
        }
        app.save_preferences();
        done(Ok(app.preferences.clone()));
    }
}
