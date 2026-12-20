//! Workspace settings navigation, shared form controls and confirmation layers.

mod access;
mod archives;
mod audit;
mod data;
mod identity;
mod imports;

use rivet_core::member::Update;
use rivet_core::workspace::{Role, WhoCan};
use rune::{El, FocusGroupAxis, Icon, Key, Orientation, TextEdit, Tx, col, icon, row, text};
use rune_kit::shell::Toolbar;
use rune_kit::{Button, ButtonVariant, Dialog, Kit, TextInput};

use crate::app::{App, Home};
use crate::icons;
use crate::preferences::Density;
use crate::ui::{Ui, avatar, dialogs, settings, widgets};
use crate::workspace_settings::{Section, Settings};

/// Labels and icons in keyboard order.
const TABS: &[(Section, &str, &Icon)] = &[
    (Section::General, "General", &icons::SETTINGS),
    (Section::Members, "Members", &icons::USERS),
    (Section::Invites, "Invites", &icons::USER_PLUS),
    (Section::SignIn, "Sign-in", &icons::LOCK),
    (Section::Data, "Data", &icons::ARCHIVE),
    (Section::Imports, "Slack imports", &icons::UPLOAD),
    (Section::Exports, "Exports", &icons::DOWNLOAD),
    (Section::Audit, "Audit log", &icons::CLOCK),
];

/// Keeps navigation separate from the scrolling form.
pub(crate) fn page(app: &App, home: &Home, p: &Settings, ui: &Ui<'_>) -> (Toolbar, El) {
    let k = ui.k;
    let toolbar = Toolbar::new()
        .leading(text("Workspace settings").key("page-title").role("heading").font(k.ty.body_medium).color(k.c.text_base))
        .trailing(
            widgets::icon_button(k, &icons::CLOSE, "Close workspace settings", |app: &mut App, tx: &mut Tx| {
                if let Some(p) = &mut app.workspace_settings {
                    p.editor = None;
                }
                app.close_settings_layer(tx);
            })
            .key("settings-close"),
        );
    let compact = ui.prefs.density == Density::Compact;
    let width = ui.width - app.sidebar.shown_width();
    let narrow = width < k.text_size(540.0);
    let mut nav = col()
        .key("settings-sections")
        .role("tablist")
        .label("Workspace settings")
        .orientation(Orientation::Vertical)
        .focus_group()
        .focus_group_axis(FocusGroupAxis::Vertical)
        .focus_follows()
        .w_full()
        .gap(4.0)
        .padding(8.0);
    let mut name = "";
    for &(section, label, glyph) in TABS {
        if !p.permits(section) {
            continue;
        }
        let selected = p.section == section;
        if selected {
            name = label;
        }
        let mut tab = row()
            .key(format!("settings-{section:?}"))
            .role("tab")
            .label(label)
            .focusable(true)
            .focus_selected(selected)
            .controls("settings-panel")
            .center_y()
            .gap(8.0)
            .px(10.0)
            .min_h(k.text_size(if compact { 30.0 } else { 36.0 }))
            .w_full()
            .radius(k.radius.md)
            .hover_fill(k.c.hover)
            .on_press(move |app: &mut App| app.select_settings(section))
            .child(icon(glyph, k.text_size(16.0)).color(if selected { k.c.text_accent } else { k.c.icon_muted }).a11y_hidden());
        if !narrow {
            tab = tab.child(text(label).font(if selected { k.ty.ui_medium } else { k.ty.ui }).color(if selected {
                k.c.text_base
            } else {
                k.c.text_muted
            }));
        } else {
            tab = tab.help(label).justify_center();
        }
        if selected {
            tab = tab.fill(k.c.layer_02);
        }
        nav = nav.child(tab);
    }
    let rail = col()
        .h_full()
        .w(if narrow { k.text_size(48.0) } else { k.text_size(156.0) })
        .border_sides([0.0, 1.0, 0.0, 0.0], k.c.border_weak)
        .child(widgets::scroll(k, "settings-nav-scroll", nav));
    let mut body = col().w_full().max_w(760.0).padding(if compact { 14.0 } else { 20.0 }).gap(if compact { 10.0 } else { 16.0 });
    if p.editor.is_some() {
        // A column stretches its children. The row keeps the link at the left edge.
        body = body.child(row().child(widgets::quiet(k, &format!("‹  {name}"), App::close_settings_layer).key("settings-back")));
    } else {
        body = body.child(text(name).font(k.text(widgets::TITLE)).role("heading").color(k.c.text_base));
    }
    let offline = p.is_data_section() && home.connection == crate::app::Connection::Offline;
    if offline {
        body = body.child(note(k, "You’re offline. Reconnect to refresh or change workspace data.").key("settings-offline").role("alert"));
    }
    if let Some(error) = &p.error {
        body = body.child(widgets::problem(k, error));
        if !offline && p.editor.is_none() && p.section != Section::General {
            let section = p.section;
            body = body.child(widgets::secondary(k, "Reload", move |app: &mut App| app.select_settings(section)).key("settings-retry"));
        }
    }
    if p.busy && home.archive.is_none() {
        body = body.child(widgets::busy(k, "Please wait…").key("settings-busy"));
    }
    if let Some(transfer) = &home.archive
        && matches!(p.section, Section::Imports | Section::Exports)
    {
        body = body.child(archives::transfer(k, transfer));
    }
    let contents = match p.section {
        _ if p.refused => stack(),
        Section::Imports => imports::view(app, home, p, k),
        Section::Exports => archives::exports(app, home, p, k),
        Section::General => general(home, p, k),
        Section::Members => access::members(app, home, p, k),
        Section::Invites => access::invites(app, home, p, k),
        Section::SignIn => identity::view(app, home, p, k),
        Section::Data => data::view(app, home, p, k),
        Section::Audit => audit::view(app, home, p, k),
    };
    // Rune's disabled flag affects one node. Inert also blocks the controls inside the form.
    body = body.child(if p.is_data_section() && (p.busy || offline) { contents.inert().opacity(0.6) } else { contents.disabled(p.busy) });
    let scroll = widgets::scroll(k, &format!("settings-{:?}-{:?}", p.section, p.editor), body);
    let panel = col().key("settings-panel").role("tabpanel").label(name).min_w(0.0).grow(1.0).h_full().child(scroll);
    (toolbar, row().key("workspace-settings-page").w_full().h_full().min_h(0.0).child(rail).child(panel))
}

/// Shows one blocking layer. Callbacks read credentials from the current state only.
pub(crate) fn dialog(app: &App, ui: &mut Ui<'_>) {
    let Some(p) = &app.workspace_settings else { return };
    let k = ui.k;
    if let Some(q) = &p.question {
        let cancel = widgets::quiet(k, "Cancel", App::close_settings_layer).key("settings-cancel").autofocus();
        let confirm = Button::new(q.verb)
            .variant(ButtonVariant::Danger)
            .on_press(App::confirm_settings)
            .build(k)
            .key("settings-confirm")
            .disabled(p.is_data_section() && app.home.as_ref().is_some_and(|h| h.connection == crate::app::Connection::Offline));
        Dialog::alert("settings-question", q.title.clone())
            .description(q.detail.clone())
            .width(470.0)
            .fit()
            .open(true)
            .focus_return(q.focus.clone())
            .on_close_tx(App::close_settings_layer)
            .child(dialogs::footer(cancel, confirm))
            .build(k, &mut ui.layer);
    } else if let Some(r) = &p.reveal {
        let shown = r.value.as_ref().map_or("••••••••••••••••••••••••", |v| v.expose());
        let copy = widgets::primary(k, "Copy", |app: &mut App, tx: &mut Tx| {
            if let Some(secret) = app.workspace_settings.as_ref().and_then(|p| p.reveal.as_ref()).and_then(|r| r.value.as_ref()) {
                let _copy = tx.copy_secret(secret.expose(), std::time::Duration::from_secs(60));
                app.toast("Copied for one minute.");
            }
        })
        .key("settings-copy");
        Dialog::new("settings-reveal", r.label)
            .description("Copy this now. You cannot see it again after you close this dialog.")
            .width(490.0)
            .fit()
            .open(true)
            .focus_return(r.focus)
            .on_close_tx(App::close_settings_layer)
            .child(
                col()
                    .w_full()
                    .gap(12.0)
                    .child(
                        col().w_full().px(16.0).child(
                            text(shown.to_owned())
                                .key("settings-secret")
                                .a11y_hidden()
                                .font(k.ty.ui)
                                .color(k.c.text_base)
                                .wrap_anywhere()
                                .padding(12.0)
                                .radius(k.radius.md)
                                .fill(k.c.layer_02),
                        ),
                    )
                    .child(dialogs::footer(widgets::secondary(k, "Done", App::close_settings_layer).key("settings-done"), copy)),
            )
            .build(k, &mut ui.layer);
    }
}

/// A labelled input. Escape must also work while Rune edits text.
fn field(k: &Kit, value: &TextEdit, label: &'static str, hint: &str, access: fn(&mut Settings) -> &mut TextEdit) -> El {
    optional_field(k, value, label, hint, move |p| Some(access(p)))
}

/// A callback from a field that just disappeared must not write to an absent editor.
fn optional_field(
    k: &Kit,
    value: &TextEdit,
    label: &'static str,
    hint: &str,
    access: impl Fn(&mut Settings) -> Option<&mut TextEdit> + 'static,
) -> El {
    let input = TextInput::new(value)
        .label(label)
        .placeholder(hint)
        .width(None)
        .on_edit(move |app: &mut App| app.workspace_settings.as_mut().and_then(&access).unwrap_or(&mut app.stray))
        .build(k)
        .key(format!("settings-input-{label}"))
        .on_key_preview(|app: &mut App, event, tx| event.key == Key::Escape && app.close_top(tx));
    col().key(format!("settings-field-{label}")).gap(5.0).w_full().child(caption(k, label)).child(input)
}

/// A short control label above a field.
fn caption(k: &Kit, label: &str) -> El {
    text(label.to_owned()).font(k.ty.ui_medium).color(k.c.text_base).wrap()
}

/// Supporting text wraps at large type sizes.
fn note(k: &Kit, label: &str) -> El {
    text(label.to_owned()).font(k.ty.ui).color(k.c.text_muted).wrap()
}

/// Keeps related controls together when they fit.
fn line() -> El {
    row().w_full().center_y().gap(6.0).flex_wrap()
}

/// A vertical form with room for text to wrap.
fn stack() -> El {
    col().w_full().gap(12.0).items_start()
}

/// A selectable button with keyboard and screen reader support.
fn choice(k: &Kit, key: impl Into<String>, label: &str, selected: bool, change: impl Fn(&mut Settings) + 'static) -> El {
    let mut item = row()
        .key(key.into())
        .px(7.0)
        .py(6.0)
        .center_y()
        .radius(k.radius.md)
        .gap(5.0)
        .role("button")
        .focusable(true)
        .label(label.to_owned())
        .focus_selected(selected)
        .hover_fill(k.c.hover)
        .on_press(move |app: &mut App| {
            if let Some(page) = &mut app.workspace_settings {
                change(page);
            }
        });
    if selected {
        item = item.fill(k.c.layer_02).child(icon(&icons::CHECK, k.text_size(14.0)).color(k.c.text_accent).a11y_hidden());
    }
    item.child(text(label.to_owned()).font(k.ty.ui).color(if selected { k.c.text_base } else { k.c.text_muted }).wrap())
}

/// An administrator cannot add or remove an owner-only restriction.
fn policy(k: &Kit, p: &Settings, label: &'static str, current: WhoCan, set: fn(&mut Settings, WhoCan)) -> El {
    let mut options = line();
    for (value, name) in [(WhoCan::Members, "Members"), (WhoCan::Admins, "Admins"), (WhoCan::Owners, "Owners")] {
        if p.role != Role::Owner && value == WhoCan::Owners {
            continue;
        }
        options = options.child(choice(k, format!("{label}-{name}"), name, current == value, move |p| set(p, value)));
    }
    if p.role != Role::Owner && current == WhoCan::Owners {
        options = note(k, "Owners only");
    }
    col().w_full().gap(4.0).child(caption(k, label)).child(options)
}

/// Lets an owner turn agents off for every member. An admin sees the choice, but cannot change it.
fn local_agents(k: &Kit, p: &Settings) -> El {
    let allowed = p.general.local_agents;
    let choice = if p.role == Role::Owner {
        line().child(choice(k, "settings-agents-on", "Allowed", allowed, |p| p.general.local_agents = true)).child(choice(
            k,
            "settings-agents-off",
            "Off for everyone",
            !allowed,
            |p| p.general.local_agents = false,
        ))
    } else {
        note(k, if allowed { "Allowed. Only an owner can change this." } else { "Off for everyone. Only an owner can change this." })
    };
    col()
        .w_full()
        .gap(4.0)
        .child(caption(k, "Agents on members' computers"))
        .child(choice)
        .child(note(k, "This setting stops the Rivet app only. It does not stop a program that signs in as a member."))
}

/// Reuses the thumbnail cache for both the active icon and an unsaved selection.
pub(crate) fn workspace_tile(k: &Kit, home: &Home, file: Option<rivet_core::FileId>, name: &str, size: f32) -> El {
    if let Some(pixels) = file.and_then(|id| home.files.thumbs.pixels(id)) {
        rune::el().key("workspace-icon").size(size, size).radius(k.radius.md).pixels_fit(pixels, rune::SurfaceFit::Fill).a11y_hidden()
    } else {
        avatar::tile(k, home.store.workspace().id.0, name, size)
    }
}

/// Edits the workspace identity, policy thresholds and automatic admission domains.
fn general(home: &Home, p: &Settings, k: &Kit) -> El {
    let g = &p.general;
    let ws = home.store.workspace();
    let has_icon = matches!(g.icon, Update::Set(_)) || (g.icon.is_keep() && ws.icon_file.is_some());
    let file = match g.icon {
        Update::Keep => ws.icon_file,
        Update::Clear => None,
        Update::Set(file) => Some(file),
    };
    let mut image = line()
        .child(workspace_tile(k, home, file, &g.name.text, 36.0).key("settings-icon-preview"))
        .child(widgets::secondary(k, "Choose icon", App::choose_icon).key("settings-icon"));
    if has_icon {
        image = image.child(
            widgets::quiet(k, "Remove icon", |app: &mut App| {
                if let Some(p) = &mut app.workspace_settings {
                    p.general.icon = Update::Clear;
                    p.general.image = None;
                }
            })
            .key("settings-remove-icon"),
        );
    }
    if let Some(name) = &g.image {
        image = image.child(note(k, name));
    }
    let mut form = stack()
        .gap(8.0)
        .child(image)
        .child(field(k, &g.name, "Workspace name", "Name", |p| &mut p.general.name))
        .child(settings::divider(k))
        .child(policy(k, p, "Who can create channels", g.channels, |p, v| p.general.channels = v))
        .child(policy(k, p, "Who can invite people", g.invitations, |p, v| p.general.invitations = v))
        .child(settings::divider(k))
        .child(field(k, &g.domains, "Allowed email domains", "example.com, example.org", |p| &mut p.general.domains))
        .child(note(k, "People with verified addresses at these domains can join without an invite."))
        .child(settings::divider(k))
        .child(local_agents(k, p))
        .child(widgets::primary(k, "Save changes", App::ask_general).key("settings-save"));
    if p.probe_failed {
        form = form.child(widgets::secondary(k, "Retry sign-in access check", App::probe_provider).key("settings-probe"));
    }
    form
}
