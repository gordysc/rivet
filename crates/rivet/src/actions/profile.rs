//! Actions for member profile, presence, status, scheduled statuses, and do not disturb.

use jiff::Timestamp;
use jiff::tz::TimeZone;
use rivet_client::store::{MemberPatch, PendingId};
use rivet_core::member::{
    CancelScheduledStatus as CancelScheduledStatusReq, DndSchedule, EditScheduledStatus as EditScheduledStatusReq,
    ListScheduledStatuses as ListScheduledStatusesReq, MAX_DISPLAY_NAME, MAX_FULL_NAME, MAX_PHONE, MAX_PRONOUNS, MAX_STATUS_TEXT,
    MAX_TITLE, Member, ScheduleStatus as ScheduleStatusReq, ScheduledStatus, ScheduledStatusesOutput, SetDnd as SetDndReq,
    SetStatus as SetStatusReq, Status, Update, UpdateProfile as UpdateProfileReq,
};
use rivet_core::presence;
use rivet_core::{ApiError, Empty, MemberId, ScheduledStatusId, WorkspaceId};
use serde::{Deserialize, Serialize};

use crate::actions::no_secret::impl_no_secret;
use crate::actions::{Action, ActionError, Effect, require_workspace};
use crate::app::App;

/// Reads the signed-in member's own profile, presence, and do not disturb state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GetProfile {}
impl_no_secret!(GetProfile {});

/// Own-profile snapshot returned by [`GetProfile`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GetProfileOutput {
    /// Signed-in member's full profile record.
    pub member: Member,
    /// Whether the member manually set themselves to away.
    pub away: bool,
    /// Whether notifications are currently paused (via status, ad-hoc pause, or schedule).
    pub paused: bool,
}
impl_no_secret!(GetProfileOutput { member, away, paused });

impl Action for GetProfile {
    const NAME: &'static str = "profile.get";
    const DESCRIPTION: &'static str = "Read the signed-in member's profile, status, presence, and do not disturb state.";
    const EFFECT: Effect = Effect::Read;
    type Output = GetProfileOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Err(error) = require_workspace(app) {
            done(Err(error));
            return;
        }
        let Some(home) = &app.home else {
            done(Err(ActionError::no_workspace()));
            return;
        };
        let me = home.store.me();
        done(Ok(GetProfileOutput { member: me.clone(), away: home.store.away(), paused: me.is_paused(app.now) }));
    }
}

/// Updates a member's profile fields (`None` leaves a field unchanged) via `members.updateProfile`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UpdateProfile {
    /// Target member ID, or `None` to edit the signed-in member's own profile.
    #[serde(default)]
    pub member: Option<MemberId>,
    /// Replacement display name (cannot be empty).
    #[serde(default)]
    pub display_name: Option<String>,
    /// Replacement full name (cannot be empty).
    #[serde(default)]
    pub full_name: Option<String>,
    /// Replacement job title (empty string clears it).
    #[serde(default)]
    pub title: Option<String>,
    /// Replacement pronouns (empty string clears them).
    #[serde(default)]
    pub pronouns: Option<String>,
    /// Replacement phone number (empty string clears it).
    #[serde(default)]
    pub phone: Option<String>,
    /// Replacement IANA time zone name (empty string clears it).
    #[serde(default)]
    pub time_zone: Option<String>,
}
impl_no_secret!(UpdateProfile { member, display_name, full_name, title, pronouns, phone, time_zone });

impl Action for UpdateProfile {
    const NAME: &'static str = "profile.update";
    const DESCRIPTION: &'static str = "Update profile fields for the signed-in member or (as admin) another member.";
    const EFFECT: Effect = Effect::Write;
    type Output = Member;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let display_name = self.display_name.map(|s| s.trim().to_owned());
        let full_name = self.full_name.map(|s| s.trim().to_owned());
        let title = self.title.map(|s| s.trim().to_owned());
        let pronouns = self.pronouns.map(|s| s.trim().to_owned());
        let phone = self.phone.map(|s| s.trim().to_owned());
        let raw_tz = self.time_zone.map(|s| s.trim().to_owned());

        if display_name.is_none() && full_name.is_none() && title.is_none() && pronouns.is_none() && phone.is_none() && raw_tz.is_none() {
            done(Err(ActionError::invalid("Provide at least one profile field to update.")));
            return;
        }
        if let Err(problem) = validate_profile_patch(
            display_name.as_deref(),
            full_name.as_deref(),
            title.as_deref(),
            pronouns.as_deref(),
            phone.as_deref(),
            raw_tz.as_deref(),
        ) {
            done(Err(ActionError::invalid(problem)));
            return;
        }
        let canonical_tz = raw_tz.map(|tz| {
            if tz.is_empty() { String::new() } else { TimeZone::get(&tz).ok().and_then(|z| z.iana_name().map(str::to_owned)).unwrap_or(tz) }
        });
        let target_member = self.member.unwrap_or_else(|| app.home.as_ref().map_or(MemberId::new(), |h| h.store.me().id));
        let patch = MemberPatch {
            display_name: display_name.clone(),
            full_name: full_name.clone(),
            title: title.clone(),
            pronouns: pronouns.clone(),
            phone: phone.clone(),
            time_zone: canonical_tz.as_ref().map(|tz| (!tz.is_empty()).then(|| tz.clone())),
            ..MemberPatch::default()
        };
        let req = UpdateProfileReq { member: self.member, display_name, full_name, title, pronouns, phone, time_zone: canonical_tz };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_update_profile(app, target_member, req, patch, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Sets whether the signed-in member manually appears away across devices via `presence.set`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SetPresence {
    /// `true` to appear away, `false` to return to automatic presence.
    pub away: bool,
}
impl_no_secret!(SetPresence { away });

impl Action for SetPresence {
    const NAME: &'static str = "presence.set";
    const DESCRIPTION: &'static str = "Set whether the signed-in member manually appears away.";
    const EFFECT: Effect = Effect::Write;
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
        dispatch_presence(app, self.away, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Sets the signed-in member's current status via `members.setStatus`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SetStatus {
    /// Emoji short name without colons (such as `"palm_tree"`).
    #[serde(default)]
    pub emoji: String,
    /// Short status note (up to 100 characters).
    #[serde(default)]
    pub text: String,
    /// Optional instant when this status clears automatically.
    #[serde(default)]
    #[schemars(with = "Option<String>")]
    pub until: Option<Timestamp>,
    /// Pause notifications while this status is active.
    #[serde(default)]
    pub pause_notifications: bool,
}
impl_no_secret!(SetStatus { emoji, text, until, pause_notifications });

impl Action for SetStatus {
    const NAME: &'static str = "status.set";
    const DESCRIPTION: &'static str = "Set the signed-in member's current status.";
    const EFFECT: Effect = Effect::Write;
    type Output = Member;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let emoji = self.emoji.trim().trim_matches(':').to_owned();
        let text = self.text.trim().to_owned();
        if emoji.is_empty() && text.is_empty() {
            done(Err(ActionError::invalid("Pick an emoji or write a status.")));
            return;
        }
        if text.chars().count() > MAX_STATUS_TEXT {
            done(Err(ActionError::invalid(format!("Status text can be up to {MAX_STATUS_TEXT} characters."))));
            return;
        }
        if text.chars().any(char::is_control) {
            done(Err(ActionError::invalid("Status text must be one line.")));
            return;
        }
        let status = Status { emoji, text, until: self.until, pause_notifications: self.pause_notifications };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_set_status(app, Some(status), move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Clears the signed-in member's current status via `members.setStatus`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ClearStatus {}
impl_no_secret!(ClearStatus {});

impl Action for ClearStatus {
    const NAME: &'static str = "status.clear";
    const DESCRIPTION: &'static str = "Clear the signed-in member's current status.";
    const EFFECT: Effect = Effect::Write;
    type Output = Member;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_set_status(app, None, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Lists pending scheduled statuses for the signed-in member via `members.listScheduledStatuses`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListScheduledStatuses {}
impl_no_secret!(ListScheduledStatuses {});

impl Action for ListScheduledStatuses {
    const NAME: &'static str = "status.list_scheduled";
    const DESCRIPTION: &'static str = "List pending scheduled statuses for the signed-in member.";
    const EFFECT: Effect = Effect::Read;
    type Output = ScheduledStatusesOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let reload_gen = app.profile.scheduled.reload_gen;
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_list_scheduled_statuses(
            app,
            move |app| app.profile.scheduled.reload_gen == reload_gen,
            move |app, answer| {
                app.actions.finish(id);
                completion.resolve(answer.map_err(ActionError::from));
            },
        );
    }
}

/// Schedules a future status via `members.scheduleStatus`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ScheduleStatus {
    /// Emoji short name without colons.
    #[serde(default)]
    pub emoji: String,
    /// Short status note (up to 100 characters).
    #[serde(default)]
    pub text: String,
    /// Future instant when this status starts.
    #[schemars(with = "String")]
    pub starts_at: Timestamp,
    /// Optional instant when this status ends.
    #[serde(default)]
    #[schemars(with = "Option<String>")]
    pub ends_at: Option<Timestamp>,
    /// Pause notifications while this status lasts.
    #[serde(default)]
    pub pause_notifications: bool,
}
impl_no_secret!(ScheduleStatus { emoji, text, starts_at, ends_at, pause_notifications });

impl Action for ScheduleStatus {
    const NAME: &'static str = "status.schedule";
    const DESCRIPTION: &'static str = "Schedule a status to start at a future time.";
    const EFFECT: Effect = Effect::Write;
    type Output = ScheduledStatus;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let emoji = self.emoji.trim().trim_matches(':').to_owned();
        let text = self.text.trim().to_owned();
        if emoji.is_empty() && text.is_empty() {
            done(Err(ActionError::invalid("Pick an emoji or write a status.")));
            return;
        }
        if text.chars().count() > MAX_STATUS_TEXT {
            done(Err(ActionError::invalid(format!("Status text can be up to {MAX_STATUS_TEXT} characters."))));
            return;
        }
        if text.chars().any(char::is_control) {
            done(Err(ActionError::invalid("Status text must be one line.")));
            return;
        }
        if self.starts_at <= app.now {
            done(Err(ActionError::invalid("Choose a start time in the future.")));
            return;
        }
        if let Some(ends_at) = self.ends_at
            && ends_at <= self.starts_at
        {
            done(Err(ActionError::invalid("Choose an end time after the start time.")));
            return;
        }
        let req = ScheduleStatusReq {
            emoji,
            text,
            starts_at: self.starts_at,
            ends_at: self.ends_at,
            pause_notifications: self.pause_notifications,
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_schedule_status(app, req, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Edits a pending scheduled status via `members.editScheduledStatus`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EditScheduledStatus {
    /// Pending scheduled status ID to edit.
    pub scheduled: ScheduledStatusId,
    /// Replacement emoji short name, or `None` to leave unchanged.
    #[serde(default)]
    pub emoji: Option<String>,
    /// Replacement status note, or `None` to leave unchanged.
    #[serde(default)]
    pub text: Option<String>,
    /// Replacement future start time, or `None` to leave unchanged.
    #[serde(default)]
    #[schemars(with = "Option<String>")]
    pub starts_at: Option<Timestamp>,
    /// Change to end time: omit to keep, `null` to clear, or a timestamp to set.
    #[serde(default, skip_serializing_if = "Update::is_keep")]
    #[schemars(with = "Option<String>")]
    pub ends_at: Update<Timestamp>,
    /// Replacement pause-notifications setting, or `None` to leave unchanged.
    #[serde(default)]
    pub pause_notifications: Option<bool>,
}
impl_no_secret!(EditScheduledStatus { scheduled, emoji, text, starts_at, ends_at, pause_notifications });

impl Action for EditScheduledStatus {
    const NAME: &'static str = "status.edit_scheduled";
    const DESCRIPTION: &'static str = "Edit a pending scheduled status.";
    const EFFECT: Effect = Effect::Write;
    type Output = ScheduledStatus;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let emoji = self.emoji.map(|e| e.trim().trim_matches(':').to_owned());
        let text = self.text.map(|t| t.trim().to_owned());
        if let Some(ref text) = text {
            if text.chars().count() > MAX_STATUS_TEXT {
                done(Err(ActionError::invalid(format!("Status text can be up to {MAX_STATUS_TEXT} characters."))));
                return;
            }
            if text.chars().any(char::is_control) {
                done(Err(ActionError::invalid("Status text must be one line.")));
                return;
            }
        }
        if let Some(starts_at) = self.starts_at
            && starts_at <= app.now
        {
            done(Err(ActionError::invalid("Choose a start time in the future.")));
            return;
        }
        let req = EditScheduledStatusReq {
            scheduled: self.scheduled,
            emoji,
            text,
            starts_at: self.starts_at,
            ends_at: self.ends_at,
            pause_notifications: self.pause_notifications,
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_edit_scheduled_status(app, req, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Cancels a pending scheduled status via `members.cancelScheduledStatus`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CancelScheduledStatus {
    /// Pending scheduled status ID to cancel.
    pub scheduled: ScheduledStatusId,
}
impl_no_secret!(CancelScheduledStatus { scheduled });

impl Action for CancelScheduledStatus {
    const NAME: &'static str = "status.cancel_scheduled";
    const DESCRIPTION: &'static str = "Cancel a pending scheduled status.";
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
        dispatch_cancel_scheduled_status(app, self.scheduled, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Updates the signed-in member's do not disturb pause and/or daily schedule via `members.setDnd`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SetDnd {
    /// Ad-hoc pause deadline: omit to keep, `null` to resume immediately, or a timestamp to pause until.
    #[serde(default, skip_serializing_if = "Update::is_keep")]
    #[schemars(with = "Option<String>")]
    pub pause_until: Update<Timestamp>,
    /// Daily schedule: omit to keep, `null` to turn off, or a [`DndSchedule`] to set.
    #[serde(default, skip_serializing_if = "Update::is_keep")]
    pub schedule: Update<DndSchedule>,
}
impl_no_secret!(SetDnd { pause_until, schedule });

impl Action for SetDnd {
    const NAME: &'static str = "dnd.set";
    const DESCRIPTION: &'static str = "Pause or resume notifications, or update the daily do not disturb schedule.";
    const EFFECT: Effect = Effect::Write;
    type Output = Member;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        if self.pause_until.is_keep() && self.schedule.is_keep() {
            done(Err(ActionError::invalid("Provide pause_until or schedule to update.")));
            return;
        }
        if let Update::Set(ref schedule) = self.schedule {
            if schedule.start == schedule.end {
                done(Err(ActionError::invalid("Start and end times must be different.")));
                return;
            }
            if schedule.days.is_empty() {
                done(Err(ActionError::invalid("Pick at least one day for the schedule.")));
                return;
            }
        }
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_dnd(app, self.pause_until, self.schedule, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Validates optional profile fields before calling `members.updateProfile`.
fn validate_profile_patch(
    display_name: Option<&str>,
    full_name: Option<&str>,
    title: Option<&str>,
    pronouns: Option<&str>,
    phone: Option<&str>,
    tz: Option<&str>,
) -> Result<(), String> {
    if let Some(dn) = display_name {
        if dn.is_empty() {
            return Err("Enter a display name.".into());
        }
        if dn.chars().count() > MAX_DISPLAY_NAME {
            return Err(format!("Display name can be up to {MAX_DISPLAY_NAME} characters."));
        }
        if dn.chars().any(char::is_control) {
            return Err("Display name must be one line.".into());
        }
    }
    if let Some(full) = full_name {
        if full.is_empty() {
            return Err("Enter a full name.".into());
        }
        if full.chars().count() > MAX_FULL_NAME {
            return Err(format!("Full name can be up to {MAX_FULL_NAME} characters."));
        }
        if full.chars().any(char::is_control) {
            return Err("Full name must be one line.".into());
        }
    }
    for (label, val, max) in [("Title", title, MAX_TITLE), ("Pronouns", pronouns, MAX_PRONOUNS), ("Phone", phone, MAX_PHONE)] {
        if let Some(v) = val {
            if v.chars().count() > max {
                return Err(format!("{label} can be up to {max} characters."));
            }
            if v.chars().any(char::is_control) {
                return Err(format!("{label} must be one line."));
            }
        }
    }
    if let Some(tz) = tz
        && !tz.is_empty()
        && !TimeZone::get(tz).is_ok_and(|z| z.iana_name().is_some())
    {
        return Err("Use an IANA time zone name, such as America/New_York.".into());
    }
    Ok(())
}

// Shared dispatch helpers called by both actions and `pages/profile.rs`, `status.rs`, and `notifications.rs`.

/// Settles or rolls back an optimistic member update in [`rivet_client::store::Store`].
fn settle_member_update(app: &mut App, workspace: WorkspaceId, pending_id: Option<PendingId>, answer: &Result<Member, ApiError>) {
    let Some(pending_id) = pending_id else { return };
    if app.home.as_ref().is_none_or(|home| home.store.workspace().id != workspace) {
        return;
    }
    match answer {
        Ok(member) => {
            if let Some(home) = &mut app.home {
                home.store.finish_member_update(pending_id, member.clone());
            }
        }
        Err(_) => {
            if let Some(home) = &mut app.home {
                home.store.fail_pending(pending_id);
            }
        }
    }
}

/// Shared optimistic path for `members.updateProfile`.
pub(crate) fn dispatch_update_profile(
    app: &mut App,
    member: MemberId,
    request: UpdateProfileReq,
    patch: MemberPatch,
    on_done: impl FnOnce(&mut App, Result<Member, ApiError>) + Send + 'static,
) {
    let Some(home) = &mut app.home else {
        on_done(app, Err(ApiError::invalid("Open a workspace first.")));
        return;
    };
    let workspace = home.store.workspace().id;
    let pending_id = home.store.begin_member_update(member, patch);
    app.backend.call(request, move |app, answer| {
        settle_member_update(app, workspace, pending_id, &answer);
        on_done(app, answer);
    });
    app.changed();
}

/// Shared optimistic path for `presence.set`.
pub(crate) fn dispatch_presence(app: &mut App, away: bool, on_done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static) {
    let Some(home) = &mut app.home else {
        on_done(app, Err(ApiError::invalid("Open a workspace first.")));
        return;
    };
    let workspace = home.store.workspace().id;
    let pending_id = home.store.begin_away(away);
    app.backend.call(presence::Set { away }, move |app, answer| {
        if app.home.as_ref().is_some_and(|home| home.store.workspace().id == workspace)
            && let Some(home) = &mut app.home
        {
            match &answer {
                Ok(_) => home.store.finish_away(pending_id),
                Err(_) => home.store.fail_pending(pending_id),
            }
        }
        on_done(app, answer);
    });
    app.changed();
}

/// Shared optimistic path for `members.setStatus`.
pub(crate) fn dispatch_set_status(
    app: &mut App,
    status: Option<Status>,
    on_done: impl FnOnce(&mut App, Result<Member, ApiError>) + Send + 'static,
) {
    let Some(home) = &mut app.home else {
        on_done(app, Err(ApiError::invalid("Open a workspace first.")));
        return;
    };
    let workspace = home.store.workspace().id;
    let me = home.store.me().id;
    let pending_id = home.store.begin_member_update(me, MemberPatch { status: Some(status.clone()), ..MemberPatch::default() });
    app.backend.call(SetStatusReq { status }, move |app, answer| {
        settle_member_update(app, workspace, pending_id, &answer);
        on_done(app, answer);
    });
    app.changed();
}

/// Shared path for `members.listScheduledStatuses`, checking workspace and `should_apply` before
/// mutating [`rivet_client::store::Store`] so superseded answers never overwrite newer state.
pub(crate) fn dispatch_list_scheduled_statuses(
    app: &mut App,
    should_apply: impl FnOnce(&App) -> bool + Send + 'static,
    on_done: impl FnOnce(&mut App, Result<ScheduledStatusesOutput, ApiError>) + Send + 'static,
) {
    let workspace = app.home.as_ref().map(|home| home.store.workspace().id);
    app.backend.call(ListScheduledStatusesReq::default(), move |app, answer| {
        if let Ok(output) = &answer
            && app.home.as_ref().is_some_and(|home| Some(home.store.workspace().id) == workspace)
            && should_apply(app)
            && let Some(home) = &mut app.home
        {
            let _ = home.store.set_scheduled_statuses(output.clone());
        }
        on_done(app, answer);
    });
}

/// Shared path for `members.scheduleStatus`.
pub(crate) fn dispatch_schedule_status(
    app: &mut App,
    request: ScheduleStatusReq,
    on_done: impl FnOnce(&mut App, Result<ScheduledStatus, ApiError>) + Send + 'static,
) {
    app.backend.call(request, on_done);
}

/// Shared path for `members.editScheduledStatus`.
pub(crate) fn dispatch_edit_scheduled_status(
    app: &mut App,
    request: EditScheduledStatusReq,
    on_done: impl FnOnce(&mut App, Result<ScheduledStatus, ApiError>) + Send + 'static,
) {
    app.backend.call(request, on_done);
}

/// Shared path for `members.cancelScheduledStatus`.
pub(crate) fn dispatch_cancel_scheduled_status(
    app: &mut App,
    scheduled: ScheduledStatusId,
    on_done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static,
) {
    app.backend.call(CancelScheduledStatusReq { scheduled }, on_done);
}

/// Shared optimistic path for `members.setDnd`.
pub(crate) fn dispatch_dnd(
    app: &mut App,
    pause_until: Update<Timestamp>,
    schedule: Update<DndSchedule>,
    on_done: impl FnOnce(&mut App, Result<Member, ApiError>) + Send + 'static,
) {
    let Some(home) = &mut app.home else {
        on_done(app, Err(ApiError::invalid("Open a workspace first.")));
        return;
    };
    let workspace = home.store.workspace().id;
    let me = home.store.me().id;
    let patch = MemberPatch {
        paused_until: match &pause_until {
            Update::Keep => None,
            Update::Clear => Some(None),
            Update::Set(ts) => Some(Some(*ts)),
        },
        dnd_schedule: match &schedule {
            Update::Keep => None,
            Update::Clear => Some(None),
            Update::Set(sched) => Some(Some(sched.clone())),
        },
        ..MemberPatch::default()
    };
    let pending_id = home.store.begin_member_update(me, patch);
    app.backend.call(SetDndReq { pause_until, schedule }, move |app, answer| {
        settle_member_update(app, workspace, pending_id, &answer);
        on_done(app, answer);
    });
    app.changed();
}
