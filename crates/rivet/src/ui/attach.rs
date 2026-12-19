//! Attachment tiles in the composer, drop-target overlay, and simple file rows in messages.
//!
//! All colours come from [`Kit`] and [`theme::Tokens`]. Progress bars expose deterministic
//! `progressbar` roles and values while a single polite status node announces discrete milestones
//! without interrupting screen readers on every uploaded chunk.

use rivet_core::file::{File, FileKind};
use rune::{El, Icon, Key, LiveRegion, ScrollFade, ScrollSpec, SurfaceFit, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{Kit, Progress, ScrollBar, TextInput};

use crate::app::{App, Home, Place};
use crate::attach::{Attachment, Renaming, UploadState, format_bytes, rename_input_key};
use crate::ui::widgets;
use crate::{icons, theme};

/// Returns the Lucide icon matching `kind`.
#[must_use]
pub fn file_icon(kind: FileKind) -> &'static Icon {
    match kind {
        FileKind::Image => &icons::IMAGE,
        FileKind::Video => &icons::FILM,
        FileKind::Audio => &icons::MUSIC,
        FileKind::Text | FileKind::Pdf => &icons::FILE_TEXT,
        FileKind::Other => &icons::FILE,
    }
}

/// Draws the staged-attachment strip and optional send-wait banner inside a composer card.
///
/// Returns `None` when `place` has no staged files and no send is waiting for them.
#[must_use]
pub fn composer_strip(k: &Kit, home: &Home, place: Place, window_height: f32, compact: bool) -> Option<El> {
    let draft = home.attach.draft(place)?;
    // Send can wait for files that are still being checked, before there is a tile to show.
    if draft.items.is_empty() && !draft.waiting_to_send {
        return None;
    }

    let is_thread = place.thread.is_some();
    let strip_key = if is_thread { "reply-attachments" } else { "attachments" };
    let renaming = home.attach.renaming.as_ref().filter(|r| r.place == place);

    let tiles = draft.items.iter().fold(row().w_full().min_w(0.0).gap(6.0).flex_wrap(), |wrap, item| {
        let active_rename = renaming.filter(|r| r.id == item.id);
        wrap.child(attachment_tile(k, place, item, active_rename, compact))
    });

    let max_h = k.text_size(if compact { 104.0 } else { 128.0 }).min((window_height * 0.24).max(72.0));
    let list = col()
        .key(format!("{strip_key}-list"))
        .role("list")
        .label("Attached files")
        .w_full()
        .min_w(0.0)
        .max_h(max_h)
        .scroll(ScrollSpec { stick_bottom: false })
        .scroll_fade(ScrollFade::strength(8.0))
        .child(tiles);
    let scrolled = ScrollBar::scroll_bar(list, k);

    let mut container = col()
        .key(strip_key)
        .w_full()
        .min_w(0.0)
        .px(8.0)
        .pt(if compact { 5.0 } else { 6.0 })
        .pb(if compact { 4.0 } else { 6.0 })
        .gap(6.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_weak)
        .child(scrolled);

    if draft.waiting_to_send {
        let wait_key = if is_thread { "reply-wait-send" } else { "wait-send" };
        let cancel_key = if is_thread { "reply-cancel-wait-send" } else { "cancel-wait-send" };
        let wait_bar = row()
            .key(wait_key)
            .w_full()
            .min_w(0.0)
            .px(4.0)
            .gap(8.0)
            .flex_wrap()
            .center_y()
            .justify_between()
            .child(widgets::busy(k, "Waiting for uploads to finish before sending…"))
            .child(widgets::quiet(k, "Cancel", move |s: &mut App| s.cancel_waiting_send(place)).key(cancel_key));
        container = container.child(wait_bar);
    }

    if !draft.announcement.is_empty() {
        // Announces discrete milestones ("1 file attached", "All uploads ready", "Upload failed")
        // without firing on every uploaded chunk.
        container = container.child(
            el().key(format!("{strip_key}-status"))
                .size(0.0, 0.0)
                .role("status")
                .live_region(LiveRegion::Polite)
                .label(draft.announcement.clone()),
        );
    }

    Some(container)
}

/// Draws one staged attachment tile with preview or file icon, name, size, progress, and actions.
fn attachment_tile(k: &Kit, place: Place, item: &Attachment, renaming: Option<&Renaming>, compact: bool) -> El {
    let id = item.id;
    let failed = matches!(item.state, UploadState::Failed(_));
    let uploading = matches!(item.state, UploadState::Uploading { .. });
    let border = if failed { k.c.danger.fg.alpha(0.55) } else { k.c.border_weak };
    let thumb_size = k.text_size(if compact { 30.0 } else { 36.0 });
    let thumb = match &item.preview {
        Some(pixels) => el()
            .size(thumb_size, thumb_size)
            .radius(k.radius.sm)
            .pixels_fit(pixels, SurfaceFit::Fill)
            .border(1.0, k.c.border_weak)
            .a11y_hidden(),
        None => row()
            .size(thumb_size, thumb_size)
            .radius(k.radius.sm)
            .center()
            .fill(k.c.layer_02)
            .a11y_hidden()
            .child(icon(file_icon(item.kind), k.text_size(16.0)).color(if failed { k.c.danger.icon } else { k.c.icon_muted })),
    };

    if let Some(rename) = renaming {
        return rename_tile(k, id, thumb, rename, compact);
    }

    let size_text = format_bytes(item.size);
    let mut info =
        col().grow(1.0).min_w(0.0).gap(2.0).child(text(item.name.clone()).font(k.ty.text_small_medium).color(k.c.text_base).truncate());

    let state_label = match &item.state {
        UploadState::Uploading { .. } => {
            let frac = item.state.fraction().unwrap_or(0.0);
            let pct = (frac * 100.0).round() as u32;
            info = info.child(text(format!("{size_text} · {pct}%")).font(k.ty.small).color(k.c.text_muted).truncate()).child(
                Progress::new(Some(frac))
                    .height(3.0)
                    .color(theme::tokens(k).copper)
                    .track_color(k.c.layer_03)
                    .build(k)
                    .label(format!("Uploading {}", item.name))
                    .key(format!("attach-progress-{id}")),
            );
            format!("{}, {}, uploading {pct}%", item.name, size_text)
        }
        UploadState::Ready(_) => {
            let sub = if item.renaming { "Renaming…".to_owned() } else { size_text.clone() };
            info = info.child(text(sub).font(k.ty.small).color(k.c.text_muted).truncate());
            format!("{}, {}, ready", item.name, size_text)
        }
        UploadState::Failed(reason) => {
            info = info.child(text(reason.clone()).font(k.ty.small).color(k.c.danger.fg).truncate().help(reason.clone()));
            format!("{}, {}, upload failed: {reason}", item.name, size_text)
        }
    };

    let btn_side = k.text_size(if compact { 22.0 } else { 24.0 });
    let icon_side = k.text_size(13.0);

    let mut actions = row().gap(2.0).center_y();
    if failed {
        actions = actions.child(
            row()
                .key(format!("attach-retry-{id}"))
                .size(btn_side, btn_side)
                .radius(k.radius.sm)
                .center()
                .hover_fill(k.c.hover)
                .role("button")
                .label(format!("Try uploading {} again", item.name))
                .help("Try again")
                .focusable(true)
                .keyboard_focus_only()
                .on_press(move |s: &mut App| s.retry_attachment(place, id))
                .child(icon(&icons::RESTART, icon_side).color(k.c.text_accent).a11y_hidden()),
        );
    }
    actions = actions
        .child(
            row()
                .key(format!("attach-rename-{id}"))
                .size(btn_side, btn_side)
                .radius(k.radius.sm)
                .center()
                .hover_fill(k.c.hover)
                .role("button")
                .label(format!("Rename {}", item.name))
                .help("Rename")
                .focusable(true)
                .keyboard_focus_only()
                .on_press(move |s: &mut App, tx: &mut Tx| s.start_rename_attachment(place, id, tx))
                .child(icon(&icons::PENCIL, icon_side).color(k.c.icon_muted).a11y_hidden()),
        )
        .child(
            row()
                .key(format!("attach-remove-{id}"))
                .size(btn_side, btn_side)
                .radius(k.radius.sm)
                .center()
                .hover_fill(k.c.hover)
                .role("button")
                .label(if uploading { format!("Cancel upload of {}", item.name) } else { format!("Remove {}", item.name) })
                .help(if uploading { "Cancel upload" } else { "Remove" })
                .focusable(true)
                .keyboard_focus_only()
                .on_press(move |s: &mut App| s.remove_attachment(place, id))
                .child(icon(&icons::CLOSE, icon_side).color(k.c.icon_muted).a11y_hidden()),
        );

    row()
        .key(format!("attach-tile-{id}"))
        .role("listitem")
        .label(state_label)
        .min_w(k.text_size(184.0))
        .max_w(k.text_size(256.0))
        .shrink()
        .px(8.0)
        .py(if compact { 5.0 } else { 6.0 })
        .gap(8.0)
        .center_y()
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, border)
        .child(thumb)
        .child(info)
        .child(actions)
}

/// Draws an attachment tile expanded into inline rename mode.
fn rename_tile(k: &Kit, id: u64, thumb: El, rename: &Renaming, compact: bool) -> El {
    let input = TextInput::new(&rename.edit)
        .label("File name")
        .placeholder("File name")
        .width(None)
        .invalid(rename.error.is_some())
        .on_edit(|s: &mut App| s.rename_attachment_edit_mut())
        .on_change(|s: &mut App, _| s.rename_attachment_changed())
        .on_submit(|s: &mut App, tx| s.commit_rename_attachment(tx))
        .on_key_preview(|s: &mut App, event, tx| {
            if event.key == Key::Escape {
                return s.close_top(tx);
            }
            false
        })
        .build(k)
        .key(rename_input_key(id));

    let btn_side = k.text_size(if compact { 24.0 } else { 26.0 });
    let icon_side = k.text_size(14.0);
    let save = row()
        .key(format!("attach-rename-save-{id}"))
        .size(btn_side, btn_side)
        .radius(k.radius.sm)
        .center()
        .fill(theme::tokens(k).copper)
        .role("button")
        .label("Save file name")
        .help("Save name (Enter)")
        .focusable(true)
        .keyboard_focus_only()
        .on_press(|s: &mut App, tx: &mut Tx| s.commit_rename_attachment(tx))
        .child(icon(&icons::CHECK, icon_side).color(k.c.white).a11y_hidden());
    let cancel = row()
        .key(format!("attach-rename-cancel-{id}"))
        .size(btn_side, btn_side)
        .radius(k.radius.sm)
        .center()
        .hover_fill(k.c.hover)
        .role("button")
        .label("Cancel rename")
        .help("Cancel (Escape)")
        .focusable(true)
        .keyboard_focus_only()
        .on_press(|s: &mut App, tx: &mut Tx| s.cancel_rename_attachment(tx))
        .child(icon(&icons::CLOSE, icon_side).color(k.c.icon_muted).a11y_hidden());

    let mut body = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(4.0)
        .child(row().w_full().min_w(0.0).gap(6.0).center_y().child(input.grow(1.0).min_w(0.0)).child(save).child(cancel));
    if let Some(error) = &rename.error {
        body = body.child(widgets::problem(k, error));
    }

    row()
        .key(format!("attach-tile-{id}"))
        .role("listitem")
        .label("Rename file")
        .w_full()
        .min_w(0.0)
        .px(8.0)
        .py(if compact { 5.0 } else { 6.0 })
        .gap(8.0)
        .center_y()
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_focus)
        .child(thumb)
        .child(body)
}

/// Draws the drop-target overlay shown over a channel or thread while dragging external files.
#[must_use]
pub fn drop_overlay(k: &Kit, destination: &str, key: &'static str) -> El {
    let badge_side = k.text_size(40.0).min(52.0);
    let card = col()
        .max_w(k.text_size(320.0))
        .px(20.0)
        .py(16.0)
        .gap(8.0)
        .items_center()
        .radius(k.radius.lg)
        .fill(theme::tokens(k).raised)
        .border(1.5, k.c.border_focus)
        .shadow(4.0, 16.0, k.c.black.alpha(0.14))
        .child(
            row()
                .size(badge_side, badge_side)
                .radius(k.radius.md)
                .center()
                .fill(k.c.text_accent.alpha(0.14))
                .a11y_hidden()
                .child(icon(&icons::PAPERCLIP, k.text_size(20.0)).color(k.c.text_accent)),
        )
        .child(text("Drop files to attach").font(k.text(TextStyle::new(15.0, 650.0))).color(k.c.text_base))
        .child(text(destination.to_owned()).font(k.ty.ui).color(k.c.text_muted).truncate());

    el().key(key)
        .pin(Some(10.0), Some(10.0), Some(10.0), Some(10.0))
        .radius(k.radius.lg)
        .fill(k.c.bg_base.alpha(0.86))
        .border(2.0, k.c.border_focus)
        .center()
        .role("status")
        .label(format!("Drop files to attach to {destination}"))
        .child(card)
}

/// Draws simple file rows (icon, name, and size) inside a confirmed or pending message.
#[must_use]
pub fn message_files(k: &Kit, files: &[File], compact: bool) -> El {
    let badge_side = k.text_size(if compact { 24.0 } else { 28.0 });
    let icon_side = k.text_size(if compact { 14.0 } else { 15.0 });
    files.iter().fold(col().key("message-files").role("list").label("Attached files").w_full().min_w(0.0).gap(4.0), |stack, file| {
        let size = format_bytes(u64::try_from(file.size).unwrap_or(0));
        let row_item = row()
            .key(format!("file-{}", file.id))
            .role("listitem")
            .label(format!("{}, {}", file.name, size))
            .w_full()
            .max_w(k.text_size(380.0))
            .min_w(0.0)
            .px(if compact { 8.0 } else { 10.0 })
            .py(if compact { 5.0 } else { 7.0 })
            .gap(8.0)
            .center_y()
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_weak)
            .child(
                row()
                    .size(badge_side, badge_side)
                    .radius(k.radius.sm)
                    .center()
                    .fill(k.c.layer_02)
                    .a11y_hidden()
                    .child(icon(file_icon(file.kind), icon_side).color(k.c.icon_muted)),
            )
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(1.0)
                    .child(text(file.name.clone()).font(k.ty.text_small_medium).color(k.c.text_base).truncate())
                    .child(text(size).font(k.ty.small).color(k.c.text_muted).truncate()),
            );
        stack.child(row_item)
    })
}
