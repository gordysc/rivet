//! Connection notice, permission question, local settings and recent agent activity.

use crate::actions::{
    self,
    agents::{ClearDownloadFolder, SetChannelHidden, SetPermission, SetWorkspaceHidden},
    preferences::SetMcp,
};
use crate::app::App;
use crate::icons;
use crate::mcp::{self, Client, Level, Target, Test};
use crate::preferences::Section;
use crate::ui::{Ui, settings, widgets};
use rune::{El, Key, TextStyle, Tx, col, icon, row, text};
use rune_kit::{Button, ButtonVariant, Dialog, Kit, Switch};

/// Stop is available even while a question owns keyboard focus.
fn stop(k: &Kit, key: &str) -> El {
    Button::new("Stop all agents")
        .variant(ButtonVariant::Outline)
        .on_press(|app: &mut App| actions::run(app, SetMcp { enabled: false }, |_| {}))
        .build(k)
        .key(key)
}

/// Keep the stop button outside the page so changing channels cannot hide it.
pub(crate) fn connected(body: El, k: &Kit) -> El {
    let bar = row()
        .key("agents-connected")
        .w_full()
        .center_y()
        .px(16.0)
        .py(6.0)
        .gap(10.0)
        .fill(k.c.layer_01)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_base)
        .child(icon(&icons::BOT, 18.0).color(k.c.text_accent))
        .child(text("Agent connected").font(k.ty.ui_medium).color(k.c.text_base).grow(1.0).wrap())
        .child(
            Button::new("Activity")
                .variant(ButtonVariant::Ghost)
                .on_press(|app: &mut App| {
                    app.agents.history_open = true;
                    app.open_preferences(Section::Agents);
                })
                .build(k)
                .key("agents-activity"),
        )
        .child(stop(k, "agents-stop"));
    col().key("agents-window").w_full().h_full().child(col().grow(1.0).min_h(0.0).w_full().child(body)).child(bar)
}

/// Put the question last, above every other modal. Only a deliberate press grants access.
pub(crate) fn question(app: &App, ui: &mut Ui<'_>) {
    let Some(q) = &app.agents.question else { return };
    let k = ui.k;
    let id = q.id;
    let respond = move |yes| {
        move |app: &mut App| {
            if app.agents.question.as_ref().is_some_and(|q| q.id == id) {
                mcp::answer(app, yes);
            }
        }
    };
    let identity = col()
        .w_full()
        .gap(5.0)
        .padding(14.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .child(text(q.agent.name.clone()).font(k.ty.ui_medium).color(k.c.text_base).wrap())
        .child(text(q.agent.program.clone()).font(k.ty.text_small).color(k.c.text_muted).wrap());
    let detail = col()
        .w_full()
        .px(20.0)
        .gap(12.0)
        .child(identity)
        .child(
            text("The agent supplies its name. The name does not prove its identity.").font(k.ty.text_small).color(k.c.text_muted).wrap(),
        )
        .child(text(q.detail.clone()).font(k.ty.ui).color(k.c.text_base).wrap())
        .child(text("Rivet refuses after 45 seconds.").font(k.ty.text_small).color(k.c.text_muted).wrap());
    let first = q.level.is_none();
    let buttons = row()
        .w_full()
        .center_y()
        .flex_wrap()
        .padding(16.0)
        .gap(8.0)
        .child(stop(k, "question-stop"))
        .child(col().grow(1.0))
        .child(Button::new(if first { "Block" } else { "Refuse" }).on_press(respond(false)).build(k).key("agent-refuse").autofocus())
        .child(
            Button::new(if first { "Allow read only" } else { "Allow once" })
                .variant(ButtonVariant::Submit)
                .on_press(respond(true))
                .build(k)
                .key(format!("agent-approve-{id}")),
        );
    let body = col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .on_key_preview(|s: &mut App, event, tx| event.key == Key::Escape && s.close_top(tx))
        .child(col().w_full().grow(1.0).min_h(0.0).child(widgets::scroll(k, "question-scroll", detail).focusable(true)))
        .child(buttons);
    Dialog::alert(format!("agent-question-{id}"), if first { "Allow this agent?" } else { "Allow this change?" })
        .width((ui.width - 32.0).min(500.0))
        .height((ui.height - 32.0).min(if first { 360.0 } else { 500.0 }))
        .open(true)
        .on_close(respond(false))
        .child(body)
        .build(k, &mut ui.layer);
}

/// Changes take effect for queued and running calls before the next frame.
fn edited(app: &mut App) {
    mcp::revoke_pending(app);
    app.agents.save();
}

/// One keyboard-operable switch for each workspace or conversation.
fn hide(k: &Kit, key: String, label: String, hidden: bool, toggle: impl Fn(&mut App) + 'static) -> El {
    let switch = Switch::new(hidden).key(key.clone()).label(format!("Hide {label}")).hide_label().on_toggle(toggle).build(k);
    row()
        .key(format!("row-{key}"))
        .w_full()
        .gap(10.0)
        .center_y()
        .child(text(label).font(k.ty.ui).color(k.c.text_base).grow(1.0).min_w(0.0).wrap())
        .child(switch)
}

/// Only this native picker can set the destination. Cancel leaves the previous choice intact.
fn download_folder(app: &App, k: &Kit) -> El {
    let folder = app.agents.book.download_folder.as_deref();
    let choose = Button::new(if folder.is_some() { "Change folder" } else { "Choose folder" })
        .variant(ButtonVariant::Outline)
        .on_press(|_: &mut App, tx: &mut Tx| {
            let options = rune::FileDialogOptions { title: "Choose a folder for agent downloads".into(), ..Default::default() };
            tx.open_folder(options, |app: &mut App, result, _| match result {
                Ok(Some(path)) if path.is_absolute() && path.to_str().is_some() => {
                    app.agents.book.download_folder = Some(path);
                    edited(app);
                }
                Ok(None) => {}
                _ => app.toast_error("Cannot use that folder. Choose another folder."),
            });
        })
        .build(k)
        .key("agents-choose-folder");
    let mut controls = row().gap(6.0).flex_wrap().child(choose);
    if folder.is_some() {
        controls = controls.child(
            Button::new("Clear")
                .on_press(|app: &mut App| actions::run(app, ClearDownloadFolder {}, |_| {}))
                .build(k)
                .key("agents-clear-folder"),
        );
    }
    let detail = folder.and_then(|path| path.to_str()).unwrap_or("Downloads are off until you choose a folder.");
    settings::setting_row(k, "Agent downloads", detail, controls)
}

/// The settings that connect each agent app, ready to copy.
fn guide(app: &App, k: &Kit) -> El {
    let shown = app.agents.guide;
    let mut clients = row().w_full().flex_wrap().gap(6.0);
    for client in Client::ALL {
        let selected = client == shown;
        clients = clients.child(
            Button::new(client.name())
                .variant(if selected { ButtonVariant::Contrast } else { ButtonVariant::Outline })
                .on_press(move |s: &mut App| s.agents.guide = client)
                .build(k)
                .key(format!("guide-{}", client.name()))
                .focus_selected(selected),
        );
    }
    let Some(program) = &app.agents.program else {
        let problem = text("Rivet cannot find its own program. Restart Rivet and try again.").font(k.ty.text_small).color(k.c.text_muted);
        return settings::setting_block(k, "Connect an agent", "Choose your agent app.", problem.wrap());
    };
    let words = shown.text(program);
    let copied = words.clone();
    let copy = Button::new("Copy")
        .variant(ButtonVariant::Outline)
        .on_press(move |s: &mut App, tx: &mut Tx| {
            tx.copy(&copied);
            s.toast("Copied.");
        })
        .build(k)
        .key("guide-copy");
    let code = text(words).font(TextStyle { size: k.text_size(12.0), ..k.ty.mono }).color(k.c.text_base).wrap().key("guide-text");
    let block = row()
        .w_full()
        .items_start()
        .gap(10.0)
        .padding(12.0)
        .radius(k.radius.md)
        .fill(k.c.layer_02)
        .border(1.0, k.c.border_weak)
        .child(col().grow(1.0).min_w(0.0).child(code))
        .child(copy);
    let body =
        col().w_full().gap(10.0).child(clients).child(text(shown.advice()).font(k.ty.text_small).color(k.c.text_muted).wrap()).child(block);
    settings::setting_block(k, "Connect an agent", "Any agent that supports MCP over standard input works too.", body)
}

/// Shows whether agents can reach this window, and what the last one did.
fn connection(app: &App, k: &Kit) -> El {
    let detail = match &app.agents.test {
        None => "Check that agents can reach Rivet, and which one connected last.",
        Some(Test::Running) => "Testing…",
        Some(Test::Done(found)) => &found.message,
    };
    let test = Button::new("Test the connection")
        .variant(ButtonVariant::Outline)
        .disabled(matches!(app.agents.test, Some(Test::Running)))
        .on_press(|s: &mut App| {
            s.agents.test = Some(Test::Running);
            mcp::test(s, |s, found| s.agents.test = Some(Test::Done(found)));
        })
        .build(k)
        .key("agents-test");
    settings::setting_row(k, "Connection", detail, test).key("agents-connection")
}

/// All permission changes live in this page. The preferences action contains none of them.
pub(crate) fn settings(app: &App, k: &Kit) -> El {
    let book = &app.agents.book;
    let mut body = col().w_full().padding(20.0).gap(16.0);
    let toggle = Button::new(if app.agents.history_open { "Agent settings" } else { "Activity" })
        .on_press(|s: &mut App| s.agents.history_open = !s.agents.history_open)
        .build(k)
        .key("agent-view");
    if app.agents.history_open {
        body = body.child(settings::setting_row(k, "Agent activity", "The last 100 successful actions on this computer.", toggle));
        if book.history.is_empty() {
            return body.child(settings::group_heading(k, "No activity yet"));
        }
        for (i, item) in book.history.iter().enumerate() {
            let Some((agent, _)) = book.grants.get(item.agent) else { continue };
            let Some(spec) = actions::find(&item.action) else { continue };
            let when = app.zone.to_datetime(item.at).strftime("%b %-d, %Y · %-I:%M %p");
            let title = format!("{} · {when}", agent.name);
            let target = item.target;
            let open = Button::new("Open")
                .variant(ButtonVariant::Outline)
                .on_press(move |s: &mut App, tx: &mut Tx| open_result(s, spec.name, target, tx))
                .build(k)
                .key(format!("agent-open-{i}"));
            body = body
                .child(settings::divider(k))
                .child(settings::setting_row(k, &title, spec.description, open).key(format!("agent-entry-{i}")));
        }
        return body;
    }
    let switch = Switch::new(app.preferences.mcp)
        .key("pref-mcp")
        .label("Allow local agents")
        .hide_label()
        .on_toggle(|s: &mut App| actions::run(s, SetMcp { enabled: !s.preferences.mcp }, |_| {}))
        .build(k);
    body = body
        .child(settings::setting_row(k, "Allow local agents", "Rivet asks before an agent can read messages, files and drafts.", switch))
        .child(settings::divider(k))
        .child(guide(app, k))
        .child(connection(app, k))
        .child(settings::divider(k))
        .child(download_folder(app, k))
        .child(settings::divider(k))
        .child(settings::setting_row(k, "Permissions", "Rivet remembers your choices on this computer.", toggle));
    if !book.grants.is_empty() {
        body = body.child(
            text("Read only refuses every change. Ask first needs your approval for each change. Act without asking still needs it to delete something, upload a file or change who can see something.")
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .wrap()
                .key("levels-help"),
        );
    }
    for (i, (agent, level)) in book.grants.iter().enumerate() {
        let mut controls = row().w_full().flex_wrap().gap(6.0);
        for (choice, label) in
            [(Level::Blocked, "Block"), (Level::Read, "Read only"), (Level::Ask, "Ask first"), (Level::Act, "Act without asking")]
        {
            let selected = choice == *level;
            // Capture the agent's grant identity, never its list index.
            let identity = agent.clone();
            controls = controls.child(
                Button::new(label)
                    .variant(if selected { ButtonVariant::Contrast } else { ButtonVariant::Outline })
                    .on_press(move |s: &mut App| {
                        actions::run(s, SetPermission { agent: identity.clone(), level: choice }, |_| {});
                    })
                    .build(k)
                    .key(format!("agent-{i}-{label}"))
                    .focus_selected(selected),
            );
        }
        body = body.child(settings::setting_block(k, &agent.name, &agent.program, controls).key(format!("agent-grant-{i}")));
    }
    body = body.child(settings::divider(k)).child(settings::group_heading(k, "Hide workspaces from agents"));
    for entry in &app.workspaces {
        let id = entry.workspace.id;
        if mcp::closed(app, id) {
            let name = text(entry.workspace.name.clone()).font(k.ty.ui).color(k.c.text_base).wrap();
            let why = text("An owner turned agents off for everyone.").font(k.ty.text_small).color(k.c.text_muted).wrap();
            body = body.child(col().key(format!("closed-{id}")).w_full().gap(2.0).child(name).child(why));
            continue;
        }
        body = body.child(hide(k, format!("hide-{id}"), entry.workspace.name.clone(), book.workspaces.contains(&id), move |s| {
            let hidden = !s.agents.book.workspaces.contains(&id);
            actions::run(s, SetWorkspaceHidden { workspace: id, hidden }, |_| {});
        }));
    }
    if let Some(home) = app.home.as_ref().filter(|home| !mcp::closed(app, home.store.workspace().id)) {
        body = body.child(settings::divider(k)).child(settings::group_heading(k, "Hide conversations in this workspace"));
        let mut channels: Vec<_> = home.store.channels().map(|entry| (home.channel_title(&entry.channel), entry.channel.id)).collect();
        // Include public channels from the browser even before the person joins them.
        channels.extend(
            app.browser
                .found()
                .iter()
                .filter(|entry| home.store.channel(entry.channel.id).is_none())
                .map(|entry| (home.channel_title(&entry.channel), entry.channel.id)),
        );
        channels.sort_by_key(|(title, id)| (!book.channels.contains(id), title.to_lowercase()));
        for (label, id) in channels {
            body = body.child(hide(k, format!("hide-{id}"), label, book.channels.contains(&id), move |s| {
                let hidden = !s.agents.book.channels.contains(&id);
                actions::run(s, SetChannelHidden { channel: id, hidden }, |_| {});
            }));
        }
    }
    body
}

/// Reopen a message by ID or the corresponding page for a collection.
fn open_result(app: &mut App, action: &'static str, target: Target, tx: &mut Tx) {
    if target.account != Target::current(app).account {
        app.toast_error("Sign in to the original account to see this activity.");
        return;
    }
    app.close_preferences();
    if let Some(workspace) = target.workspace
        && target.workspace != Target::current(app).workspace
    {
        actions::workspaces::dispatch_open(app, workspace, true, None, move |app, answer| {
            if answer.is_ok() && target.workspace == Target::current(app).workspace {
                open_result(app, action, target, &mut Tx::default());
            }
        });
        return;
    }
    if let Some(member) = target.member {
        app.open_member_profile(member);
    } else if let (Some(workspace), Some(channel), Some(message)) = (target.workspace, target.channel, target.message) {
        app.open_message_link(rivet_core::links::MessageLink { workspace, channel, message, thread: target.thread, seq: target.seq }, tx);
    } else if let Some(channel) = target.channel {
        app.open_channel(channel);
    } else {
        use crate::later::LaterTab;
        match action.split('.').next().unwrap_or_default() {
            "activity" => app.open_activity(tx),
            "apps" => app.open_apps(tx),
            "members" => app.open_directory(tx),
            "files" => app.open_file_browser(tx),
            "groups" => app.open_groups(),
            "emoji" => app.open_emoji_manager(tx),
            "saved" => app.open_later(Some(LaterTab::Saved)),
            "drafts" => app.open_later(Some(LaterTab::Drafts)),
            "reminders" => app.open_later(Some(LaterTab::Reminders)),
            "scheduled" => app.open_later(Some(LaterTab::Scheduled)),
            "notifications" => app.open_preferences(Section::Notifications),
            "preferences" => app.open_preferences(Section::Appearance),
            "profile" | "status" => {
                if let Some(home) = &app.home {
                    app.open_member_profile(home.store.me().id)
                }
            }
            "workspaces" => app.workspace_menu = true,
            "search" => app.open_search_with_query(String::new(), tx),
            _ => app.open_channel_browser(tx),
        }
    }
}
