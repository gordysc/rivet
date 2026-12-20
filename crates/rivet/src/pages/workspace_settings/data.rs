//! Retention controls, legal holds and the two streams of preserved items.

use rivet_core::compliance::{HoldTarget, PreservationReason, RetentionPolicy};
use rivet_core::workspace::Role;
use rune::{El, TextEdit, Tx};
use rune_kit::Kit;

use super::{caption, choice, field, line, note, stack};
use crate::app::{App, Home};
use crate::ui::{settings, time, widgets};
use crate::workspace_settings::{Editor, Settings, policy_label, retention_label};

/// Shows the live default, channel overrides and the owner-only case list.
pub(super) fn view(app: &App, home: &Home, p: &Settings, k: &Kit) -> El {
    match p.editor {
        Some(Editor::Channel) => return channel(home, p, k),
        Some(Editor::Items(_)) => return items(app, home, p, k),
        Some(Editor::Hold(id)) => return hold(home, p, k, id.is_none()),
        _ => {}
    }
    let mut body = stack()
        .child(caption(k, "Default message retention"))
        .child(note(k, &policy_label(home.store.settings().message_retention)))
        .child(period(p, k))
        .child(
            widgets::secondary(k, "Set channel retention", |app: &mut App, tx: &mut Tx| {
                if let Some(p) = &mut app.workspace_settings {
                    p.data.search = TextEdit::default();
                    p.data.channel = None;
                    p.edit(Editor::Channel, "retention-channel", tx);
                }
            })
            .key("retention-channel"),
        );
    for c in channels(home, p, "") {
        if let Some(policy) = c.retention {
            let period = match policy {
                RetentionPolicy::Forever => "Keep forever".to_owned(),
                RetentionPolicy::Days(1) => "1 day".into(),
                RetentionPolicy::Days(n) => format!("{n} days"),
            };
            body = body.child(note(k, &format!("#{} · Channel rule · {period}", c.name)).key(format!("rule-{}", c.id)));
        }
    }
    if p.role != Role::Owner {
        return body;
    }
    body = body.child(settings::divider(k)).child(settings::setting_row(
        k,
        "Legal holds",
        "Keep separate copies of edited or deleted content.",
        widgets::secondary(k, "New hold", |app: &mut App, tx: &mut Tx| app.edit_hold(None, tx)).key("hold-new"),
    ));
    if p.holds.is_empty() && !p.busy && p.error.is_none() && home.connection != crate::app::Connection::Offline {
        return body.child(note(k, "No legal holds.").key("holds-empty"));
    }
    let rows = p.holds.iter().map(|h| {
        let hold = h.id;

        let mut buttons = line();
        if h.is_active() {
            buttons = buttons
                .child(
                    widgets::secondary(k, "Kept items", move |app: &mut App, tx: &mut Tx| {
                        if let Some(p) = &mut app.workspace_settings {
                            p.edit(Editor::Items(hold), format!("hold-items-{hold}"), tx);
                            app.load_items();
                        }
                    })
                    .key(format!("hold-items-{hold}")),
                )
                .child(
                    widgets::quiet(k, "Edit", move |app: &mut App, tx: &mut Tx| app.edit_hold(Some(hold), tx))
                        .key(format!("hold-edit-{hold}")),
                )
                .child(widgets::quiet(k, "Release", move |app: &mut App| app.ask_release(hold)).key(format!("hold-release-{hold}")));
        } else {
            buttons = buttons.child(note(k, "Released"));
        }
        stack()
            .key(format!("hold-{hold}"))
            .padding(12.0)
            .child(caption(k, &format!("{} · {}", h.name, target_name(home, p, h.target))))
            .child(note(k, &h.reason))
            .child(buttons)
    });
    body.child(settings::card_list(k, rows))
}

/// A blank period explicitly means forever. Inheritance has its own control.
fn period(p: &Settings, k: &Kit) -> El {
    let mut body = stack();
    let channel = p.editor == Some(Editor::Channel);
    if channel {
        body = body.child(super::archives::option(k, "retention-inherit", "Use workspace default", p.data.inherit, |p| {
            p.data.inherit = !p.data.inherit
        }));
    }
    if !channel || !p.data.inherit {
        let value = if channel { &p.data.channel_days } else { &p.data.days };
        body = body.child(field(k, value, "Days to keep messages", "Leave blank to keep forever", |p| {
            if p.editor == Some(Editor::Channel) { &mut p.data.channel_days } else { &mut p.data.days }
        }));
    }
    body.child(widgets::primary(k, "Change retention", App::ask_retention).key("retention-save"))
}

/// Returns named channels in stable order.
pub(super) fn channels<'a>(home: &'a Home, p: &'a Settings, query: &str) -> Vec<&'a rivet_core::channel::Channel> {
    let mut list: Vec<_> = home
        .store
        .channels()
        .map(|e| &e.channel)
        .chain(p.public_channels.iter().filter(|c| home.store.channel(c.id).is_none()))
        .filter(|c| !c.kind.is_direct() && c.name.to_lowercase().contains(query))
        .collect();
    list.sort_by_key(|c| &c.name);
    list
}

/// Extends the picker without making the reader join a public channel first.
pub(super) fn browse(p: &Settings, k: &Kit) -> Option<El> {
    let first = p.public_channels.is_empty();
    (first || p.more_channels.is_some()).then(|| {
        widgets::secondary(k, if first { "Find public channels" } else { "More public channels" }, App::browse_settings_channels)
            .key("settings-browse")
    })
}

/// Copies the existing policy only when the reader selects a different channel.
fn channel(home: &Home, p: &Settings, k: &Kit) -> El {
    let query = p.data.search.text.trim().to_lowercase();
    let mut body = stack().child(field(k, &p.data.search, "Channel", "Filter your channels", |p| &mut p.data.search));
    let choices = channels(home, p, &query).into_iter().map(|c| {
        let id = c.id;
        let retention = c.retention;
        let effective = retention.unwrap_or(home.store.settings().message_retention);
        choice(k, format!("retention-{id}"), &format!("#{}", c.name), p.data.channel == Some(id), move |p| {
            p.data.channel = Some(id);
            p.data.inherit = retention.is_none();
            p.data.channel_days = crate::workspace_settings::Data::period(effective);
        })
    });
    body = body.child(line().children(choices)).children(browse(p, k));
    if let Some(c) = p.data.channel.and_then(|id| p.channel(home, id)) {
        body = body.child(caption(k, &format!("#{}", c.name))).child(note(k, &retention_label(home, c))).child(period(p, k));
    }
    body
}

/// Resolves the target without disclosing an inaccessible channel.
fn target_name(home: &Home, p: &Settings, target: HoldTarget) -> String {
    match target {
        HoldTarget::Member(id) => home.member_name(id).into(),
        HoldTarget::Channel(id) => p.channel(home, id).map_or_else(|| "Unavailable channel".into(), |c| format!("#{}", c.name)),
    }
}

/// New holds select a single target. The target stays fixed on edit.
fn hold(home: &Home, p: &Settings, k: &Kit, new: bool) -> El {
    let d = &p.data;
    let mut body = stack().child(field(k, &d.name, "Hold name", "Case name", |p| &mut p.data.name)).child(field(
        k,
        &d.reason,
        "Reason",
        "Why must Rivet keep this content?",
        |p| &mut p.data.reason,
    ));
    if new {
        body = body.child(field(k, &d.search, "Member or channel", "Search by name", |p| &mut p.data.search));
        let query = d.search.text.trim().to_lowercase();
        let mut people: Vec<_> = home.store.members().filter(|m| !m.bot && m.display_name.to_lowercase().contains(&query)).collect();
        people.sort_by_key(|m| (&m.display_name, m.id));
        let options = people
            .into_iter()
            .map(|m| HoldTarget::Member(m.id))
            .chain(channels(home, p, &query).into_iter().map(|c| HoldTarget::Channel(c.id)))
            .map(|target| {
                choice(k, format!("hold-target-{target:?}"), &target_name(home, p, target), d.target == Some(target), move |p| {
                    p.data.target = Some(target)
                })
            });
        body = body.child(line().children(options)).children(browse(p, k));
    }
    if let Some(target) = d.target {
        body = body.child(note(k, &format!("Applies to {}", target_name(home, p, target))));
    }
    body.child(widgets::primary(k, "Save hold", App::ask_hold).key("hold-save"))
}

/// Explains why a copy exists even when the original has disappeared.
fn reason(value: PreservationReason) -> &'static str {
    match value {
        PreservationReason::Edited => "Before an edit",
        PreservationReason::Deleted => "Deleted",
        PreservationReason::Expired => "Expired",
        PreservationReason::ChannelDeleted => "Channel deleted",
    }
}

/// Shows preserved messages and file names only inside the active hold.
fn items(app: &App, home: &Home, p: &Settings, k: &Kit) -> El {
    let mut body = stack().child(caption(k, "Kept items"));
    if let Some(items) = &p.items {
        if items.messages.is_empty() && items.files.is_empty() {
            body = body.child(note(k, "This hold has no kept items."));
        }
        for m in &items.messages {
            body = body.child(
                stack()
                    .key(format!("kept-message-{}", m.id))
                    .child(caption(
                        k,
                        &format!("{} · {} · {}", home.member_name(m.author), reason(m.reason), time::date_long(m.captured_at, &app.zone)),
                    ))
                    .child(note(k, &m.text)),
            );
        }
        for f in &items.files {
            body = body.child(
                caption(
                    k,
                    &format!(
                        "{} · {} · {} · {}",
                        f.name,
                        home.member_name(f.uploaded_by),
                        reason(f.reason),
                        time::date_long(f.captured_at, &app.zone)
                    ),
                )
                .key(format!("kept-file-{}", f.id)),
            );
        }
        if items.next_file.is_some() || items.next_message.is_some() {
            body = body.child(widgets::secondary(k, "More items", App::load_items).key("items-more"));
        }
    } else if p.error.is_some() {
        body = body.child(widgets::secondary(k, "Try again", App::load_items).key("items-retry"));
    }
    body
}
