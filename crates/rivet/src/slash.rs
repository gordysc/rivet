//! Commands in channel and thread drafts. Only a successful command consumes its original draft.

mod time;

use crate::actions::{channels, later, messages, profile};
use crate::app::{App, Home, Place};
use crate::compose;
use crate::pages::details::Tab;
use crate::ui::dialogs::Confirm;
use rivet_client::store::ChannelPatch;
use rivet_core::channel::{self, Permissions};
use rivet_core::commands::{self, AvailableCommand, CommandSource, CommandTarget};
use rivet_core::member::{Status, Update};
use rivet_core::message::{Post, PostKind};
use rivet_core::{ApiError, MemberId, WorkspaceId};
use rune::TextEdit;
use std::collections::{HashMap, HashSet};

/// Local suggestions work before the first network reply and while offline.
pub(crate) fn builtins() -> impl Iterator<Item = AvailableCommand> {
    commands::BUILT_IN_COMMANDS.iter().map(|c| AvailableCommand {
        name: c.name.into(),
        description: c.description.into(),
        usage_hint: c.usage_hint.into(),
        source: CommandSource::BuiltIn,
    })
}

/// One workspace's menu and the state of each independent message box.
pub(crate) struct Commands {
    /// Sorted menu entries without callback URLs.
    pub available: Vec<AvailableCommand>,
    /// Whether this workspace has received a list.
    pub loaded: bool,
    /// Whether a refresh is outstanding.
    pub loading: bool,
    /// Reject older answers after another refresh.
    generation: u64,
    /// A pasted app command can arrive before the first menu reply.
    waiting: HashMap<Place, Invocation>,
    /// Places awaiting a command answer.
    pub running: HashSet<Place>,
    /// Instructions shown until the next edit.
    pub errors: HashMap<Place, String>,
}

impl Default for Commands {
    fn default() -> Self {
        Self {
            available: builtins().collect(),
            loaded: false,
            loading: false,
            generation: 0,
            waiting: HashMap::new(),
            running: HashSet::new(),
            errors: HashMap::new(),
        }
    }
}

/// A snapshot for a confirmation or callback. The draft may change while we wait.
#[derive(Clone)]
struct Invocation {
    /// Workspace that owns the draft.
    workspace: WorkspaceId,
    /// Channel and optional thread.
    place: Place,
    /// Includes the IDs of picked people and channels. Never include this in diagnostics.
    original: String,
}

impl Invocation {
    /// Checks the workspace as well as the draft before clearing or sending anything.
    fn current(&self, app: &App) -> bool {
        app.home.as_ref().is_some_and(|h| {
            h.store.workspace().id == self.workspace && h.drafts.get(&self.place).is_some_and(|d| compose::to_markup(d) == self.original)
        })
    }

    /// Reserves this composer until the API answers.
    fn begin(&self, app: &mut App) -> bool {
        self.current(app) && app.home.as_mut().is_some_and(|h| h.slash.running.insert(self.place))
    }

    /// Returns a typed callback for the same dispatch helpers that buttons use.
    fn done<T>(self) -> impl FnOnce(&mut App, Result<T, ApiError>) {
        move |app, result| self.finish(app, result.map(|_| ()))
    }

    /// Releases only the original box. An edit made during the request wins.
    fn finish(self, app: &mut App, result: Result<(), ApiError>) {
        let Some(home) = app.home.as_mut().filter(|h| h.store.workspace().id == self.workspace) else { return };
        home.slash.running.remove(&self.place);
        if !self.current(app) {
            return;
        }
        let Some(home) = &mut app.home else { return };
        if let Err(error) = result {
            home.slash.errors.insert(self.place, error.message);
            return;
        }
        let draft = home.draft(self.place);
        let focused = draft.focused;
        *draft = TextEdit::default();
        draft.focused = focused;
        home.composers.remove(&self.place);
        home.slash.errors.remove(&self.place);
        home.drafts_dirty = true;
        home.typing_told = None;
        app.clear_synced_draft(self.place);
        app.changed();
    }

    /// Requires an explicit choice before a path or an unknown command can reach other people.
    fn unknown(self, app: &mut App) {
        app.confirm = Some(Confirm::new(
            "Send as a message?",
            "Rivet does not recognize this command. Everyone in the conversation can see the message.",
            "Send as message",
            move |app| {
                if self.current(app) {
                    app.send_as(self.place, None);
                }
            },
        ));
    }
}

impl App {
    /// Refreshes the current menu without dropping its entries while waiting.
    pub(crate) fn refresh_commands(&mut self) {
        let Some(home) = &mut self.home else { return };
        let workspace = home.store.workspace().id;
        home.slash.generation = home.slash.generation.wrapping_add(1);
        let generation = home.slash.generation;
        home.slash.loading = true;
        self.backend.call(commands::List {}, move |app, result| {
            let Some(h) = app.home.as_mut().filter(|h| h.store.workspace().id == workspace && h.slash.generation == generation) else {
                return;
            };
            h.slash.loading = false;
            if let Ok(list) = result {
                h.slash.available = list.commands;
                h.slash.loaded = true;
            }
            // Release the borrow on Home before running a command, which can change the window.
            let waiting = std::mem::take(&mut h.slash.waiting);
            for place in waiting.keys() {
                h.slash.running.remove(place);
            }
            for (place, invocation) in waiting {
                if invocation.current(app) {
                    app.send(place);
                }
            }
        });
    }

    /// Routes a leading slash before the normal send path can take files or clear the draft.
    pub(crate) fn run_slash(&mut self, place: Place) {
        let Some(home) = &mut self.home else { return };
        home.slash.errors.remove(&place);
        let draft = home.draft(place);
        let original = compose::to_markup(draft);
        let plain = commands::parse_command(&draft.text).map(|cmd| cmd.args).unwrap_or_default();
        let invocation = Invocation { workspace: home.store.workspace().id, place, original };
        let Some(cmd) = commands::parse_command(&invocation.original) else { return invocation.unknown(self) };
        if home.attach.has_files(place) && !matches!(cmd.name.as_str(), "me" | "shrug") {
            return invocation.finish(self, Err(ApiError::invalid("Remove the attachments before running a command.")));
        }
        if cmd.target == CommandTarget::App {
            if !home.slash.available.iter().any(|c| c.name == cmd.name && matches!(c.source, CommandSource::App { .. })) {
                if home.slash.loading && !home.slash.loaded {
                    home.slash.running.insert(place);
                    home.slash.waiting.insert(place, invocation);
                    return;
                }
                return invocation.unknown(self);
            }
            let text = rivet_core::markup::unescape(&cmd.args);
            if let Err(error) = commands::check_command_text(&text) {
                return invocation.finish(self, Err(error));
            }
            let request = commands::Run { channel: place.channel, thread: place.thread, command: cmd.name, text };
            if invocation.begin(self) {
                crate::actions::commands::dispatch_run(self, request, invocation.done());
            }
            return;
        }
        if let Err(error) = self.builtin(invocation.clone(), &cmd.name, &cmd.args, &plain) {
            invocation.finish(self, Err(error));
        }
    }

    /// Handles private command replies here. The gateway delivers dialogs and channel posts.
    pub(crate) fn command_answer(&mut self, answer: commands::RunOutput) {
        if let Some(reply) = answer.ephemeral {
            self.toast(reply.text);
        }
    }

    /// Checks the same permissions as Channel details before starting a write.
    fn builtin(&mut self, call: Invocation, name: &str, args: &str, plain: &str) -> Result<(), ApiError> {
        let place = call.place;
        let channel = place.channel;
        let invalid = ApiError::invalid;
        let Some(home) = &self.home else { return Ok(()) };
        let entry = home.store.channel(channel).ok_or_else(|| invalid("Open a channel first."))?;
        let me = home.store.me();
        let perms = Permissions::for_channel(me.role, me.id, &entry.channel, true);
        let allowed = match name {
            "archive" => perms.archive,
            "leave" => perms.leave,
            "remove" => perms.remove,
            "invite" => perms.invite,
            "rename" => perms.rename,
            "topic" | "purpose" => perms.edit_details,
            _ => true,
        };
        if !allowed {
            return Err(invalid("You cannot do that in this conversation. Ask a channel manager."));
        }
        if !args.is_empty() && commands::find_built_in_command(name).is_some_and(|c| c.usage_hint.is_empty()) {
            return Err(invalid("This command takes no arguments. Remove the extra text."));
        }
        match name {
            "me" | "shrug" => {
                if name == "me" && args.is_empty() {
                    return Err(invalid("Write an action after /me."));
                }
                let (kind, text) = message_body(name, args);
                if text.chars().count() > rivet_core::message::MAX_TEXT {
                    return Err(invalid("Shorten the message and try again."));
                }
                self.send_as(place, Some((kind, text)));
            }
            "help" => {
                let draft = self.draft(place);
                *draft = TextEdit::new("/");
                draft.focused = true;
                if let Some(h) = &mut self.home {
                    h.composers.remove(&place);
                }
                self.composer_changed(compose::ComposerTarget::Place(place));
            }
            "search" => {
                call.finish(self, Ok(()));
                self.show_search_query(plain.to_owned());
            }
            "who" => {
                call.finish(self, Ok(()));
                self.open_channel_details_for(channel, Tab::Members);
            }
            "archive" | "leave" | "remove" => {
                let member = if name == "remove" {
                    let (id, rest) = person(home, args)?;
                    if !rest.is_empty() {
                        return Err(invalid("Pick one person with @."));
                    }
                    Some(id)
                } else {
                    None
                };
                if let Some(id) = member {
                    if id == me.id {
                        return Err(invalid("Use /leave to leave the channel yourself."));
                    }
                    self.ask_remove_member_with(channel, id, move |app| {
                        if call.begin(app) {
                            channels::dispatch_remove_member(app, channel, id, call.clone().done());
                        }
                    });
                } else if name == "archive" {
                    self.ask_archive_channel_with(channel, move |app| {
                        if call.begin(app) {
                            channels::dispatch_set_archived(app, channel, true, call.clone().done());
                        }
                    });
                } else {
                    self.ask_leave_channel_with(channel, move |app| {
                        if call.begin(app) {
                            channels::dispatch_leave(app, channel, call.clone().done());
                        }
                    });
                }
            }
            "invite" | "dm" => {
                let (member, rest) = person(home, args)?;
                if name == "dm" && home.store.member(member).is_some_and(|m| m.bot) {
                    return Err(invalid("Choose a person to message. Apps cannot receive direct messages."));
                }
                let own = member == me.id;
                if name == "invite" && !rest.is_empty() {
                    return Err(invalid("Pick one person with @."));
                }
                if !call.begin(self) {
                    return Ok(());
                }
                if name == "invite" {
                    channels::dispatch_invite(self, channel, vec![member], call.done());
                } else {
                    let text = rest.to_owned();
                    channels::dispatch_open_direct(self, if own { vec![] } else { vec![member] }, move |app, reply| {
                        let entry = match reply {
                            Ok(entry) => entry,
                            Err(e) => return call.finish(app, Err(e)),
                        };
                        let channel = entry.channel.id;
                        if text.is_empty() {
                            call.finish(app, Ok(()));
                            app.entered(Ok(channel));
                            return;
                        }
                        let post = Post {
                            channel,
                            text,
                            thread: None,
                            broadcast: false,
                            nonce: uuid::Uuid::new_v4(),
                            files: vec![],
                            blocks: vec![],
                            kind: PostKind::Text,
                        };
                        messages::dispatch_post(app, post, move |app, reply| {
                            let sent = reply.is_ok();
                            call.finish(app, reply.map(|_| ()));
                            if sent {
                                app.entered(Ok(channel));
                            }
                        });
                    });
                }
            }
            "away" => {
                let away = !home.store.away();
                if call.begin(self) {
                    profile::dispatch_presence(self, away, call.done());
                }
            }
            "mute" => {
                let muted = !entry.membership.muted;
                if call.begin(self) {
                    channels::dispatch_set_preferences(self, channel, Some(muted), None, call.done());
                }
            }
            "clear" | "status" => {
                let status = if plain.is_empty() {
                    None
                } else {
                    let (emoji, text) =
                        plain.strip_prefix(':').and_then(|s| s.split_once(':')).map_or(("", plain), |(emoji, text)| (emoji, text.trim()));
                    if text.chars().count() > rivet_core::member::MAX_STATUS_TEXT || text.chars().any(char::is_control) {
                        return Err(invalid("Write a shorter status on one line."));
                    }
                    Some(Status { emoji: emoji.into(), text: text.into(), until: None, pause_notifications: false })
                };
                if call.begin(self) {
                    profile::dispatch_set_status(self, status, call.done());
                }
            }
            "dnd" => {
                let until = if plain == "off" {
                    Update::Clear
                } else {
                    Update::Set(
                        time::duration(if plain.is_empty() { "1 hour" } else { plain }, self.now)
                            .ok_or_else(|| invalid("Give a duration such as 20 minutes or 1h. Use off to resume."))?,
                    )
                };
                if call.begin(self) {
                    profile::dispatch_dnd(self, until, Update::Keep, call.done());
                }
            }
            "remind" => {
                let (note, due_at) = time::reminder(plain, self.now, &self.status_zone())
                    .ok_or_else(|| invalid("When should I remind you? Try “in 20 minutes”, “tomorrow at 9am” or “on Friday”."))?;
                let since = home.store.seq();
                let req = rivet_core::reminders::Create { text: note.into(), due_at, message: None };
                if call.begin(self) {
                    later::dispatch_create_reminder(self, req, since, move |app, reply| {
                        if reply.is_ok() {
                            app.toast(format!("Reminder set for {}.", crate::later::format_when(due_at, app.now, &app.status_zone())));
                        }
                        call.finish(app, reply.map(|_| ()));
                    });
                }
            }
            "rename" | "purpose" | "topic" => {
                if plain.is_empty() {
                    return Err(invalid("Enter the new value after the command."));
                }
                let name_value = if name == "rename" { Some(channel::normalize_name(plain)?) } else { None };
                let topic = (name == "topic").then(|| plain.to_owned());
                let purpose = (name == "purpose").then(|| plain.to_owned());
                let patch = ChannelPatch { name: name_value.clone(), topic: topic.clone(), purpose: purpose.clone(), ..Default::default() };
                let req = channel::Update { channel, name: name_value, topic, purpose };
                if call.begin(self) {
                    channels::dispatch_update(self, req, patch, call.done());
                }
            }
            _ => return Err(invalid("Update Rivet to use this command.")),
        }
        Ok(())
    }
}

/// Derives the same body for normal sends and for interrupted uploads restored on restart.
pub(crate) fn message_body(name: &str, args: &str) -> (PostKind, String) {
    match name {
        "me" => (PostKind::Action, args.to_owned()),
        "shrug" => (PostKind::Text, format!(r"{args} ¯\_(ツ)_/¯").trim().to_owned()),
        _ => (PostKind::Text, args.to_owned()),
    }
}

/// Picks an exact mention ID or one unambiguous typed name. The rest can be a DM.
fn person<'a>(home: &Home, args: &'a str) -> Result<(MemberId, &'a str), ApiError> {
    let (first, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    let mut matches = home.store.members().filter(|m| {
        !m.deactivated
            && (first == format!("<@{}>", m.id) || first.strip_prefix('@').is_some_and(|s| s.eq_ignore_ascii_case(&m.display_name)))
    });
    let Some(member) = matches.next() else { return Err(ApiError::invalid("Type @ and pick a person.")) };
    if matches.next().is_some() {
        return Err(ApiError::invalid("More than one person has that name. Pick one from the @ menu."));
    }
    Ok((member.id, rest.trim()))
}
