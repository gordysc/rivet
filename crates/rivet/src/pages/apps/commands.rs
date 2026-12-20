//! App managers edit slash commands and the interaction URL on the Commands tab.

use super::{
    ApiError, App, AppDetail, AppsMode, AppsState, BotApp, BotAppId, BotScope, Confirm, DetailTab, El, Key, Kit, Mods, Secret, TextEdit,
    TextInput, Tx, col, row, secret_card, settings, text, widgets,
};
use rivet_core::commands::{
    self, AppCommand, CreateCommand, DeleteCommand, GetInteractions, ListAppCommands, SetInteractions, UpdateCommand,
};
use rivet_core::{AppCommandId, Method};

/// State that lasts for one visit to the Commands tab.
#[derive(Default)]
pub(super) struct Settings {
    /// Commands in alphabetical order, including disabled ones.
    items: Vec<AppCommand>,
    /// Editable interaction URL.
    interaction: TextEdit,
    /// A saved URL can be removed even when the app has lost its scope.
    configured: bool,
    /// Number of outstanding initial reads.
    loading: u8,
    /// Whether to offer another attempt at loading the settings.
    retry: bool,
    /// Only one write can issue a signing secret at a time.
    saving: bool,
    /// A failed write leaves the form intact.
    pub(super) error: Option<String>,
    /// The command being added or edited.
    pub(super) form: Option<Form>,
    /// Only present until the manager dismisses it or leaves the tab.
    pub(super) secret: Option<Secret>,
}

/// Values typed by a manager. A new command has no ID yet.
#[derive(Default)]
pub(super) struct Form {
    /// Existing command to update.
    id: Option<AppCommandId>,
    /// Command without its leading slash.
    name: TextEdit,
    /// Short explanation shown in the menu.
    description: TextEdit,
    /// Optional example arguments.
    hint: TextEdit,
    /// Destination for signed requests.
    url: TextEdit,
}

impl From<&AppCommand> for Form {
    fn from(c: &AppCommand) -> Self {
        Self {
            id: Some(c.id),
            name: TextEdit::new(c.name.clone()),
            description: TextEdit::new(c.description.clone()),
            hint: TextEdit::new(c.usage_hint.clone()),
            url: TextEdit::new(c.url.clone()),
        }
    }
}

/// Identifies the tab visit that started a request. Leaving it invalidates pending reveals.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Visit {
    /// Target workspace app.
    app: BotAppId,
    /// Detail screen instance.
    editor: u64,
    /// Changes on each tab switch.
    epoch: u64,
}

/// Only the visible, authorized tab can accept a reply.
fn active(app: &mut App) -> Option<(Visit, &mut Settings)> {
    active_tab(app.home.as_mut()?)
}

/// Checks ownership too, since workspace members can sometimes manage just their own apps.
fn active_tab(home: &mut crate::app::Home) -> Option<(Visit, &mut Settings)> {
    let AppsMode::Detail(detail) = &home.apps.manager.as_ref()?.mode else { return None };
    if !home.apps.apps.iter().any(|bot| bot.id == detail.app_id && super::can_manage_app(home, bot)) {
        return None;
    }
    let AppsMode::Detail(d) = &mut home.apps.manager.as_mut()?.mode else { return None };
    if d.tab != DetailTab::Commands {
        return None;
    }
    Some((Visit { app: d.app_id, editor: d.editor_id, epoch: d.webhooks_tab_epoch }, &mut d.commands))
}

/// Returns the original tab if the manager still has it open.
fn current(app: &mut App, visit: Visit) -> Option<&mut Settings> {
    active(app).filter(|(v, _)| *v == visit).map(|(_, s)| s)
}

impl App {
    /// Waits for both reads before allowing edits, so a late reply cannot replace typed text.
    pub(super) fn load_app_commands(&mut self) {
        let Some((visit, s)) = active(self) else { return };
        if s.loading != 0 || s.saving {
            return;
        }
        s.loading = 2;
        s.retry = false;
        s.error = None;
        self.backend.call(ListAppCommands { app: visit.app }, move |app, result| {
            if let Some(s) = current(app, visit) {
                s.loading -= 1;
                match result {
                    Ok(out) => s.items = out.commands,
                    Err(e) => {
                        s.retry = true;
                        s.error = Some(e.message);
                    }
                }
            }
        });
        self.backend.call(GetInteractions { app: visit.app }, move |app, result| {
            if let Some(s) = current(app, visit) {
                s.loading -= 1;
                match result {
                    Ok(out) => {
                        s.configured = out.url.is_some();
                        s.interaction = TextEdit::new(out.url.unwrap_or_default());
                    }
                    Err(e) => {
                        s.retry = true;
                        s.error = Some(e.message);
                    }
                }
            }
        });
    }

    /// Starts a new command or copies the current values into an edit form.
    fn edit_command(&mut self, id: Option<AppCommandId>, tx: &mut Tx) {
        let Some((_, s)) = active(self) else { return };
        if s.saving {
            return;
        }
        s.form = match id {
            Some(id) => s.items.iter().find(|c| c.id == id).map(Form::from),
            None => Some(Form::default()),
        };
        s.error = None;
        tx.focus_when_shown("command-name", false);
    }

    /// Keeps all raw API replies inside the editor, including any one-time secret.
    fn save_callback<M: Method>(&mut self, visit: Visit, req: M, apply: impl FnOnce(&mut Settings, M::Output) + Send + 'static) {
        let Some(s) = current(self, visit) else { return };
        if s.saving {
            return;
        }
        s.saving = true;
        s.error = None;
        crate::actions::commands::dispatch_change(self, req, move |app, answer| {
            let Some(s) = current(app, visit) else { return };
            s.saving = false;
            match answer {
                Ok(out) => apply(s, out),
                Err(e) => s.error = Some(e.message),
            }
        });
    }

    /// Validates menu fields with the same rules as the server.
    fn submit_command(&mut self) {
        let Some((visit, s)) = active(self) else { return };
        let Some(form) = &s.form else { return };
        let validated = (|| -> Result<CreateCommand, ApiError> {
            let url = form.url.text.trim();
            if !url.starts_with("https://") {
                return Err(ApiError::invalid("Enter an HTTPS command URL."));
            }
            Ok(CreateCommand {
                app: visit.app,
                name: commands::check_command_name(&form.name.text, true)?,
                description: commands::check_command_description(&form.description.text)?,
                usage_hint: commands::check_command_usage_hint(&form.hint.text)?,
                url: url.into(),
            })
        })();
        let req = match validated {
            Ok(req) => req,
            Err(e) => {
                s.error = Some(e.message);
                return;
            }
        };
        if let Some(command) = form.id {
            let update = UpdateCommand {
                command,
                name: Some(req.name),
                description: Some(req.description),
                usage_hint: Some(req.usage_hint),
                url: Some(req.url),
            };
            self.save_callback(visit, update, upsert);
        } else {
            self.save_callback(visit, req, |s, out| {
                s.secret = out.signing_secret;
                upsert(s, out.command);
            });
        }
    }

    /// Confirms removal before revoking a command or disconnecting the interaction URL.
    fn ask_disconnect(&mut self, id: Option<AppCommandId>) {
        let Some((visit, s)) = active(self) else { return };
        let (title, body, verb) = if let Some(id) = id {
            let Some(c) = s.items.iter().find(|c| c.id == id) else { return };
            (format!("Delete /{}?", c.name), "People will no longer be able to run this command.", "Delete")
        } else {
            ("Clear the interaction URL?".into(), "This app will stop receiving button presses and dialog answers.", "Clear URL")
        };
        self.confirm = Some(Confirm::new(title, body, verb, move |app| {
            if let Some(command) = id {
                app.save_callback(visit, DeleteCommand { command }, move |s, _| s.items.retain(|c| c.id != command));
            } else {
                app.save_callback(visit, SetInteractions { app: visit.app, url: None }, |s, _| {
                    s.configured = false;
                    s.interaction = TextEdit::default();
                });
            }
        }));
    }

    /// An empty field never silently clears a working callback.
    fn save_interaction(&mut self) {
        let Some((visit, s)) = active(self) else { return };
        let url = s.interaction.text.trim().to_owned();
        if !url.starts_with("https://") {
            s.error = Some("Enter an HTTPS interaction URL.".into());
            return;
        }
        self.save_callback(visit, SetInteractions { app: visit.app, url: Some(url) }, |s, out| {
            s.secret = out.signing_secret;
            s.configured = out.url.is_some();
            s.interaction = TextEdit::new(out.url.unwrap_or_default());
        });
    }
}

/// Replaces the saved row and restores the server's display order.
fn upsert(s: &mut Settings, c: AppCommand) {
    s.items.retain(|item| item.id != c.id);
    s.items.push(c);
    s.items.sort_by(|a, b| a.name.cmp(&b.name));
    s.form = None;
}

/// Draws a labelled input with a stable focus target. Enter submits its own form.
fn field(
    k: &Kit,
    edit: &TextEdit,
    key: &'static str,
    label: &'static str,
    access: fn(&mut Settings) -> Option<&mut TextEdit>,
    submit: fn(&mut App),
) -> El {
    let input = TextInput::new(edit)
        .label(label)
        .width(None)
        .on_edit(move |app: &mut App| app.home.as_mut().and_then(active_tab).and_then(|(_, s)| access(s)).unwrap_or(&mut app.stray))
        .on_submit(move |app: &mut App, _| submit(app))
        .build(k)
        .key(key)
        .on_key_preview(|app: &mut App, event, tx| event.key == Key::Escape && event.mods == Mods::NONE && app.close_top(tx));
    col().w_full().gap(4.0).child(text(label).font(k.ty.text_small_medium).color(k.c.text_base)).child(input)
}

/// Reuses the token card so secrets have identical copy and dismissal behavior.
fn signing(k: &Kit, secret: &Secret) -> El {
    let buttons = row()
        .w_full()
        .gap(8.0)
        .justify_end()
        .flex_wrap()
        .child(
            widgets::quiet(k, "Done", |app: &mut App, tx: &mut Tx| {
                app.close_apps_inner_layer(tx);
            })
            .key("signing-dismiss"),
        )
        .child(
            widgets::primary(k, "Copy signing secret", |app: &mut App, tx: &mut Tx| {
                if let Some(secret) = active(app).and_then(|(_, s)| s.secret.as_ref()) {
                    tx.copy(secret.expose());
                    app.toast("Signing secret copied.");
                }
            })
            .key("signing-copy"),
        );
    secret_card(
        k,
        secret,
        "Copy the signing secret now".into(),
        "Use this secret to verify requests from Rivet. You can only see it once.",
        buttons,
    )
    .key("signing-secret")
}

/// The command form takes the place of the list while open.
fn editor(k: &Kit, f: &Form) -> El {
    // Each pair wraps onto two lines when the window is narrow or text is large.
    let pair = |left: El, right: El| {
        let cell = |field: El| col().w(k.text_size(230.0)).grow(1.0).min_w(0.0).child(field);
        row().w_full().gap(12.0).flex_wrap().child(cell(left)).child(cell(right))
    };
    col()
        .key("command-form")
        .w_full()
        .gap(8.0)
        .child(text(if f.id.is_some() { "Edit command" } else { "New command" }).font(k.ty.ui_medium).color(k.c.text_base))
        .child(pair(
            field(k, &f.name, "command-name", "Name without the slash", |s| Some(&mut s.form.as_mut()?.name), App::submit_command),
            field(k, &f.hint, "command-hint", "Usage hint (optional)", |s| Some(&mut s.form.as_mut()?.hint), App::submit_command),
        ))
        .child(pair(
            field(
                k,
                &f.description,
                "command-description",
                "Description",
                |s| Some(&mut s.form.as_mut()?.description),
                App::submit_command,
            ),
            field(k, &f.url, "command-url", "Command URL (HTTPS)", |s| Some(&mut s.form.as_mut()?.url), App::submit_command),
        ))
        .child(
            row()
                .w_full()
                .gap(8.0)
                .justify_end()
                .flex_wrap()
                .child(
                    widgets::quiet(k, "Cancel", |app: &mut App, tx: &mut Tx| {
                        app.close_apps_inner_layer(tx);
                    })
                    .key("command-cancel"),
                )
                .child(widgets::primary(k, "Save command", App::submit_command).key("command-save")),
        )
}

/// Builds a scrollable tab so every field remains reachable at small window sizes.
pub(super) fn view(k: &Kit, bot: &BotApp, s: &Settings) -> El {
    let mut stack = col().w_full().px(20.0).py(10.0).gap(9.0);
    if let Some(error) = &s.error {
        stack = stack.child(widgets::problem(k, error).key("commands-error"));
    }
    if s.loading > 0 || s.saving {
        stack = stack.child(widgets::busy(k, if s.saving { "Saving…" } else { "Loading…" }).key("commands-busy").role("status"));
    } else if s.retry {
        stack = stack.child(widgets::secondary(k, "Try again", App::load_app_commands).key("commands-retry"));
    } else if let Some(secret) = &s.secret {
        stack = stack.child(signing(k, secret));
    } else if let Some(f) = &s.form {
        stack = stack.child(editor(k, f));
    } else {
        let enabled = bot.enabled && bot.scopes.contains(&BotScope::Commands);
        let mut header = row()
            .w_full()
            .center_y()
            .gap(8.0)
            .flex_wrap()
            .child(text("Slash commands").font(k.ty.ui_medium).color(k.c.text_base).grow(1.0));
        if enabled {
            header = header
                .child(widgets::primary(k, "New command", |app: &mut App, tx: &mut Tx| app.edit_command(None, tx)).key("command-new"));
        }
        stack = stack.child(header);
        if !enabled {
            stack = stack.child(note(k, "Turn on the app and grant “Add slash commands” to register commands.").key("commands-scope"));
        }
        if s.items.is_empty() {
            stack = stack.child(note(k, "No commands yet. Commands let people use this app from the message box.").key("commands-empty"));
        }
        for c in &s.items {
            let id = c.id;
            let mut line = row().key(format!("command-{id}")).w_full().center_y().gap(8.0).flex_wrap().child(
                col()
                    .grow(1.0)
                    .min_w(120.0)
                    .gap(3.0)
                    .child(text(format!("/{} {}", c.name, c.usage_hint)).font(k.ty.ui_medium).color(k.c.text_base).wrap_anywhere())
                    .child(note(k, &c.description)),
            );
            line = line.child(
                widgets::quiet(k, "Edit", move |app: &mut App, tx: &mut Tx| app.edit_command(Some(id), tx))
                    .label(format!("Edit /{}", c.name))
                    .key(format!("command-edit-{id}")),
            );
            stack = stack.child(
                line.child(
                    widgets::quiet(k, "Delete", move |app: &mut App| app.ask_disconnect(Some(id)))
                        .label(format!("Delete /{}", c.name))
                        .key(format!("command-delete-{id}")),
                ),
            );
        }
        stack = stack.child(settings::divider(k));
        if bot.enabled && bot.scopes.contains(&BotScope::Interactions) {
            stack = stack
                .child(field(
                    k,
                    &s.interaction,
                    "interaction-url",
                    "Interaction URL (HTTPS)",
                    |s| Some(&mut s.interaction),
                    App::save_interaction,
                ))
                .child(note(k, "Rivet sends button presses and dialog answers to this address."))
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .justify_end()
                        .flex_wrap()
                        .children(
                            s.configured
                                .then(|| widgets::quiet(k, "Clear URL", |app: &mut App| app.ask_disconnect(None)).key("interaction-clear")),
                        )
                        .child(widgets::secondary(k, "Save URL", App::save_interaction).key("interaction-save")),
                );
        } else {
            stack = stack
                .child(note(k, "Turn on the app and grant “Use buttons and dialogs” to set an interaction URL.").key("interaction-scope"));
            if s.configured {
                stack = stack.child(widgets::quiet(k, "Clear URL", |app: &mut App| app.ask_disconnect(None)).key("interaction-clear"));
            }
        }
    }
    widgets::scroll(k, "commands-scroll", stack)
}

/// Secondary instructions that wrap inside the dialog.
fn note(k: &Kit, label: &str) -> El {
    text(label.to_owned()).font(k.ty.text_small).color(k.c.text_muted).wrap()
}

impl AppsState {
    /// Populates the command tab without any network requests or secret values.
    pub(crate) fn show_commands_demo(&mut self, apps: Vec<BotApp>, command: Option<AppCommand>, edit: bool) {
        let Some(bot) = apps.first() else { return };
        let mut detail = AppDetail::new(0, bot.id, DetailTab::Commands);
        if let Some(c) = command {
            if edit {
                detail.commands.form = Some(Form::from(&c));
            }
            detail.commands.items.push(c);
            detail.commands.configured = true;
            detail.commands.interaction = TextEdit::new("https://build.example.com/interactions");
        }
        self.show_list_demo(apps, "");
        if let Some(manager) = &mut self.manager {
            manager.mode = AppsMode::Detail(Box::new(detail));
        }
    }
}
