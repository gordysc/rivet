//! Forwarding messages to another channel, direct message, or person, and drawing forwarded
//! message cards inside transcripts.

use std::collections::HashSet;

use rivet_core::channel::{ChannelKind, Permissions};
use rivet_core::message::{Forward, Forwarded, MAX_TEXT, Message};
use rivet_core::{ApiError, ChannelId, MemberId, MessageId};
use rune::{El, Key, Mods, ScrollSpec, TextEdit, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog, Kit, ScrollBar, TextArea, TextInput};
use uuid::Uuid;

use crate::app::{App, Home};
use crate::find::{fold_text, match_rank};
use crate::later::{self, ForwardDialog, ForwardSource, ForwardTarget};
use crate::link::MessageLink;
use crate::ui::{Ui, attach, avatar, dialogs, markup, widgets};
use crate::{icons, theme};

/// Maximum destination rows shown at once in the Forward picker before typing narrows them down.
const MAX_RESULTS: usize = 50;

/// One searchable destination row in the Forward dialog.
#[derive(Clone, Debug)]
struct Candidate {
    /// Target channel or person selected when clicked.
    target: ForwardTarget,
    /// Stable element key suffix.
    key: String,
    /// Primary display title.
    title: String,
    /// Secondary subtitle (such as `"Public channel"` or member job title).
    detail: String,
    /// Channel kind for channel/group rows, or `None` for person/DM rows.
    channel_kind: Option<ChannelKind>,
    /// Member ID for person/1:1-DM avatar rendering, when applicable.
    person: Option<MemberId>,
    /// Match rank from [`match_rank`] when filtering by query (`0` when unfiltered).
    rank: u8,
}

/// Returns the best [`match_rank`] across `fields` for accent-folded `needle`, or `Some(0)` when
/// `needle` is empty.
fn best_rank(needle: &str, fields: &[&str]) -> Option<u8> {
    if needle.is_empty() {
        return Some(0);
    }
    fields.iter().filter_map(|field| match_rank(&fold_text(field), needle)).min()
}

/// Collects writable channels, group DMs, and active workspace members matching `query`,
/// deduplicating 1:1 DMs against the member list and ranking matches with [`crate::find::match_rank`].
fn matching_targets(home: &Home, query: &str) -> Vec<Candidate> {
    let needle = fold_text(query.trim());
    let me = home.store.me();
    let mut dm_by_other: HashSet<MemberId> = HashSet::new();
    let mut channels = Vec::new();
    let mut directs = Vec::new();

    for entry in home.store.channels() {
        if entry.channel.archived {
            continue;
        }
        let perms = Permissions::for_channel(me.role, me.id, &entry.channel, true);
        if !perms.post {
            continue;
        }
        let title = home.channel_title(&entry.channel);
        match entry.channel.kind {
            ChannelKind::Public | ChannelKind::Private => {
                if let Some(rank) = best_rank(&needle, &[&title, &entry.channel.topic]) {
                    let detail = if entry.channel.kind == ChannelKind::Private {
                        "Private channel".to_owned()
                    } else if !entry.channel.topic.is_empty() {
                        entry.channel.topic.clone()
                    } else {
                        "Channel".to_owned()
                    };
                    channels.push(Candidate {
                        target: ForwardTarget::Channel(entry.channel.id),
                        key: format!("forward-target-ch-{}", entry.channel.id),
                        title,
                        detail,
                        channel_kind: Some(entry.channel.kind),
                        person: None,
                        rank,
                    });
                }
            }
            ChannelKind::Group => {
                if let Some(rank) = best_rank(&needle, &[&title]) {
                    directs.push(Candidate {
                        target: ForwardTarget::Channel(entry.channel.id),
                        key: format!("forward-target-ch-{}", entry.channel.id),
                        title,
                        detail: "Group direct message".to_owned(),
                        channel_kind: Some(ChannelKind::Group),
                        person: None,
                        rank,
                    });
                }
            }
            ChannelKind::Dm => {
                if let Some(other) = home.other_person(&entry.channel) {
                    dm_by_other.insert(other.id);
                    if let Some(rank) = best_rank(&needle, &[&title, &other.full_name, &other.title]) {
                        let detail = if other.id == me.id {
                            "Direct message with yourself".to_owned()
                        } else if !other.title.is_empty() {
                            other.title.clone()
                        } else {
                            "Direct message".to_owned()
                        };
                        directs.push(Candidate {
                            target: ForwardTarget::Channel(entry.channel.id),
                            key: format!("forward-target-ch-{}", entry.channel.id),
                            title,
                            detail,
                            channel_kind: None,
                            person: Some(other.id),
                            rank,
                        });
                    }
                }
            }
        }
    }

    channels.sort_by_key(|a| (a.rank, a.title.to_lowercase()));
    directs.sort_by_key(|a| (a.rank, a.title.to_lowercase()));

    let mut people = Vec::new();
    for member in home.store.members() {
        if member.deactivated || dm_by_other.contains(&member.id) {
            continue;
        }
        let title = if member.id == me.id { format!("{} (you)", member.display_name) } else { member.display_name.clone() };
        if let Some(rank) = best_rank(&needle, &[&title, &member.full_name, &member.title]) {
            let detail = if !member.title.is_empty() {
                member.title.clone()
            } else if member.full_name != member.display_name {
                member.full_name.clone()
            } else {
                "Person".to_owned()
            };
            people.push(Candidate {
                target: ForwardTarget::Person(member.id),
                key: format!("forward-target-member-{}", member.id),
                title,
                detail,
                channel_kind: None,
                person: Some(member.id),
                rank,
            });
        }
    }
    people.sort_by(|a, b| {
        let a_me = a.person == Some(me.id);
        let b_me = b.person == Some(me.id);
        (a.rank, a_me, a.title.to_lowercase()).cmp(&(b.rank, b_me, b.title.to_lowercase()))
    });

    channels.into_iter().chain(directs).chain(people).take(MAX_RESULTS).collect()
}

/// Human-readable name for a [`ForwardTarget`] in confirmation toasts and the selected summary.
fn target_display_name(home: &Home, target: ForwardTarget) -> String {
    match target {
        ForwardTarget::Channel(id) => match home.store.channel(id) {
            Some(entry) if entry.channel.kind.is_direct() => home.channel_title(&entry.channel),
            Some(entry) => format!("#{}", entry.channel.name),
            None => "that conversation".to_owned(),
        },
        ForwardTarget::Person(id) => home.member_name(id).to_owned(),
    }
}

/// Draws a forwarded message snapshot as a quoted card inside a transcript message row.
///
/// Shows the original author, timestamp in `app.zone`, message body, and attached files. Shows
/// the source channel and an "Open original" button only when the reader belongs to that channel.
#[must_use]
pub fn card(app: &App, home: &Home, k: &Kit, forwarded: &Forwarded, compact: bool) -> El {
    let author_name = home.member_name(forwarded.author);
    let when = later::format_when(forwarded.created_at, app.now, &app.zone);
    let avatar_size = k.text_size(if compact { 16.0 } else { 18.0 }).min(24.0);
    let face = match home.store.member(forwarded.author) {
        Some(member) => avatar::member(k, member, avatar_size),
        None => avatar::tile(k, forwarded.author.0, author_name, avatar_size),
    };

    let header = row()
        .w_full()
        .min_w(0.0)
        .gap(6.0)
        .flex_wrap()
        .center_y()
        .child(face)
        .child(text(author_name.to_owned()).font(k.ty.text_small_medium).color(k.c.text_base).truncate())
        .child(text(when).font(k.ty.small).color(k.c.text_faint));

    let mut content = col().grow(1.0).min_w(0.0).gap(if compact { 4.0 } else { 6.0 }).child(header);
    if !forwarded.blocks.is_empty() {
        content = content.child(crate::ui::blocks::snapshot(app, home, k, &forwarded.blocks));
    } else if !forwarded.text.is_empty() {
        content = content.child(markup::view(k, home, &forwarded.text));
    }
    if !forwarded.files.is_empty() {
        content = content.child(attach::message_files(k, &forwarded.files, compact));
    }

    let footer = if let Some(entry) = home.store.channel(forwarded.channel) {
        let place_text = if entry.channel.kind.is_direct() {
            format!("Direct message · {}", home.channel_title(&entry.channel))
        } else {
            format!("Posted in #{}", entry.channel.name)
        };
        let src_channel = forwarded.channel;
        let src_message = forwarded.message;
        let open_btn = row()
            .key(format!("forward-open-{src_message}"))
            .px(6.0)
            .py(2.0)
            .gap(4.0)
            .center_y()
            .radius(k.radius.sm)
            .hover_fill(k.c.hover)
            .role("button")
            .label("View original message")
            .focusable(true)
            .on_press(move |s: &mut App, tx: &mut Tx| s.open_forwarded_original(src_channel, src_message, tx))
            .child(text("View message").font(k.ty.text_small_medium).color(k.c.text_accent).a11y_hidden())
            .child(icon(&icons::EXTERNAL, k.text_size(11.0).min(15.0)).color(k.c.text_accent).a11y_hidden());
        row()
            .w_full()
            .min_w(0.0)
            .gap(8.0)
            .flex_wrap()
            .center_y()
            .child(icon(&icons::FORWARD, k.text_size(12.0).min(16.0)).color(k.c.icon_muted).a11y_hidden())
            .child(text(place_text).font(k.ty.small).color(k.c.text_muted).truncate().shrink().min_w(0.0))
            .child(text("·").font(k.ty.small).color(k.c.text_faint).a11y_hidden())
            .child(open_btn)
    } else {
        row()
            .w_full()
            .min_w(0.0)
            .gap(6.0)
            .center_y()
            .child(icon(&icons::FORWARD, k.text_size(12.0).min(16.0)).color(k.c.icon_muted).a11y_hidden())
            .child(text("Forwarded message").font(k.ty.small).color(k.c.text_muted))
    };

    content = content.child(footer);

    // Subtle inset card with a pinned 3 pt left quote bar matching Rivet's calm neutral palette.
    el().key(format!("forwarded-card-{}", forwarded.message))
        .w_full()
        .min_w(0.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .clip_rounded(k.radius.md)
        .child(el().pin(Some(0.0), Some(0.0), None, Some(0.0)).w(3.0).fill(k.c.border_strong))
        .child(col().w_full().min_w(0.0).pl(15.0).pr(12.0).py(if compact { 7.0 } else { 10.0 }).child(content))
}

/// Draws a compact, non-interactive forwarded snapshot inside clickable cards such as search hits.
#[must_use]
pub fn compact_card(app: &App, home: &Home, k: &Kit, forwarded: &Forwarded, compact: bool) -> El {
    let author_name = home.member_name(forwarded.author);
    let when = later::format_when(forwarded.created_at, app.now, &app.zone);
    let source = home.store.channel(forwarded.channel).map_or_else(
        || "Forwarded message".to_owned(),
        |entry| {
            let title = home.channel_title(&entry.channel);
            if entry.channel.kind.is_direct() { format!("Forwarded from {title}") } else { format!("Forwarded from #{title}") }
        },
    );

    let mut content = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(if compact { 3.0 } else { 5.0 })
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .gap(6.0)
                .flex_wrap()
                .center_y()
                .child(icon(&icons::FORWARD, k.text_size(12.0).min(16.0)).color(k.c.icon_muted).a11y_hidden())
                .child(text(source).font(k.ty.small_medium).color(k.c.text_muted).truncate()),
        )
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .gap(6.0)
                .flex_wrap()
                .center_y()
                .child(text(author_name.to_owned()).font(k.ty.text_small_medium).color(k.c.text_base).truncate())
                .child(text(when).font(k.ty.small).color(k.c.text_faint)),
        );
    if !forwarded.blocks.is_empty() {
        content = content.child(crate::ui::blocks::snapshot(app, home, k, &forwarded.blocks));
    } else if !forwarded.text.is_empty() {
        content = content.child(col().w_full().min_w(0.0).max_h(k.text_size(96.0)).clip_rounded(0.0).child(markup::view(
            k,
            home,
            &forwarded.text,
        )));
    }
    if !forwarded.files.is_empty() {
        let label = match forwarded.files.as_slice() {
            [one] => format!("1 file: {}", one.name),
            many => format!("{} files attached", many.len()),
        };
        content = content.child(
            row()
                .gap(4.0)
                .center_y()
                .child(icon(&icons::PAPERCLIP, k.text_size(12.0)).color(k.c.icon_muted).a11y_hidden())
                .child(text(label).font(k.ty.small).color(k.c.text_muted).truncate()),
        );
    }

    el().key(format!("forwarded-compact-{}", forwarded.message))
        .w_full()
        .min_w(0.0)
        .radius(k.radius.sm)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .clip_rounded(k.radius.sm)
        .child(el().pin(Some(0.0), Some(0.0), None, Some(0.0)).w(3.0).fill(k.c.border_strong))
        .child(col().w_full().min_w(0.0).pl(13.0).pr(10.0).py(if compact { 6.0 } else { 8.0 }).child(content))
}

/// Mounts the "Forward message" modal dialog onto `ui.layer` when open.
pub fn overlay(app: &App, home: &Home, ui: &mut Ui<'_>) {
    let Some(dialog) = &home.later.forward else { return };
    let k = ui.k;
    let candidates = matching_targets(home, &dialog.query.text);

    let search = TextInput::new(&dialog.query)
        .label("Forward to")
        .placeholder("Search channels, direct messages, or people…")
        .width(None)
        .on_edit(App::forward_query_mut)
        .on_key_preview(|s: &mut App, event, tx| {
            if event.key == Key::Escape && event.mods == Mods::NONE {
                return s.close_top(tx);
            }
            false
        })
        .build(k)
        .key("forward-search");

    let list_h = (ui.height - k.text_size(450.0)).clamp(92.0, 200.0);
    let picker = if candidates.is_empty() {
        col().w_full().h(list_h).center().child(text("No matching channels or people").font(k.ty.ui).color(k.c.text_muted))
    } else {
        let rows =
            candidates.into_iter().fold(col().w_full().gap(2.0).padding(4.0).role("listbox").label("Forward destination"), |list, cand| {
                let selected = dialog.target == Some(cand.target);
                let target = cand.target;
                let leading = match (cand.person, cand.channel_kind) {
                    (Some(member_id), _) => match home.store.member(member_id) {
                        Some(member) => avatar::member(k, member, k.text_size(22.0).min(28.0)),
                        None => avatar::tile(k, member_id.0, &cand.title, k.text_size(22.0).min(28.0)),
                    },
                    (None, Some(kind)) => row()
                        .size(k.text_size(22.0).min(28.0), k.text_size(22.0).min(28.0))
                        .center()
                        .child(icon(widgets::channel_icon(kind), k.text_size(15.0).min(20.0)).color(k.c.icon_muted).a11y_hidden()),
                    (None, None) => el().size(20.0, 20.0),
                };
                let mut item = row()
                    .key(cand.key)
                    .w_full()
                    .px(8.0)
                    .py(6.0)
                    .gap(10.0)
                    .center_y()
                    .radius(k.radius.md)
                    .fill(if selected { theme::tokens(k).mention } else { rune::Color::TRANSPARENT })
                    .hover_fill(k.c.hover)
                    .role("option")
                    .label(cand.title.clone())
                    .a11y_selected(selected)
                    .focusable(true)
                    .press_on_return()
                    .on_press(move |s: &mut App| s.select_forward_target(target))
                    .child(leading)
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .gap(1.0)
                            .child(text(cand.title).font(k.ty.ui_medium).color(k.c.text_base).truncate())
                            .child(text(cand.detail).font(k.ty.small).color(k.c.text_muted).truncate()),
                    );
                if selected {
                    item = item.child(icon(&icons::CHECK, k.text_size(14.0)).color(k.c.text_accent).a11y_hidden());
                }
                list.child(item)
            });
        el().w_full().h(list_h).radius(k.radius.md).border(1.0, k.c.border_weak).fill(k.c.layer_01).child(widgets::scroll(
            k,
            "forward-targets",
            rows,
        ))
    };

    let note = TextArea::new(&dialog.note)
        .label("Add a note")
        .placeholder("Add a note (optional)")
        .width(None)
        .auto_grow(1, 4)
        .max_height(k.text_size(96.0))
        .on_edit(App::forward_note_mut)
        .on_key_preview(|s: &mut App, event, tx| {
            if event.key == Key::Escape && event.mods == Mods::NONE {
                return s.close_top(tx);
            }
            false
        })
        .build(k)
        .key("forward-note");

    let preview_max_h = if ui.height < 600.0 { k.text_size(72.0) } else { k.text_size(120.0) };
    let preview = preview_card(app, home, k, &dialog.source.preview, preview_max_h);

    let mut body = col()
        .w_full()
        .px(20.0)
        .gap(if ui.height < 600.0 { 8.0 } else { 12.0 })
        .child(col().w_full().gap(6.0).child(text("Send to").font(k.ty.text_small_medium).color(k.c.text_base)).child(search))
        .child(picker);

    if let Some(target) = dialog.target {
        let dest = target_display_name(home, target);
        body = body.child(
            row()
                .key("forward-selected")
                .w_full()
                .gap(6.0)
                .center_y()
                .child(text("Selected:").font(k.ty.small).color(k.c.text_muted))
                .child(text(dest).font(k.ty.text_small_medium).color(k.c.text_accent).truncate()),
        );
    }

    body = body
        .child(col().w_full().gap(6.0).child(text("Note").font(k.ty.text_small_medium).color(k.c.text_base)).child(note))
        .child(preview);

    if let Some(error) = &dialog.error {
        body = body.child(widgets::problem(k, error));
    }

    let cancel = widgets::quiet(k, "Cancel", |s: &mut App| s.close_forward_dialog()).key("forward-cancel");
    let send = if dialog.busy {
        widgets::busy(k, "Forwarding…").key("forward-busy")
    } else {
        Button::new("Send")
            .variant(ButtonVariant::Contrast)
            .control_size(ControlSize::Regular)
            .disabled(dialog.target.is_none())
            .on_press(|s: &mut App| s.submit_forward())
            .build(k)
            .key("forward-send")
    };

    // Keep the Cancel/Send footer visible on compact windows (`860x520`) and at large text sizes.
    let max_body_h = (ui.height - k.text_size(152.0)).max(180.0);
    let body_scroll = ScrollBar::scroll_bar(
        col().key("forward-body-scroll").w_full().max_h(max_body_h).scroll(ScrollSpec { stick_bottom: false }).child(body),
        k,
    );

    let width = (ui.width - 32.0).min(k.text_size(520.0).min(640.0));
    Dialog::new("forward-dialog", "Forward message")
        .width(width)
        .fit()
        .open(true)
        .on_close(|s: &mut App| s.close_forward_dialog())
        .child(body_scroll)
        .child(dialogs::footer(cancel, send))
        .build(k, &mut ui.layer);
}

/// Compact preview of the message being forwarded inside the Forward dialog.
fn preview_card(app: &App, home: &Home, k: &Kit, preview: &Forwarded, body_max_h: f32) -> El {
    let author = home.member_name(preview.author);
    let when = later::format_when(preview.created_at, app.now, &app.zone);
    let place = home
        .store
        .channel(preview.channel)
        .map(|entry| if entry.channel.kind.is_direct() { home.channel_title(&entry.channel) } else { format!("#{}", entry.channel.name) });
    let mut meta = row()
        .w_full()
        .gap(6.0)
        .flex_wrap()
        .center_y()
        .child(text(author.to_owned()).font(k.ty.text_small_medium).color(k.c.text_base).truncate());
    if let Some(place) = place {
        meta = meta.child(text(format!("in {place}")).font(k.ty.small).color(k.c.text_muted).truncate());
    }
    meta = meta.child(text(when).font(k.ty.small).color(k.c.text_faint));

    let mut content = col().grow(1.0).min_w(0.0).gap(6.0).child(meta);
    if !preview.blocks.is_empty() || !preview.text.trim().is_empty() {
        // Render normal message markup inside a height-bounded container so quotes and paragraph
        // breaks stay intact without stretching the dialog on long messages.
        content = content.child(
            col().key("forward-preview-body").w_full().min_w(0.0).max_h(body_max_h).scroll(ScrollSpec { stick_bottom: false }).child(
                if preview.blocks.is_empty() {
                    markup::view(k, home, &preview.text)
                } else {
                    crate::ui::blocks::snapshot(app, home, k, &preview.blocks)
                },
            ),
        );
    }
    if !preview.files.is_empty() {
        let files_label = match preview.files.as_slice() {
            [one] => format!("1 file: {}", one.name),
            many => format!("{} files attached", many.len()),
        };
        content = content.child(
            row()
                .gap(4.0)
                .center_y()
                .child(icon(&icons::PAPERCLIP, k.text_size(12.0)).color(k.c.icon_muted).a11y_hidden())
                .child(text(files_label).font(k.ty.small).color(k.c.text_muted).truncate()),
        );
    }

    el().key("forward-preview")
        .w_full()
        .min_w(0.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .clip_rounded(k.radius.md)
        .child(el().pin(Some(0.0), Some(0.0), None, Some(0.0)).w(3.0).fill(k.c.border_strong))
        .child(col().w_full().min_w(0.0).pl(13.0).pr(10.0).py(8.0).child(content))
}

impl App {
    /// Opens the "Forward message" dialog for `message` and focuses its destination search field.
    pub fn open_forward_dialog(&mut self, message: &Message, tx: &mut Tx) {
        let Some(home) = &mut self.home else { return };
        home.message_menu = None;
        home.emoji_picker = None;
        home.later.schedule_menu = None;
        let id = home.later.next_id();
        let mut query = TextEdit::default();
        query.focused = true;
        home.later.forward = Some(ForwardDialog {
            id,
            source: ForwardSource::from_message(message),
            query,
            target: None,
            note: TextEdit::default(),
            busy: false,
            error: None,
        });
        tx.focus_when_shown("forward-search", false);
    }

    /// Closes the "Forward message" dialog if open.
    pub fn close_forward_dialog(&mut self) {
        if let Some(home) = &mut self.home {
            home.later.forward = None;
        }
    }

    /// Selects `target` as the destination in the open Forward dialog.
    pub fn select_forward_target(&mut self, target: ForwardTarget) {
        if let Some(dialog) = self.home.as_mut().and_then(|home| home.later.forward.as_mut()) {
            dialog.target = Some(target);
            dialog.error = None;
        }
    }

    /// Mutable access to the Forward dialog's destination search field.
    pub(crate) fn forward_query_mut(&mut self) -> &mut TextEdit {
        self.home.as_mut().and_then(|home| home.later.forward.as_mut()).map_or(&mut self.stray, |d| &mut d.query)
    }

    /// Mutable access to the Forward dialog's optional note field.
    pub(crate) fn forward_note_mut(&mut self) -> &mut TextEdit {
        self.home.as_mut().and_then(|home| home.later.forward.as_mut()).map_or(&mut self.stray, |d| &mut d.note)
    }

    /// Submits the open Forward dialog, opening a direct message first when the chosen target is a
    /// person without an open DM.
    pub fn submit_forward(&mut self) {
        let Some(home) = &mut self.home else { return };
        let Some(dialog) = home.later.forward.as_mut() else { return };
        if dialog.busy {
            return;
        }
        let Some(target) = dialog.target else {
            dialog.error = Some("Choose a channel, direct message, or person.".to_owned());
            return;
        };
        let note = dialog.note.text.trim().to_owned();
        if note.chars().count() > MAX_TEXT {
            dialog.error = Some(format!("Notes can be up to {MAX_TEXT} characters."));
            return;
        }
        let dialog_id = dialog.id;
        let message_id = dialog.source.message_id;
        dialog.busy = true;
        dialog.error = None;
        let dest_name = target_display_name(home, target);

        match target {
            ForwardTarget::Channel(channel) => {
                self.send_forward_request(dialog_id, message_id, channel, note, dest_name);
            }
            ForwardTarget::Person(member) => {
                // Reuse an existing 1:1 DM when already in the store.
                let existing = home
                    .store
                    .channels()
                    .find(|entry| {
                        entry.channel.kind == ChannelKind::Dm && home.other_person(&entry.channel).is_some_and(|m| m.id == member)
                    })
                    .map(|entry| entry.channel.id);
                if let Some(channel) = existing {
                    self.send_forward_request(dialog_id, message_id, channel, note, dest_name);
                    return;
                }
                crate::actions::channels::dispatch_open_direct(self, vec![member], move |app, answer| {
                    // Ignore late answers if the Forward dialog was closed or reopened.
                    let still_same = app.home.as_ref().and_then(|h| h.later.forward.as_ref()).is_some_and(|d| d.id == dialog_id);
                    if !still_same {
                        return;
                    }
                    match answer {
                        Ok(entry) => {
                            app.send_forward_request(dialog_id, message_id, entry.channel.id, note, dest_name);
                        }
                        Err(error) => {
                            if let Some(d) = app.home.as_mut().and_then(|h| h.later.forward.as_mut()).filter(|d| d.id == dialog_id) {
                                d.busy = false;
                                d.error = Some(error.message);
                            }
                        }
                    }
                });
            }
        }
    }

    /// Sends `messages.forward` to `channel`, checking `dialog_id` when the answer arrives.
    fn send_forward_request(&mut self, dialog_id: u64, message: MessageId, channel: ChannelId, text: String, dest_name: String) {
        let nonce = Uuid::new_v4();
        let req = Forward { message, channel, thread: None, broadcast: false, text, nonce };
        crate::actions::messages::dispatch_forward(self, req, move |app, answer| {
            app.forward_finished(dialog_id, dest_name, answer);
        });
    }

    /// Handles the server's answer to `messages.forward`.
    fn forward_finished(&mut self, dialog_id: u64, dest_name: String, answer: Result<Message, ApiError>) {
        let matches_dialog = self.home.as_ref().and_then(|h| h.later.forward.as_ref()).is_some_and(|d| d.id == dialog_id);
        match answer {
            Ok(_) => {
                if let Some(home) = &mut self.home
                    && matches_dialog
                {
                    home.later.forward = None;
                }
                self.toast(format!("Forwarded to {dest_name}."));
            }
            Err(error) => {
                if matches_dialog {
                    if let Some(d) = self.home.as_mut().and_then(|h| h.later.forward.as_mut()).filter(|d| d.id == dialog_id) {
                        d.busy = false;
                        d.error = Some(error.message);
                    }
                } else {
                    self.toast_error(error.message);
                }
            }
        }
    }

    /// Opens the original message behind a forwarded card when the reader has access to `channel`.
    pub fn open_forwarded_original(&mut self, channel: ChannelId, message: MessageId, tx: &mut Tx) {
        let Some(home) = &self.home else { return };
        if home.store.channel(channel).is_none() {
            self.toast_error("You don't have access to that channel.");
            return;
        }
        let workspace = home.store.workspace().id;
        let found = home.store.find_message(channel, None, message);
        let link = MessageLink { workspace, channel, message, thread: found.and_then(|m| m.thread), seq: found.map(|m| m.seq) };
        self.open_message_link(link, tx);
    }
}
