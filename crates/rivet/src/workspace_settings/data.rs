//! Retention policies and owner-only legal holds.

use rivet_core::channel::Channel;
use rivet_core::compliance::{self, HoldTarget, RetentionPolicy};
use rivet_core::{ChannelId, LegalHoldId};
use rune::{TextEdit, Tx};

use super::Editor;
use crate::actions::ReadTarget;
use crate::actions::data;
use crate::app::{App, Home};

/// One retention editor and the current hold draft.
#[derive(Default)]
pub(crate) struct Data {
    /// None means the workspace default.
    pub channel: Option<ChannelId>,
    /// The workspace draft stays intact while the reader edits a channel.
    pub channel_days: TextEdit,
    /// Restore the workspace default for this channel.
    pub inherit: bool,
    /// Empty means keep forever.
    pub days: TextEdit,
    /// Member or channel lookup.
    pub search: TextEdit,
    /// The immutable scope of a new hold.
    pub target: Option<HoldTarget>,
    /// Human-readable case name.
    pub name: TextEdit,
    /// Why the content must stay.
    pub reason: TextEdit,
}

impl Data {
    /// Displays the existing policy without inventing an expiry date.
    pub(super) fn new(policy: RetentionPolicy) -> Self {
        Self { days: Self::period(policy), ..Default::default() }
    }

    /// Shows a blank field for indefinite retention.
    pub(crate) fn period(policy: RetentionPolicy) -> TextEdit {
        match policy {
            RetentionPolicy::Forever => TextEdit::default(),
            RetentionPolicy::Days(d) => TextEdit::new(d.to_string()),
        }
    }
}

/// A plain description of what the next cleanup removes.
pub(crate) fn policy_label(policy: RetentionPolicy) -> String {
    match policy {
        RetentionPolicy::Forever => "Keep messages until someone deletes them.".into(),
        RetentionPolicy::Days(days) => format!(
            "At each cleanup, Rivet deletes messages older than {days} {} and files that no other message shares.",
            if days == 1 { "day" } else { "days" }
        ),
    }
}

/// Shows both the source and effective duration on the channel details page.
pub(crate) fn retention_label(home: &Home, channel: &Channel) -> String {
    let rule = policy_label(channel.retention.unwrap_or(home.store.settings().message_retention));
    if channel.retention.is_none() { format!("Workspace default · {rule}") } else { rule }
}

impl App {
    /// Names the affected scope and resolves inheritance before the reader confirms.
    pub(crate) fn ask_retention(&mut self) {
        let (Some(home), Some(p)) = (&self.home, &mut self.workspace_settings) else { return };
        let editing_channel = p.editor == Some(Editor::Channel);
        let channel = if editing_channel { p.data.channel } else { None };
        let value = if editing_channel { &p.data.channel_days } else { &p.data.days };
        if p.editor == Some(Editor::Channel) && channel.is_none() {
            p.error = Some("Choose a channel first.".into());
            return;
        }
        let inherit = channel.is_some() && p.data.inherit;
        let policy = if inherit {
            home.store.settings().message_retention
        } else if value.text.trim().is_empty() {
            RetentionPolicy::Forever
        } else if let Ok(days) = value.text.trim().parse::<u32>()
            && let Ok(policy) = RetentionPolicy::Days(days).validate()
        {
            policy
        } else {
            p.error = Some("Enter 1 to 36,500 days or leave the field blank.".into());
            return;
        };
        let (name, scope) = if let Some(id) = channel {
            let Some(entry) = p.channel(home, id) else { return };
            (format!("#{}", entry.name), if inherit { "The workspace default applies." } else { "This replaces the workspace default." })
        } else {
            (home.store.workspace().name.clone(), "This affects all conversations without a separate rule.")
        };
        let detail = format!("{scope} {} Legal holds keep separate copies. You cannot undo deletions.", policy_label(policy));
        p.ask(format!("Change retention for {name}?"), detail, "Change retention", "retention-save", move |app| {
            if let Some(channel) = channel {
                app.save_data(compliance::SetChannelRetention { channel, retention: (!inherit).then_some(policy) });
            } else {
                app.save_retention(policy);
            }
        });
    }

    /// Saves the workspace default retention period through the shared action path.
    fn save_retention(&mut self, retention: RetentionPolicy) {
        let Some(id) = self.begin_settings() else { return };
        data::dispatch_set_retention(self, data::SetRetention { retention }, ReadTarget::Window, move |app, answer| {
            app.finish_data_call(id, answer, |app, _| app.settings_saved(None));
        });
    }

    /// Holds have no gateway events. Fetch the list after every change.
    pub(crate) fn load_holds(&mut self) {
        self.data_call(compliance::ListHolds { include_released: true }, |app, out| {
            if let Some(p) = &mut app.workspace_settings {
                p.holds = out.holds;
            }
        });
    }

    /// Requires confirmation before the server can discard preserved copies.
    pub(crate) fn ask_release(&mut self, hold: LegalHoldId) {
        let Some(p) = &mut self.workspace_settings else { return };
        let Some(case) = p.holds.iter().find(|h| h.id == hold && h.is_active()) else { return };
        p.ask(
            format!("Release “{}”?", case.name),
            "Rivet deletes the kept copies unless another hold protects them. You cannot undo this action.",
            "Release hold",
            format!("hold-release-{hold}"),
            move |app| app.save_data(compliance::ReleaseHold { hold }),
        );
    }

    /// Copies an existing name and reason without changing the target.
    pub(crate) fn edit_hold(&mut self, id: Option<LegalHoldId>, tx: &mut Tx) {
        let Some(p) = &mut self.workspace_settings else { return };
        p.data.search = TextEdit::default();
        let hold = p.holds.iter().find(|h| Some(h.id) == id);
        p.data.name = TextEdit::new(hold.map_or("", |h| &h.name));
        p.data.reason = TextEdit::new(hold.map_or("", |h| &h.reason));
        p.data.target = hold.map(|h| h.target);
        p.edit(Editor::Hold(id), id.map_or_else(|| "hold-new".into(), |id| format!("hold-edit-{id}")), tx);
    }

    /// Explains which member or channel the hold protects.
    pub(crate) fn ask_hold(&mut self) {
        let (Some(home), Some(p)) = (&self.home, &mut self.workspace_settings) else { return };
        let Some(Editor::Hold(id)) = p.editor else { return };
        let Some(target) = p.data.target else {
            p.error = Some("Choose a member or channel.".into());
            return;
        };
        let name = p.data.name.text.trim().to_owned();
        let reason = p.data.reason.text.trim().to_owned();
        if name.is_empty() || reason.is_empty() {
            p.error = Some("Enter a hold name and a reason.".into());
            return;
        }
        let scope = match target {
            HoldTarget::Member(id) => home.member_name(id).to_owned(),
            HoldTarget::Channel(id) => p.channel(home, id).map_or_else(|| "this channel".into(), |c| format!("#{}", c.name)),
        };
        p.ask(
            format!("Save the hold “{name}”?"),
            format!("Rivet keeps copies of edited and deleted content for {scope} until you release the hold."),
            "Save hold",
            "hold-save",
            move |app| {
                if let Some(hold) = id {
                    app.save_data(compliance::UpdateHold { hold, name: Some(name), reason: Some(reason) })
                } else {
                    app.save_data(compliance::CreateHold { name, reason, target })
                }
            },
        );
    }

    /// Each list has its own cursor. Ignore the repeated first page of an exhausted list.
    pub(crate) fn load_items(&mut self) {
        let Some(p) = &self.workspace_settings else { return };
        let Some(Editor::Items(hold)) = p.editor else { return };
        let after_message = p.items.as_ref().and_then(|i| i.next_message);
        let after_file = p.items.as_ref().and_then(|i| i.next_file);
        self.data_call(compliance::ListHoldItems { hold, after_message, after_file, limit: None }, move |app, out| {
            let Some(p) = &mut app.workspace_settings else { return };
            if let Some(items) = &mut p.items {
                if after_message.is_some() {
                    items.messages.extend(out.messages);
                    items.next_message = out.next_message;
                }
                if after_file.is_some() {
                    items.files.extend(out.files);
                    items.next_file = out.next_file;
                }
            } else {
                p.items = Some(out)
            }
        });
    }
}
