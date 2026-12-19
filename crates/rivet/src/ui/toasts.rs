//! Notices that come and go at the window's corner.

use rune::{LiveRegion, icon};
use rune_kit::{Toast, ToastRegion};

use super::Ui;
use crate::app::App;
use crate::icons;

/// The notices showing now.
pub fn view(app: &App, ui: &mut Ui<'_>) {
    if app.toasts.is_empty() {
        return;
    }
    let k = ui.k;
    // Above the composer, so that a notice never covers what's being written.
    let bottom = if app.home.is_some() { 96.0 } else { 20.0 };
    let width = (ui.width - 40.0).min(k.text_size(360.0));
    let region = app.toasts.iter().fold(ToastRegion::new().pin(None, None, Some(20.0), Some(bottom)).gap(8.0), |region, item| {
        let (glyph, ink, live) = if item.error {
            (&icons::ALERT, k.c.danger.icon, LiveRegion::Assertive)
        } else {
            (&icons::CHECK, k.c.success.icon, LiveRegion::Polite)
        };
        // Copy `id` (`u64` is `Copy`) so the `move` closure owns it instead of borrowing `item`.
        let id = item.id;
        let toast = Toast::new(format!("toast-{id}"), item.text.clone())
            .wrap_title(true)
            .width(width)
            .lead(icon(glyph, k.text_size(16.0)).color(ink).a11y_hidden())
            .on_close(move |s: &mut App| s.toasts.retain(|t| t.id != id));
        region.toast(toast.build(k).live_region(live))
    });
    ui.layer.push(region.build(k));
}
