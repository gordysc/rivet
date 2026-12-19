//! Shared layout building blocks for settings pages: rows, blocks, group headings, and lists.

use rune::{El, col, el, row, text};
use rune_kit::Kit;

/// A setting with its title and description beside `control`, wrapping onto a second line when room
/// runs short (such as at 150% text in a narrow window).
#[must_use]
pub fn setting_row(k: &Kit, title: &str, description: &str, control: El) -> El {
    row()
        .w_full()
        .gap(12.0)
        .flex_wrap()
        .center_y()
        .child(
            col()
                .grow(1.0)
                .min_w(k.text_size(180.0).min(240.0))
                .gap(2.0)
                .child(text(title.to_owned()).font(k.ty.ui_medium).color(k.c.text_base).wrap())
                .child(text(description.to_owned()).font(k.ty.text_small).color(k.c.text_muted).wrap()),
        )
        .child(control)
}

/// A setting whose control spans the full width below its title and description.
#[must_use]
pub fn setting_block(k: &Kit, title: &str, description: &str, body: El) -> El {
    col()
        .w_full()
        .gap(10.0)
        .child(
            col()
                .w_full()
                .gap(2.0)
                .child(text(title.to_owned()).font(k.ty.ui_medium).color(k.c.text_base).wrap())
                .child(text(description.to_owned()).font(k.ty.text_small).color(k.c.text_muted).wrap()),
        )
        .child(body)
}

/// A quiet heading above a group of related settings or shortcuts.
#[must_use]
pub fn group_heading(k: &Kit, title: &str) -> El {
    text(title.to_owned()).font(k.ty.text_small_medium).color(k.c.text_muted).role("heading").wrap()
}

/// A subtle horizontal divider separating settings sections.
#[must_use]
pub fn divider(k: &Kit) -> El {
    el().w_full().h(1.0).fill(k.c.border_weak)
}

/// A bordered container stacking `rows` separated by hairline rules.
#[must_use]
pub fn card_list(k: &Kit, rows: impl IntoIterator<Item = El>) -> El {
    let mut list = col().w_full().radius(k.radius.lg).fill(k.c.bg_base).border(1.0, k.c.border_base);
    for (index, item) in rows.into_iter().enumerate() {
        if index > 0 {
            list = list.child(divider(k));
        }
        list = list.child(item);
    }
    list
}
