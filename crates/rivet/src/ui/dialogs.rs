//! The question asked before anything that can't be undone, and other small dialogs.

use std::fmt;
use std::rc::Rc;

use jiff::Timestamp;
use rivet_core::account::Secret;
use rune::{El, Tx, col, row, text};
use rune_kit::{Button, ButtonVariant, Dialog};

use super::{Ui, widgets};
use crate::app::App;

/// A question, and what to do when the answer is yes.
#[derive(Clone)]
pub struct Confirm {
    /// Dialog heading asking the question.
    title: String,
    /// Explanation of what the action will change or lose.
    body: String,
    /// Label for the destructive confirmation button.
    verb: &'static str,
    /// Callback run on confirmation. `Rc` lets `Confirm` stay `Clone` on the UI thread, and
    /// `dyn Fn` erases the closure's concrete type.
    action: Rc<dyn Fn(&mut App)>,
}

// Manual `Debug` because `dyn Fn` cannot derive `Debug`.
impl fmt::Debug for Confirm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Confirm").field("title", &self.title).finish_non_exhaustive()
    }
}

impl Confirm {
    /// Asks `title`. `body` says plainly what will be lost, and `verb` names the button for what it
    /// does: `Delete`, not `OK`.
    pub fn new(title: impl Into<String>, body: impl Into<String>, verb: &'static str, action: impl Fn(&mut App) + 'static) -> Self {
        Self { title: title.into(), body: body.into(), verb, action: Rc::new(action) }
    }
}

/// The open question, if there is one.
pub fn confirm(app: &App, ui: &mut Ui<'_>) {
    let Some(confirm) = &app.confirm else { return };
    let k = ui.k;
    let cancel = Button::new("Cancel").variant(ButtonVariant::Ghost).on_press(|s: &mut App| s.confirm = None);
    let act = Button::new(confirm.verb).variant(ButtonVariant::Danger).on_press(|s: &mut App| {
        // `take()` moves `Confirm` out of `s.confirm` so `(confirm.action)(s)` can borrow `&mut App`.
        if let Some(confirm) = s.confirm.take() {
            (confirm.action)(s);
            s.changed();
        }
    });
    Dialog::alert("confirm", confirm.title.clone())
        .description(confirm.body.clone())
        .width(420.0)
        .fit()
        .open(true)
        .on_close(|s: &mut App| s.confirm = None)
        .child(footer(cancel.build(k).key("confirm-cancel"), act.build(k).key("confirm-yes")))
        .build(k, &mut ui.layer);
}

/// A dialog's buttons: the way out, then the way forward.
#[must_use]
pub fn footer(cancel: El, act: El) -> El {
    row().w_full().padding(16.0).gap(8.0).flex_wrap().center_y().justify_end().child(cancel).child(act)
}

/// An invite to a workspace.
#[derive(Clone, Debug)]
pub struct InviteCode {
    /// Lets whoever has it join.
    pub code: Secret,
    /// When it stops working.
    pub expires: Timestamp,
}

/// The invite just made, if there is one.
pub fn invite(app: &App, ui: &mut Ui<'_>) {
    let Some(invite) = &app.invite else { return };
    let k = ui.k;
    let until = app.zone.to_datetime(invite.expires).strftime("%B %-d");
    let body =
        col()
            .w_full()
            .px(20.0)
            .gap(12.0)
            .child(
                text(format!("Send this code to the people you'd like to invite. It works until {until}."))
                    .font(k.ty.ui)
                    .color(k.c.text_muted)
                    .wrap(),
            )
            .child(row().w_full().px(14.0).py(12.0).radius(k.radius.md).fill(k.c.layer_01).border(1.0, k.c.border_base).child(
                text(invite.code.expose().to_owned()).font(k.ty.mono).color(k.c.text_base).selectable(true).wrap_anywhere().min_w(0.0),
            ));
    let copy = widgets::primary(k, "Copy code", |s: &mut App, tx: &mut Tx| {
        if let Some(invite) = s.invite.take() {
            tx.copy(invite.code.expose());
            s.toast("Invite code copied.");
        }
    });
    Dialog::new("invite", "Invite people")
        .width(440.0)
        .fit()
        .open(true)
        .on_close(|s: &mut App| s.invite = None)
        .child(body)
        .child(footer(widgets::quiet(k, "Close", |s: &mut App| s.invite = None), copy))
        .build(k, &mut ui.layer);
}
