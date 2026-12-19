//! Notices that come and go at the window's corner.

use rune::{LiveRegion, Tx, icon, row};
use rune_kit::{Button, ButtonVariant, ControlSize, Toast, ToastRegion};

use super::Ui;
use crate::app::App;
use crate::icons;
use crate::later::DueToastTarget;

/// The notices showing now.
pub fn view(app: &App, ui: &mut Ui<'_>) {
    if app.toasts.is_empty() {
        return;
    }
    let k = ui.k;
    // Above the composer, so that a notice never covers what's being written.
    let bottom = if app.home.is_some() { 96.0 } else { 20.0 };
    let width = (ui.width - 40.0).min(k.text_size(380.0));
    let region = app.toasts.iter().fold(ToastRegion::new().pin(None, None, Some(20.0), Some(bottom)).gap(8.0), |region, item| {
        // Copy `id` (`u64` is `Copy`) so each `move` closure owns it instead of borrowing `item`.
        let id = item.id;
        let built = if let Some(target) = &item.due {
            let title = match target {
                DueToastTarget::Reminder { .. } => "Reminder",
                DueToastTarget::SavedItem { .. } => "Saved item due",
            };
            let t_open = target.clone();
            let t_complete = target.clone();
            let t_snooze = target.clone();
            let buttons = row()
                .w_full()
                .gap(6.0)
                .flex_wrap()
                .center_y()
                .child(
                    Button::new("Open")
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut App, tx: &mut Tx| s.due_toast_open(id, t_open.clone(), tx))
                        .build(k)
                        .key(format!("toast-open-{id}")),
                )
                .child(
                    Button::new("Complete")
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut App| s.due_toast_complete(id, t_complete.clone()))
                        .build(k)
                        .key(format!("toast-complete-{id}")),
                )
                .child(
                    Button::new("Remind me later")
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut App, tx: &mut Tx| s.due_toast_snooze(id, t_snooze.clone(), tx))
                        .build(k)
                        .key(format!("toast-snooze-{id}")),
                );
            Toast::new(format!("toast-{id}"), title)
                .description(item.text.clone())
                .wrap_title(true)
                .width(width)
                .lead(icon(&icons::BELL, k.text_size(16.0)).color(k.c.text_accent).a11y_hidden())
                .child(buttons)
                .on_close(move |s: &mut App| s.toasts.retain(|t| t.id != id))
                .build(k)
                .live_region(LiveRegion::Polite)
        } else {
            let (glyph, ink, live) = if item.error {
                (&icons::ALERT, k.c.danger.icon, LiveRegion::Assertive)
            } else {
                (&icons::CHECK, k.c.success.icon, LiveRegion::Polite)
            };
            Toast::new(format!("toast-{id}"), item.text.clone())
                .wrap_title(true)
                .width(width)
                .lead(icon(glyph, k.text_size(16.0)).color(ink).a11y_hidden())
                .on_close(move |s: &mut App| s.toasts.retain(|t| t.id != id))
                .build(k)
                .live_region(live)
        };
        region.toast(built)
    });
    ui.layer.push(region.build(k));
}
