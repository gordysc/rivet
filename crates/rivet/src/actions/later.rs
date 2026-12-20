//! Actions for reminders, scheduled messages, synced drafts, and sent messages.

use jiff::Timestamp;
use rivet_core::drafts::{self, Clear, ClearOutput, List as DraftList, ListOutput as DraftListOutput, Set as DraftSet, SetOutput};
use rivet_core::message::{MAX_TEXT as MAX_MESSAGE_TEXT, Message};
use rivet_core::reminders::{
    Complete, Create as CreateReminderReq, Delete as DeleteReminderReq, List as ReminderList, ListOutput as ReminderListOutput,
    MAX_TEXT as MAX_REMINDER_TEXT, Reminder,
};
use rivet_core::scheduled::{
    Cancel, Create as CreateScheduledReq, Edit as EditScheduledReq, List as ScheduledList, ListOutput as ScheduledListOutput,
    ScheduledMessage, SendNow,
};
use rivet_core::search::{DEFAULT_PAGE, Messages, MessagesOutput, Sort};
use rivet_core::{ApiError, ChannelId, Empty, EventSeq, FileId, MessageId, ReminderId, ScheduledMessageId};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::actions::no_secret::impl_no_secret;
use crate::actions::{Action, ActionError, ActionErrorCode, Effect, ReadTarget, require_workspace, workspace_callback};
use crate::app::{App, Place};
use crate::later;

/// Lists reminders for the signed-in member via `reminders.list`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListReminders {
    /// Include completed reminders when `true`.
    #[serde(default)]
    pub include_completed: bool,
}
impl_no_secret!(ListReminders { include_completed });

impl Action for ListReminders {
    const NAME: &'static str = "reminders.list";
    const DESCRIPTION: &'static str = "List reminders for the signed-in member.";
    const EFFECT: Effect = Effect::Read;
    type Output = ReminderListOutput;

    fn execute_external(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        super::read_workspace(app, ReminderList { include_completed: self.include_completed }, done);
    }

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let include_completed = self.include_completed;
        let request_gen = app.home.as_mut().and_then(|home| {
            if !include_completed && (home.later.completed_reminders_loaded || home.later.show_completed_reminders) {
                return None;
            }
            home.later.reminders_request_gen = home.later.reminders_request_gen.wrapping_add(1);
            Some(home.later.reminders_request_gen)
        });
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_list_reminders(
            app,
            include_completed,
            move |app| {
                let Some(expected) = request_gen else { return false };
                app.home.as_ref().is_some_and(|home| {
                    home.later.reminders_request_gen == expected
                        && (include_completed || (!home.later.completed_reminders_loaded && !home.later.show_completed_reminders))
                })
            },
            move |app, answer| {
                app.actions.finish(id);
                if include_completed
                    && matches!(answer, Ok((_, true)))
                    && let Some(home) = &mut app.home
                    && home.store.workspace().id == workspace
                {
                    home.later.completed_reminders_loaded = true;
                }
                completion.resolve(answer.map(|(output, _)| output).map_err(ActionError::from));
            },
        );
    }
}

/// Creates a reminder (standalone or linked to a message) via `reminders.create`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CreateReminder {
    /// What to be reminded about. May be empty when `message` is provided.
    #[serde(default)]
    pub text: String,
    /// Future instant when the reminder becomes due.
    #[schemars(with = "String")]
    pub due_at: Timestamp,
    /// Optional message to link to this reminder.
    #[serde(default)]
    pub message: Option<MessageId>,
}
impl_no_secret!(CreateReminder { text, due_at, message });

impl Action for CreateReminder {
    const NAME: &'static str = "reminders.create";
    const DESCRIPTION: &'static str = "Create a standalone or message-linked reminder.";
    const EFFECT: Effect = Effect::Write;
    type Output = Reminder;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        if let Err(reason) = later::require_future(self.due_at, app.now) {
            done(Err(ActionError::invalid(reason)));
            return;
        }
        let text = self.text.trim().to_owned();
        if self.message.is_none() && text.is_empty() {
            done(Err(ActionError::invalid("Write what to be reminded about.")));
            return;
        }
        if text.chars().count() > MAX_REMINDER_TEXT {
            done(Err(ActionError::invalid(format!("Reminders can be up to {MAX_REMINDER_TEXT} characters."))));
            return;
        }
        let since = app.home.as_ref().map_or(EventSeq::ZERO, |home| home.store.seq());
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_create_reminder(app, CreateReminderReq { text, due_at: self.due_at, message: self.message }, since, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Marks a reminder as completed via `reminders.complete`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CompleteReminder {
    /// Reminder ID to mark completed.
    pub reminder: ReminderId,
}
impl_no_secret!(CompleteReminder { reminder });

impl Action for CompleteReminder {
    const NAME: &'static str = "reminders.complete";
    const DESCRIPTION: &'static str = "Mark a reminder as completed.";
    const EFFECT: Effect = Effect::Write;
    type Output = Reminder;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_complete_reminder(app, self.reminder, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Permanently deletes a reminder via `reminders.delete`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DeleteReminder {
    /// Reminder ID to delete.
    pub reminder: ReminderId,
}
impl_no_secret!(DeleteReminder { reminder });

impl Action for DeleteReminder {
    const NAME: &'static str = "reminders.delete";
    const DESCRIPTION: &'static str = "Delete a reminder.";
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
        dispatch_delete_reminder(app, self.reminder, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Lists pending and failed scheduled messages via `scheduled.list`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListScheduled {
    /// Optional channel filter; omit to list scheduled messages across all channels.
    #[serde(default)]
    pub channel: Option<ChannelId>,
}
impl_no_secret!(ListScheduled { channel });

impl Action for ListScheduled {
    const NAME: &'static str = "scheduled.list";
    const DESCRIPTION: &'static str = "List pending and failed scheduled messages.";
    const EFFECT: Effect = Effect::Read;
    type Output = ScheduledListOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        super::read_workspace(app, ScheduledList { channel: self.channel }, done);
    }
}

/// Schedules a message or thread reply to be sent later via `scheduled.create`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CreateScheduled {
    /// Destination channel.
    pub channel: ChannelId,
    /// Message text in `mrkdwn` format. May be empty when `files` is non-empty.
    #[serde(default)]
    pub text: String,
    /// Optional thread root message ID.
    #[serde(default)]
    pub thread: Option<MessageId>,
    /// Also send a thread reply to the main channel timeline.
    #[serde(default)]
    pub broadcast: bool,
    /// Already-uploaded file IDs to attach.
    #[serde(default)]
    pub files: Vec<FileId>,
    /// Future instant when the server should post the message.
    #[schemars(with = "String")]
    pub send_at: Timestamp,
}
impl_no_secret!(CreateScheduled { channel, text, thread, broadcast, files, send_at });

impl Action for CreateScheduled {
    const NAME: &'static str = "scheduled.create";
    const DESCRIPTION: &'static str = "Schedule a message to be sent at a future time.";
    const EFFECT: Effect = Effect::Write;
    type Output = ScheduledMessage;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        if let Err(reason) = later::require_future(self.send_at, app.now) {
            done(Err(ActionError::invalid(reason)));
            return;
        }
        let text = self.text.trim().to_owned();
        if text.is_empty() && self.files.is_empty() {
            done(Err(ActionError::invalid("Write a message or attach a file before scheduling.")));
            return;
        }
        if text.chars().count() > MAX_MESSAGE_TEXT {
            done(Err(ActionError::invalid(format!("Messages can be up to {MAX_MESSAGE_TEXT} characters."))));
            return;
        }
        let since = app.home.as_ref().map_or(EventSeq::ZERO, |home| home.store.seq());
        let req = CreateScheduledReq {
            channel: self.channel,
            text,
            thread: self.thread,
            broadcast: self.thread.is_some() && self.broadcast,
            files: self.files,
            send_at: self.send_at,
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_create_scheduled(app, req, since, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Edits a pending scheduled message's text, send time, broadcast flag, or attachments.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EditScheduled {
    /// Pending scheduled message ID to edit.
    pub scheduled: ScheduledMessageId,
    /// Replacement message text, or `None` to leave unchanged.
    #[serde(default)]
    pub text: Option<String>,
    /// Replacement future send time, or `None` to leave unchanged.
    #[serde(default)]
    #[schemars(with = "Option<String>")]
    pub send_at: Option<Timestamp>,
    /// Replacement thread broadcast flag, or `None` to leave unchanged.
    #[serde(default)]
    pub broadcast: Option<bool>,
    /// Replacement attachment list, or `None` to leave unchanged.
    #[serde(default)]
    pub files: Option<Vec<FileId>>,
}
impl_no_secret!(EditScheduled { scheduled, text, send_at, broadcast, files });

impl Action for EditScheduled {
    const NAME: &'static str = "scheduled.edit";
    const DESCRIPTION: &'static str = "Edit a pending scheduled message.";
    const EFFECT: Effect = Effect::Write;
    type Output = ScheduledMessage;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        if let Some(send_at) = self.send_at
            && let Err(reason) = later::require_future(send_at, app.now)
        {
            done(Err(ActionError::invalid(reason)));
            return;
        }
        let text = self.text.map(|t| t.trim().to_owned());
        if let Some(ref text) = text
            && text.chars().count() > MAX_MESSAGE_TEXT
        {
            done(Err(ActionError::invalid(format!("Messages can be up to {MAX_MESSAGE_TEXT} characters."))));
            return;
        }
        let req = EditScheduledReq { scheduled: self.scheduled, text, send_at: self.send_at, broadcast: self.broadcast, files: self.files };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_edit_scheduled(app, req, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Immediately sends a pending scheduled message via `scheduled.sendNow`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SendScheduledNow {
    /// Pending scheduled message ID to send right away.
    pub scheduled: ScheduledMessageId,
}
impl_no_secret!(SendScheduledNow { scheduled });

impl Action for SendScheduledNow {
    const NAME: &'static str = "scheduled.send_now";
    const DESCRIPTION: &'static str = "Send a pending scheduled message immediately.";
    const EFFECT: Effect = Effect::Access;
    type Output = Message;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_send_scheduled_now(app, self.scheduled, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Cancels a pending scheduled message or dismisses a failed one via `scheduled.cancel`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CancelScheduled {
    /// Scheduled message ID to cancel.
    pub scheduled: ScheduledMessageId,
}
impl_no_secret!(CancelScheduled { scheduled });

impl Action for CancelScheduled {
    const NAME: &'static str = "scheduled.cancel";
    const DESCRIPTION: &'static str = "Cancel a scheduled message.";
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
        dispatch_cancel_scheduled(app, self.scheduled, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Lists synced drafts for the signed-in member via `drafts.list`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListDrafts {}
impl_no_secret!(ListDrafts {});

impl Action for ListDrafts {
    const NAME: &'static str = "drafts.list";
    const DESCRIPTION: &'static str = "List synced unsent drafts across channels and threads.";
    const EFFECT: Effect = Effect::Read;
    type Output = DraftListOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        super::read_workspace(app, DraftList {}, done);
    }
}

/// Checks that `place` holds no unsent text or files, or only text that an agent saved there.
///
/// # Errors
/// Returns an error when the person has something unsent in `place`.
fn agent_draft(app: &App, place: Place) -> Result<(), ActionError> {
    let Some(home) = &app.home else { return Ok(()) };
    let ours = app.agents.drafts.get(&place).map_or(&[][..], Vec::as_slice);
    // The composer holds what the person typed last. The synced draft can be older, or come from
    // another computer.
    let local = home.drafts.get(&place).map(|edit| edit.text.trim());
    let synced = home.store.draft(place.channel, place.thread).map(|draft| draft.text.trim());
    let free = |text: Option<&str>| text.is_none_or(|text| text.is_empty() || ours.iter().any(|known| known == text));
    if free(local) && free(synced) && !home.attach.has_files(place) {
        return Ok(());
    }
    Err(ActionError::new(
        ActionErrorCode::NotAllowed,
        "The person has an unsent message in that conversation. It stays as it is. Send a message, or ask the person.",
    ))
}

/// Saves a synced draft for `(channel, thread)` via `drafts.set` without touching open composer UI
/// fields or moving focus.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SetDraft {
    /// Channel the draft belongs to.
    pub channel: ChannelId,
    /// Optional thread root message ID.
    #[serde(default)]
    pub thread: Option<MessageId>,
    /// Draft text in `mrkdwn` format.
    pub text: String,
    /// Optional version from a prior draft read for optimistic concurrency.
    #[serde(default)]
    pub base_version: Option<EventSeq>,
}
impl_no_secret!(SetDraft { channel, thread, text, base_version });

impl Action for SetDraft {
    const NAME: &'static str = "drafts.set";
    const DESCRIPTION: &'static str = "Save a synced draft for a channel or thread.";
    const EFFECT: Effect = Effect::Write;
    type Output = SetOutput;

    /// Saves a draft from an agent, but never over text that the person wrote.
    fn execute_external(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let place = Place { channel: self.channel, thread: self.thread };
        if let Err(error) = agent_draft(app, place) {
            return done(Err(error));
        }
        self.save(app, true, done);
    }

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        self.save(app, false, done);
    }
}

impl SetDraft {
    /// Saves the draft. With `by_agent`, remembers whose text it is, so that an agent can change it later.
    fn save(self, app: &mut App, by_agent: bool, done: impl FnOnce(Result<SetOutput, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let text = self.text.trim().to_owned();
        if text.is_empty() {
            done(Err(ActionError::invalid("Draft text can't be empty. Use drafts.clear to remove a draft.")));
            return;
        }
        if text.chars().count() > MAX_MESSAGE_TEXT {
            done(Err(ActionError::invalid(format!("Drafts can be up to {MAX_MESSAGE_TEXT} characters."))));
            return;
        }
        let base_version =
            self.base_version.or_else(|| app.home.as_ref().and_then(|home| home.store.draft_version(self.channel, self.thread)));
        let place = Place { channel: self.channel, thread: self.thread };
        let claim = by_agent.then(|| (app.agents.draft_started(place, &text), text.clone()));
        let req = DraftSet { channel: self.channel, thread: self.thread, text, base_version };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_set_draft(app, req, move |app, answer| {
            app.actions.finish(id);
            let answer = answer.map(|(output, _)| output).map_err(ActionError::from);
            if let Some((new, text)) = claim {
                app.agents.draft_saved(place, &text, new, answer.as_ref().map(|_| ()));
            }
            completion.resolve(answer);
        });
    }
}

/// Clears a synced draft for `(channel, thread)` via `drafts.clear`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ClearDraft {
    /// Channel whose draft to clear.
    pub channel: ChannelId,
    /// Optional thread root message ID.
    #[serde(default)]
    pub thread: Option<MessageId>,
}
impl_no_secret!(ClearDraft { channel, thread });

impl Action for ClearDraft {
    const NAME: &'static str = "drafts.clear";
    const DESCRIPTION: &'static str = "Clear a synced draft for a channel or thread.";
    const EFFECT: Effect = Effect::Destroy;
    type Output = ClearOutput;

    /// Clears only a draft that an agent wrote.
    fn execute_external(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        match agent_draft(app, Place { channel: self.channel, thread: self.thread }) {
            Ok(()) => self.execute(app, done),
            Err(error) => done(Err(error)),
        }
    }

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        let workspace = match require_workspace(app) {
            Ok(id) => id,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let (id, completion) = app.actions.register(Some(workspace), done);
        dispatch_clear_draft(app, self.channel, self.thread, move |app, answer| {
            app.actions.finish(id);
            completion.resolve(answer.map_err(ActionError::from));
        });
    }
}

/// Lists messages the current member sent in this workspace, newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListSentMessages {
    /// Use the previous page's [`MessagesOutput::next`] to fetch older messages.
    #[serde(default)]
    pub after: Option<String>,
    /// Maximum number of hits. The default matches the Sent tab.
    #[serde(default)]
    pub limit: Option<u16>,
}
impl_no_secret!(ListSentMessages { after, limit });

impl Action for ListSentMessages {
    const NAME: &'static str = "messages.sent";
    const DESCRIPTION: &'static str = "List messages and replies you sent in readable channels, newest first.";
    const EFFECT: Effect = Effect::Read;
    type Output = MessagesOutput;

    fn execute(self, app: &mut App, done: impl FnOnce(Result<Self::Output, ActionError>) + Send + 'static) {
        if let Some(reply) = workspace_callback(app, done) {
            dispatch_list_sent(app, self, None, reply);
        }
    }
}

/// Searches for the current member's messages. Only a window request has a Sent tab generation.
pub(crate) fn dispatch_list_sent(
    app: &mut App,
    input: ListSentMessages,
    generation: Option<u64>,
    done: impl FnOnce(&mut App, Result<MessagesOutput, ApiError>) + Send + 'static,
) {
    let request = Messages {
        query: "from:me".into(),
        zone: app.zone.iana_name().map(str::to_owned),
        sort: Sort::Newest,
        after: input.after,
        limit: input.limit.or(Some(DEFAULT_PAGE)),
    };
    let target = if generation.is_some() { ReadTarget::Window } else { ReadTarget::Action };
    // Check the generation before the search helper records any file origins.
    crate::actions::search::dispatch_messages(
        app,
        request,
        target,
        move |app| generation.is_none_or(|expected| app.home.as_ref().is_some_and(|home| home.later.sent_gen == expected)),
        done,
    );
}

// Shared dispatch helpers called by both actions and existing `App` UI methods.

/// Shared path for `reminders.list`, checking `should_apply` before mutating
/// [`rivet_client::store::Store`] so superseded or open-only answers never overwrite newer state.
pub(crate) fn dispatch_list_reminders(
    app: &mut App,
    include_completed: bool,
    should_apply: impl FnOnce(&App) -> bool + Send + 'static,
    on_done: impl FnOnce(&mut App, Result<(ReminderListOutput, bool), ApiError>) + Send + 'static,
) {
    let workspace = app.home.as_ref().map(|home| home.store.workspace().id);
    app.backend.call(ReminderList { include_completed }, move |app, answer| {
        let same_workspace = app.home.as_ref().is_some_and(|home| Some(home.store.workspace().id) == workspace);
        let apply = same_workspace && should_apply(app);
        let mapped = answer.map(|output| {
            let stored = apply && app.home.as_mut().is_some_and(|home| home.store.set_reminders(output.clone()));
            (output, stored)
        });
        on_done(app, mapped);
    });
}

/// Shared path for `reminders.create`.
pub(crate) fn dispatch_create_reminder(
    app: &mut App,
    request: CreateReminderReq,
    since: EventSeq,
    on_done: impl FnOnce(&mut App, Result<Reminder, ApiError>) + Send + 'static,
) {
    app.backend.call(request, move |app, answer| {
        if let Ok(reminder) = &answer
            && let Some(home) = &mut app.home
        {
            home.store.apply_local_reminder(reminder.clone(), since);
        }
        on_done(app, answer);
    });
}

/// Shared optimistic path for `reminders.complete`.
pub(crate) fn dispatch_complete_reminder(
    app: &mut App,
    reminder: ReminderId,
    on_done: impl FnOnce(&mut App, Result<Reminder, ApiError>) + Send + 'static,
) {
    let now = app.now;
    let pending_id = app.home.as_mut().and_then(|home| home.store.begin_complete_reminder(reminder, now));
    app.backend.call(Complete { reminder }, move |app, answer| {
        if let (Some(home), Some(pid)) = (&mut app.home, pending_id) {
            match &answer {
                Ok(updated) => home.store.finish_reminder(pid, updated.clone()),
                Err(_) => home.store.fail_pending(pid),
            }
        }
        on_done(app, answer);
    });
    app.changed();
}

/// Shared optimistic path for `reminders.delete`.
pub(crate) fn dispatch_delete_reminder(
    app: &mut App,
    reminder: ReminderId,
    on_done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static,
) {
    let pending_id = app.home.as_mut().and_then(|home| home.store.begin_delete_reminder(reminder));
    app.backend.call(DeleteReminderReq { reminder }, move |app, answer| {
        if let (Some(home), Some(pid)) = (&mut app.home, pending_id) {
            match &answer {
                Ok(_) => home.store.finish_delete_reminder(pid),
                Err(_) => home.store.fail_pending(pid),
            }
        }
        on_done(app, answer);
    });
    app.changed();
}

/// Shared path for `scheduled.list`.
pub(crate) fn dispatch_list_scheduled(
    app: &mut App,
    channel: Option<ChannelId>,
    on_done: impl FnOnce(&mut App, Result<ScheduledListOutput, ApiError>) + Send + 'static,
) {
    app.backend.call(ScheduledList { channel }, move |app, answer| {
        if let Ok(output) = &answer
            && let Some(home) = &mut app.home
        {
            let _ = home.store.set_scheduled(channel, output.clone());
        }
        on_done(app, answer);
    });
}

/// Shared path for `scheduled.create`.
pub(crate) fn dispatch_create_scheduled(
    app: &mut App,
    request: CreateScheduledReq,
    since: EventSeq,
    on_done: impl FnOnce(&mut App, Result<ScheduledMessage, ApiError>) + Send + 'static,
) {
    let workspace = app.home.as_ref().map(|home| home.store.workspace().id);
    app.backend.call(request, move |app, answer| {
        if let Ok(scheduled) = &answer
            && let Some(home) = &mut app.home
            && Some(home.store.workspace().id) == workspace
        {
            home.store.apply_local_scheduled(scheduled.clone(), since);
        }
        on_done(app, answer);
    });
}

/// Shared optimistic path for `scheduled.edit`.
pub(crate) fn dispatch_edit_scheduled(
    app: &mut App,
    request: EditScheduledReq,
    on_done: impl FnOnce(&mut App, Result<ScheduledMessage, ApiError>) + Send + 'static,
) {
    let now = app.now;
    let pending_id = app.home.as_mut().and_then(|home| {
        home.store.begin_edit_scheduled(
            request.scheduled,
            request.text.clone(),
            request.send_at,
            request.broadcast,
            request.files.clone(),
            now,
        )
    });
    app.backend.call(request, move |app, answer| {
        if let (Some(home), Some(pid)) = (&mut app.home, pending_id) {
            match &answer {
                Ok(updated) => home.store.finish_scheduled(pid, updated.clone()),
                Err(_) => home.store.fail_pending(pid),
            }
        }
        on_done(app, answer);
    });
}

/// Shared optimistic path for `scheduled.sendNow`.
pub(crate) fn dispatch_send_scheduled_now(
    app: &mut App,
    scheduled: ScheduledMessageId,
    on_done: impl FnOnce(&mut App, Result<Message, ApiError>) + Send + 'static,
) {
    let pending_id = app.home.as_mut().and_then(|home| home.store.begin_remove_scheduled(scheduled));
    app.backend.call(SendNow { scheduled }, move |app, answer| {
        if let Some(home) = &mut app.home {
            match &answer {
                Ok(posted) => {
                    if let Some(pid) = pending_id {
                        home.store.finish_remove_scheduled(pid);
                    }
                    home.store.post_finished(Uuid::nil(), posted.clone());
                }
                Err(_) => {
                    if let Some(pid) = pending_id {
                        home.store.fail_pending(pid);
                    }
                }
            }
        }
        on_done(app, answer);
    });
    app.changed();
}

/// Shared optimistic path for `scheduled.cancel`.
pub(crate) fn dispatch_cancel_scheduled(
    app: &mut App,
    scheduled: ScheduledMessageId,
    on_done: impl FnOnce(&mut App, Result<Empty, ApiError>) + Send + 'static,
) {
    let pending_id = app.home.as_mut().and_then(|home| home.store.begin_remove_scheduled(scheduled));
    app.backend.call(Cancel { scheduled }, move |app, answer| {
        if let (Some(home), Some(pid)) = (&mut app.home, pending_id) {
            match &answer {
                Ok(_) => home.store.finish_remove_scheduled(pid),
                Err(_) => home.store.fail_pending(pid),
            }
        }
        on_done(app, answer);
    });
    app.changed();
}

/// Shared path for `drafts.list`.
pub(crate) fn dispatch_list_drafts(app: &mut App, on_done: impl FnOnce(&mut App, Result<DraftListOutput, ApiError>) + Send + 'static) {
    app.backend.call(DraftList {}, move |app, answer| {
        if let Ok(output) = &answer
            && let Some(home) = &mut app.home
        {
            let _ = home.store.set_drafts(output.clone());
        }
        on_done(app, answer);
    });
}

/// Shared path for `drafts.set`, reporting `(output, applied)` where `applied` is `false` when a
/// newer server version superseded this save.
pub(crate) fn dispatch_set_draft(
    app: &mut App,
    request: DraftSet,
    on_done: impl FnOnce(&mut App, Result<(SetOutput, bool), ApiError>) + Send + 'static,
) {
    let (channel, thread) = (request.channel, request.thread);
    app.backend.call(request, move |app, answer| {
        let mapped = answer.map(|output| {
            let applied = app.home.as_mut().is_some_and(|home| home.store.apply_draft_set(channel, thread, output.clone()));
            (output, applied)
        });
        on_done(app, mapped);
    });
}

/// Shared path for `drafts.clear`.
pub(crate) fn dispatch_clear_draft(
    app: &mut App,
    channel: ChannelId,
    thread: Option<MessageId>,
    on_done: impl FnOnce(&mut App, Result<ClearOutput, ApiError>) + Send + 'static,
) {
    app.backend.call(Clear { channel, thread }, move |app, answer| {
        if let Ok(output) = &answer
            && let Some(home) = &mut app.home
        {
            let _ = home.store.apply_draft_clear(channel, thread, output.clone());
        }
        on_done(app, answer);
    });
}

// Keep `drafts` referenced for documentation clarity when reading this module.
const _: fn() = || {
    let _ = std::mem::size_of::<drafts::Draft>();
};
