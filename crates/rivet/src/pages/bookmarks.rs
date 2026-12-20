//! The channel bookmark bar, its overflow and action menus, and the bookmark editor.

use rivet_core::BookmarkId;
use rivet_core::bookmarks::{Bookmark, check_emoji, check_title, check_url};
use rune::{El, HasPopup, Tx, col, icon, row, text};
use rune_kit::{Button, ButtonVariant, Dialog, Kit, Placement, Popover, TextInput};

use crate::app::bookmarks::{Form, Menu};
use crate::app::{App, Home};
use crate::emoji_picker::PickerTarget;
use crate::preferences::Density;
use crate::ui::{Ui, emoji, widgets};
use crate::{icons, theme};

/// The button at the end of a nonempty bar, or in the header of an admin's public preview.
pub(crate) fn add_button(k: &Kit, key: &'static str) -> El {
    widgets::icon_button(k, &icons::PLUS, "Add bookmark", move |s: &mut App, tx: &mut Tx| {
        s.open_bookmark_form(None, false, key.into(), tx);
    })
    .key(key)
}

/// The title width includes the icon, padding, and the separate menu button.
fn item_width(k: &Kit, item: &Bookmark) -> f32 {
    let title = rune::text::measure(&item.title, &[], k.ty.text_small_medium, None).0.ceil();
    title.min(k.text_size(164.0)) + k.text_size(40.0) + 18.0
}

/// Fits the longest prefix in the actual pane. Reserve the More button only if another link remains.
pub(crate) fn bar(home: &Home, ui: &mut Ui<'_>, width: f32) -> El {
    let k = ui.k;
    let links = home.links();
    let height = k.text_size(if ui.prefs.density == Density::Compact { 24.0 } else { 28.0 });
    let manage = home.can_manage_bookmarks();
    let more_width = k.text_size(68.0);
    let mut remaining = width - 24.0 - if manage { height + 4.0 } else { 0.0 };
    let mut bar = row()
        .key("bookmark-bar")
        .w_full()
        .px(10.0)
        .py(3.0)
        .gap(4.0)
        .center_y()
        .role("region")
        .label("Channel bookmarks")
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_weak);
    let mut shown = 0;
    for (i, item) in links.iter().enumerate() {
        let reserve = if i + 1 < links.len() { more_width + 4.0 } else { 0.0 };
        let room = remaining - reserve;
        let mut w = item_width(k, item);
        if w > room {
            if i > 0 || room < k.text_size(90.0) {
                break;
            }
            w = room;
        }
        let mut link = open_button(home, k, item, false).h(height).grow(1.0).min_w(0.0);
        if manage && home.bookmarks.moving.is_none() {
            let target = item.id;
            link = link
                .drag_payload(item.id)
                .drag_preview_label(item.title.clone())
                .on_payload_drop_as(move |s: &mut App, source: &BookmarkId, _, _| s.move_bookmark(*source, target));
        }
        bar = bar.child(
            row()
                .key(format!("bookmark-{}", item.id))
                .w(w)
                .center_y()
                .radius(k.radius.md)
                .hover_fill(k.c.hover)
                .child(link)
                .child(menu_button(home, k, item).size(k.text_size(22.0), height)),
        );
        shown += 1;
        remaining -= w + 4.0;
    }
    if shown < links.len() || home.bookmarks.menu == Some(Menu::More) {
        bar = bar.child(
            row()
                .key("bookmarks-more")
                .w(more_width)
                .h(height)
                .center()
                .gap(4.0)
                .radius(k.radius.md)
                .role("button")
                .label("More bookmarks")
                .has_popup(HasPopup::Dialog)
                .expanded(home.bookmarks.menu == Some(Menu::More))
                .focusable(true)
                .hover_fill(k.c.hover)
                .on_press(|s: &mut App, tx: &mut Tx| show_menu(s, Menu::More, tx))
                .child(text("More").font(k.ty.text_small_medium).color(k.c.text_muted))
                .child(icon(&icons::CHEVRON_DOWN, k.text_size(12.0)).color(k.c.icon_muted).a11y_hidden()),
        );
    }
    if manage {
        bar = bar.child(add_button(k, "bookmark-add").size(height, height));
    }
    if let Some(menu) = home.bookmarks.menu {
        menu_view(home, ui, menu, shown);
    }
    bar
}

/// Draws the sign in the same space for links, built-in emoji and custom images.
fn sign(home: &Home, k: &Kit, name: Option<&str>) -> El {
    let side = k.text_size(18.0);
    match name {
        Some(name) => emoji::boxed(k, home, name, 14.0, side),
        None => row().size(side, side).center().a11y_hidden().child(icon(&icons::LINK, k.text_size(14.0)).color(k.c.icon_muted)),
    }
}

/// Shows the full destination in help and the accessible name. Check it again before the OS sees it.
fn open_button(home: &Home, k: &Kit, item: &Bookmark, address: bool) -> El {
    let id = item.id;
    let help = format!("{} — {}", item.title, item.url);
    let mut caption =
        col().grow(1.0).min_w(0.0).child(text(item.title.clone()).font(k.ty.text_small_medium).color(k.c.text_base).truncate());
    if address {
        let url = text(item.url.clone()).key("address").font(k.ty.text_small).color(k.c.text_muted);
        // Keep the overflow rows uniform. The individual menu lets the reader inspect the entire address.
        let full = home.bookmarks.menu == Some(Menu::Item(id));
        caption = caption.child(if full { url.wrap_anywhere() } else { url.truncate() });
    }
    row()
        .key(format!("bookmark-open-{id}"))
        .px(6.0)
        .gap(6.0)
        .center_y()
        .radius(k.radius.sm)
        .role("link")
        .label(help.clone())
        .help(help)
        .focusable(true)
        .hover_fill(k.c.hover)
        .on_press(move |s: &mut App, tx: &mut Tx| {
            let Some(home) = &mut s.home else { return };
            home.bookmarks.menu = None;
            let Some(item) = home.bookmark(id) else { return };
            if !check_url(&item.url).is_ok_and(|url| tx.open_url(url).is_ok()) {
                s.toast_error("Could not open the link. Check the address.");
            }
        })
        .child(sign(home, k, item.emoji.as_deref()))
        .child(caption)
}

/// Opens a menu by ID so a gateway update can change its text and destination in place.
fn menu_button(home: &Home, k: &Kit, item: &Bookmark) -> El {
    let id = item.id;
    let label = format!("Options for {}", item.title);
    row()
        .key(format!("bookmark-options-{id}"))
        .center()
        .radius(k.radius.sm)
        .hover_fill(k.c.hover)
        .role("button")
        .focusable(true)
        .label(label.clone())
        .has_popup(HasPopup::Dialog)
        .expanded(home.bookmarks.menu == Some(Menu::Item(id)))
        .help(label)
        .on_press(move |s: &mut App, tx: &mut Tx| show_menu(s, Menu::Item(id), tx))
        .child(icon(&icons::CHEVRON_DOWN, k.text_size(12.0)).color(k.c.icon_muted).a11y_hidden())
}

/// Transfers focus to the first link in the new popover.
fn show_menu(app: &mut App, menu: Menu, tx: &mut Tx) {
    let Some(home) = &mut app.home else { return };
    home.bookmarks.menu = Some(menu);
    tx.focus_when_shown("bookmark-menu-first", false);
}

/// Aligns menu actions with the link above them.
fn action<M>(k: &Kit, glyph: &'static rune::Icon, label: &'static str, danger: bool, press: impl rune::IntoPressHandler<M>) -> El {
    row()
        .w_full()
        .px(7.0)
        .gap(8.0)
        .center_y()
        .h(k.text_size(30.0))
        .radius(k.radius.sm)
        .hover_fill(k.c.hover)
        .focusable(true)
        .role("button")
        .label(label)
        .on_press(press)
        .child(icon(glyph, k.text_size(15.0)).color(if danger { k.c.danger.icon } else { k.c.icon_muted }).a11y_hidden())
        .child(text(label).font(k.ty.ui).color(if danger { k.c.danger.fg } else { k.c.text_base }).a11y_hidden())
}

/// A scrollable overflow list or one bookmark's actions. A moved link can cross the overflow boundary.
fn menu_view(home: &Home, ui: &mut Ui<'_>, menu: Menu, shown: usize) {
    let k = ui.k;
    let links = home.links();
    let more = "bookmarks-more".to_owned();
    let (anchor, body) = match menu {
        Menu::More => {
            // A resize can make every item fit while this menu still has focus.
            let items = if shown == links.len() { links } else { &links[shown..] };
            let height = k.text_size(48.0);
            let mut list = col().w_full();
            for (i, item) in items.iter().enumerate() {
                let mut link = open_button(home, k, item, true).grow(1.0).min_w(0.0).h(height);
                if i == 0 {
                    link = link.key("bookmark-menu-first");
                }
                list = list.child(
                    row()
                        .key(format!("bookmark-overflow-{}", item.id))
                        .w_full()
                        .center_y()
                        .child(link)
                        .child(menu_button(home, k, item).size(k.text_size(30.0), height)),
                );
            }
            let h = (items.len() as f32 * height).min(((ui.height - 150.0) / height).floor() * height);
            (more, col().w_full().h(h).child(widgets::scroll(k, "bookmarks-scroll", list)))
        }
        Menu::Item(id) => {
            let Some(i) = links.iter().position(|item| item.id == id) else { return };
            let anchor = if i < shown { format!("bookmark-options-{id}") } else { more };
            let link = open_button(home, k, &links[i], true).w_full().py(8.0).key("bookmark-menu-first");
            let address = col()
                .key("bookmark-address")
                .w_full()
                .max_h(k.text_size(96.0))
                .scroll(rune::ScrollSpec { stick_bottom: false })
                .child(link);
            let mut body = col().w_full().gap(2.0).child(address);
            if home.can_manage_bookmarks() {
                let trigger = anchor.clone();
                body = body.child(
                    action(k, &icons::PENCIL, "Edit bookmark", false, move |s: &mut App, tx: &mut Tx| {
                        s.open_bookmark_form(Some(id), false, trigger.clone(), tx);
                    })
                    .key("bookmark-edit")
                    .w_full(),
                );
                if home.bookmarks.moving.is_none() {
                    for (label, key, glyph, index) in [
                        ("Move left", "bookmark-left", &icons::ARROW_LEFT, i.checked_sub(1)),
                        ("Move right", "bookmark-right", &icons::ARROW_RIGHT, Some(i + 1)),
                    ] {
                        if let Some(other) = index.and_then(|j| links.get(j)) {
                            let target = other.id;
                            body = body.child(action(k, glyph, label, false, move |s: &mut App| s.move_bookmark(id, target)).key(key));
                        }
                    }
                }
                let trigger = anchor.clone();
                body = body.child(
                    action(k, &icons::TRASH, "Remove bookmark", true, move |s: &mut App, tx: &mut Tx| {
                        s.open_bookmark_form(Some(id), true, trigger.clone(), tx);
                    })
                    .key("bookmark-remove")
                    .w_full(),
                );
            }
            (anchor, body)
        }
    };
    Popover::new("bookmark-menu")
        .content_key("bookmark-menu-panel")
        .label("Bookmarks")
        .open(true)
        .anchor_key(anchor)
        .placement(Placement::BottomStart)
        .gutter(5.0)
        .focus_return(true)
        .close_on_escape(true)
        .on_close_tx(|s: &mut App, tx| {
            s.close_top(tx);
        })
        .surface_fill(theme::tokens(k).raised)
        .width(k.text_size(396.0).min(ui.width - 32.0))
        .padding(6.0)
        .child(body)
        .build_overlay(k, &mut ui.layer);
}

/// One field with its own validation message.
fn field(k: &Kit, form: &Form, title: bool) -> El {
    let (key, label, value, check, access): (_, _, _, _, widgets::Access) = if title {
        ("bookmark-title", "Title", &form.title, check_title(&form.title.text), App::bookmark_title)
    } else {
        ("bookmark-url", "Address", &form.url, check_url(&form.url.text), App::bookmark_url)
    };
    let mut body =
        col().key(format!("{key}-field")).w_full().gap(5.0).child(text(label).font(k.ty.text_small_medium).color(k.c.text_base)).child(
            TextInput::new(value)
                .label(label)
                .width(None)
                .read_only(form.pending.is_some())
                .on_edit(access)
                .on_submit(App::submit_bookmark)
                .build(k)
                .key(key),
        );
    if form.validate
        && let Err(error) = check
    {
        body = body.child(widgets::problem(k, &error.message).key(format!("{key}-error")));
    }
    body
}

/// One dialog for a new link, an edit or an explicit removal confirmation.
pub(crate) fn dialog(home: &Home, ui: &mut Ui<'_>) {
    let Some(form) = &home.bookmarks.form else { return };
    let k = ui.k;
    let mut body = col().w_full().px(20.0).py(8.0).gap(12.0);
    let (dialog, verb, variant) = if form.remove {
        let Some(item) = &form.original else { return };
        body = body
            .child(text("This removes the bookmark for everyone in this conversation.").font(k.ty.ui).color(k.c.text_base).wrap())
            .child(text(item.title.clone()).font(k.ty.ui_medium).color(k.c.text_base).truncate().help(item.title.clone()))
            .child(text(item.url.clone()).font(k.ty.ui).color(k.c.text_muted).truncate().help(item.url.clone()));
        (Dialog::alert("bookmark-confirm", "Remove bookmark?"), "Remove", ButtonVariant::Danger)
    } else {
        let new = form.original.is_none();
        let name = if new { "Add bookmark" } else { "Edit bookmark" };
        body = body.child(field(k, form, true)).child(field(k, form, false));
        let selected = !form.emoji.is_empty();
        let mut choices = row().w_full().gap(8.0).center_y().flex_wrap().child(sign(home, k, selected.then_some(&form.emoji))).child(
            widgets::secondary(k, if selected { "Change emoji" } else { "Choose emoji" }, |s: &mut App, tx: &mut Tx| {
                s.open_emoji_picker(PickerTarget::Bookmark, "bookmark-emoji".into(), tx);
            })
            .key("bookmark-emoji"),
        );
        if selected {
            choices = choices.child(widgets::quiet(k, "Clear emoji", |s: &mut App| s.set_bookmark_emoji("")).key("bookmark-clear"));
        }
        body = body.child(choices);
        if form.validate
            && let Err(error) = check_emoji(&form.emoji)
        {
            body = body.child(widgets::problem(k, &error.message).key("bookmark-emoji-error"));
        }
        (Dialog::new("bookmark-editor", name), if new { "Add bookmark" } else { "Save changes" }, ButtonVariant::Contrast)
    };
    if let Some(error) = form.error {
        body = body.child(widgets::problem(k, error).key("bookmark-error"));
    }
    let cancel = widgets::quiet(k, "Cancel", |s: &mut App, tx: &mut Tx| {
        s.close_top(tx);
    })
    .key("bookmark-cancel");
    let act =
        Button::new(verb).variant(variant).disabled(form.pending.is_some()).on_press(App::submit_bookmark).build(k).key("bookmark-submit");
    dialog
        .open(true)
        .width(k.text_size(440.0).min(ui.width - 32.0))
        .fit()
        .body_scrollable(true)
        .focus_return(&form.trigger)
        .on_close_tx(|s: &mut App, tx| {
            s.close_top(tx);
        })
        .child(body)
        .footer(row().w_full().justify_end().center_y().gap(8.0).child(cancel).child(act))
        .build(k, &mut ui.layer);
}
