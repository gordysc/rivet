//! Pieces shared by every page. Reach for these before building something new.

use rivet_core::channel::ChannelKind;
use rune::{El, Icon, TextEdit, TextStyle, Tx, col, icon, row, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, ScrollBar, Spinner, TextInput,
};

use crate::app::App;
use crate::{icons, theme};

/// The heading of a page or dialog.
pub const TITLE: TextStyle = TextStyle { line_height: 28.0, ..TextStyle::new(21.0, 650.0) };

/// The heading of a page that has the window to itself.
pub const DISPLAY: TextStyle = TextStyle { line_height: 34.0, ..TextStyle::new(26.0, 650.0) };

// Status

/// Something is on its way.
#[must_use]
pub fn busy(k: &Kit, label: &str) -> El {
    row()
        .gap(8.0)
        .center_y()
        .role("status")
        .label(label.to_owned())
        .child(Spinner::new().size(k.text_size(14.0)).build(k))
        .child(text(label.to_owned()).font(k.ty.ui).color(k.c.text_muted).a11y_hidden())
}

/// How many messages call for the reader.
#[must_use]
pub fn badge(k: &Kit, count: i64) -> El {
    let label = if count > 99 { "99+".to_owned() } else { count.to_string() };
    let spoken = if count == 1 { "1 unread mention".to_owned() } else { format!("{label} unread mentions") };
    let height = k.text_size(18.0);
    row()
        .h(height)
        .min_w(height)
        .px(5.0)
        .center()
        .radius(height * 0.5)
        .fill(theme::tokens(k).copper)
        .role("status")
        .label(spoken)
        .child(text(label).font(k.text(TextStyle::new(11.0, 650.0))).color(k.c.white).a11y_hidden())
}

/// The sign beside a channel's name.
#[must_use]
pub fn channel_icon(kind: ChannelKind) -> &'static Icon {
    match kind {
        ChannelKind::Public => &icons::HASH,
        ChannelKind::Private => &icons::LOCK,
        ChannelKind::Dm => &icons::USER,
        ChannelKind::Group => &icons::USERS,
    }
}

/// A small "App" mark shown beside a bot member's name, with an accessible label.
#[must_use]
pub fn app_badge(k: &Kit) -> El {
    Badge::new("App").variant(BadgeVariant::Subtle).build(k).label("App")
}

// Buttons

/// The one prominent action on a page or in a dialog.
///
/// The generic marker `M` lets `IntoPressHandler<M>` accept both `|&mut App|` and
/// `|&mut App, &mut Tx|` closures.
pub fn primary<M>(k: &Kit, label: &str, act: impl rune::IntoPressHandler<M>) -> El {
    Button::new(label).variant(ButtonVariant::Contrast).control_size(ControlSize::Regular).on_press(act).build(k)
}

/// The prominent action under a form, as wide as its fields.
pub fn submit<M>(k: &Kit, label: &str, act: impl rune::IntoPressHandler<M>) -> El {
    Button::new(label).variant(ButtonVariant::Contrast).control_size(ControlSize::Large).on_press(act).build(k).w_full()
}

/// An action beside the prominent one.
pub fn secondary<M>(k: &Kit, label: &str, act: impl rune::IntoPressHandler<M>) -> El {
    Button::new(label).variant(ButtonVariant::Neutral).control_size(ControlSize::Regular).on_press(act).build(k)
}

/// The height of a field, in points, with its outline.
const FIELD_HEIGHT: f32 = 30.0;

/// An action on the line of the field it belongs to, and as tall as that field.
pub fn beside_field<M>(k: &Kit, label: &str, act: impl rune::IntoPressHandler<M>) -> El {
    secondary(k, label, act).h(k.text_size(FIELD_HEIGHT))
}

/// A way out, or an action that shouldn't draw the eye.
pub fn quiet<M>(k: &Kit, label: &str, act: impl rune::IntoPressHandler<M>) -> El {
    Button::new(label).variant(ButtonVariant::Ghost).control_size(ControlSize::Regular).on_press(act).build(k)
}

/// An icon with a tooltip that's also its accessible name.
pub fn icon_button<M>(k: &Kit, glyph: &'static Icon, help: &str, act: impl rune::IntoPressHandler<M>) -> El {
    IconButton::new(glyph).variant(IconButtonVariant::GhostMuted).label(help).help(help).on_press(act).build(k)
}

// Fields

/// Finds the text a field edits.
pub type Access = fn(&mut App) -> &mut TextEdit;

/// A labelled field. Return calls `submit`.
pub fn field(k: &Kit, edit: &TextEdit, label: &str, placeholder: &str, access: Access, submit: fn(&mut App, &mut Tx)) -> El {
    labelled(k, label, TextInput::new(edit).label(label).placeholder(placeholder).width(None).on_edit(access).on_submit(submit).build(k))
}

/// A labelled field that hides what's typed.
pub fn password(k: &Kit, edit: &TextEdit, label: &str, access: Access, submit: fn(&mut App, &mut Tx)) -> El {
    labelled(k, label, TextInput::new(edit).label(label).secure().width(None).on_edit(access).on_submit(submit).build(k))
}

/// Stacks a field `label` above `field` with a stable key derived from `label`.
pub fn labelled(k: &Kit, label: &str, field: El) -> El {
    col()
        .key(format!("field-{label}"))
        .w_full()
        .gap(6.0)
        .child(text(label.to_owned()).font(k.ty.text_small_medium).color(k.c.text_base))
        .child(field)
}

// Layout

/// `body`, scrolling vertically with a scroll bar, filling its parent.
pub fn scroll(k: &Kit, key: &str, body: El) -> El {
    ScrollBar::scroll_bar(
        col().key(key).w_full().h_full().min_h(0.0).items_center().scroll(rune::ScrollSpec { stick_bottom: false }).child(body),
        k,
    )
}

/// What a page shows when there's nothing in it: what would be here, and how to get it.
#[must_use]
pub fn empty(k: &Kit, glyph: &'static Icon, title: &str, detail: &str, action: Option<El>) -> El {
    let box_size = k.text_size(48.0).min(64.0);
    let mut body = col()
        .max_w(400.0)
        .gap(6.0)
        .items_center()
        .child(
            row()
                .size(box_size, box_size)
                .mb(8.0)
                .radius(14.0)
                .center()
                .fill(k.c.layer_02)
                .a11y_hidden()
                .child(icon(glyph, k.text_size(22.0).min(30.0)).color(k.c.icon_muted)),
        )
        .child(text(title.to_owned()).font(k.ty.body_medium).color(k.c.text_base).wrap().align(rune::Align::Center))
        .child(text(detail.to_owned()).font(k.ty.ui).color(k.c.text_muted).wrap().align(rune::Align::Center));
    if let Some(action) = action {
        body = body.child(row().mt(12.0).gap(8.0).child(action));
    }
    col().key("empty").w_full().h_full().center().padding(24.0).child(body)
}

/// Why something didn't work, beside the form or button that tried.
#[must_use]
pub fn problem(k: &Kit, reason: &str) -> El {
    row()
        .key("problem")
        .w_full()
        .gap(8.0)
        .items_start()
        .role("alert")
        .child(icon(&icons::ALERT, k.text_size(16.0)).color(k.c.danger.icon).a11y_hidden())
        .child(text(reason.to_owned()).font(k.ty.ui).color(k.c.danger.fg).wrap().grow(1.0).min_w(0.0))
}
