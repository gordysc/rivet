//! The question asked before anything that can't be undone, and other small dialogs.

use std::fmt;
use std::rc::Rc;

use jiff::Timestamp;
use rivet_core::account::Secret;
use rivet_core::workspace::Role;
use rune::{El, Tx, col, row, text};
use rune_kit::{Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Dialog};

use super::{Ui, widgets};
use crate::app::App;

/// A confirmation can resume a navigation and move keyboard focus in the same transaction.
type ConfirmAction = dyn Fn(&mut App, &mut Tx);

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
    action: Rc<ConfirmAction>,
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
        Self::with_tx(title, body, verb, move |s, _| action(s))
    }

    /// Keeps the window transaction available for commands that restore focus.
    pub(crate) fn with_tx(
        title: impl Into<String>,
        body: impl Into<String>,
        verb: &'static str,
        action: impl Fn(&mut App, &mut Tx) + 'static,
    ) -> Self {
        Self { title: title.into(), body: body.into(), verb, action: Rc::new(action) }
    }
}

/// The open question, if there is one.
pub fn confirm(app: &App, ui: &mut Ui<'_>) {
    let Some(confirm) = &app.confirm else { return };
    let k = ui.k;
    let cancel = Button::new("Cancel").variant(ButtonVariant::Ghost).on_press(|s: &mut App| s.confirm = None);
    let act = Button::new(confirm.verb).variant(ButtonVariant::Danger).on_press(|s: &mut App, tx: &mut Tx| {
        // `take()` moves `Confirm` out of `s.confirm` so `(confirm.action)(s,tx)` can borrow `&mut App`.
        if let Some(confirm) = s.confirm.take() {
            (confirm.action)(s, tx);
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

/// Issued invite payload returned by `workspaces.createInvite`.
#[derive(Clone, Debug)]
pub struct IssuedInvite {
    /// Lets whoever has it join.
    pub code: Secret,
    /// When it stops working.
    pub expires: Timestamp,
}

/// State of the workspace invite dialog, tying any shown code to the role requested.
///
/// While a new invite is being generated (for example after switching from Member to Guest),
/// `issued` is `None` so an older code for a different role cannot be displayed or copied.
#[derive(Clone, Debug)]
pub struct InviteCode {
    /// Role requested for the current invite.
    pub role: Role,
    /// Issued code and expiry matching [`role`](Self::role), or `None` while loading or on error.
    pub issued: Option<IssuedInvite>,
    /// Error returned by the latest `workspaces.createInvite` call for [`role`](Self::role).
    pub error: Option<String>,
}

impl InviteCode {
    /// Builds an invite dialog already populated with a [`Role::Member`] code, for snapshots.
    #[must_use]
    pub fn member(code: Secret, expires: Timestamp) -> Self {
        Self { role: Role::Member, issued: Some(IssuedInvite { code, expires }), error: None }
    }

    /// Builds a loading invite dialog for `role` with no copyable code yet.
    #[must_use]
    pub fn loading(role: Role) -> Self {
        Self { role, issued: None, error: None }
    }
}

/// The invite dialog, if open.
pub fn invite(app: &App, ui: &mut Ui<'_>) {
    let Some(invite) = &app.invite else { return };
    let k = ui.k;
    let role = invite.role;
    let workspace_name = app.home.as_ref().map(|h| h.store.workspace().name.clone());
    let title = match &workspace_name {
        Some(name) => format!("Invite people to {name}"),
        None => "Invite people".into(),
    };
    let can_pick_role = app.home.as_ref().is_some_and(|h| h.store.me().role >= Role::Admin);
    let role_note = match role {
        Role::Guest => "Guests only see channels they are invited to.",
        _ => "Members can find and join public channels and message anyone.",
    };

    let code_box = match (&invite.issued, &invite.error) {
        (Some(issued), _) => row()
            .key("invite-code-box")
            .w_full()
            .px(14.0)
            .py(12.0)
            .gap(8.0)
            .center_y()
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .child(
                text(issued.code.expose().to_owned())
                    .font(k.ty.mono)
                    .color(k.c.text_base)
                    .selectable(true)
                    .wrap_anywhere()
                    .grow(1.0)
                    .min_w(0.0),
            ),
        (None, Some(error)) => row()
            .key("invite-code-error")
            .w_full()
            .px(14.0)
            .py(10.0)
            .gap(8.0)
            .center_y()
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.danger.border)
            .child(widgets::problem(k, error).grow(1.0).min_w(0.0))
            .child(widgets::secondary(k, "Try again", move |s: &mut App| s.invite_with_role(role)).key("invite-retry")),
        (None, None) => row()
            .key("invite-code-loading")
            .w_full()
            .px(14.0)
            .py(12.0)
            .gap(8.0)
            .center_y()
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_weak)
            .child(widgets::busy(k, "Creating invite code…")),
    };

    let mut meta = row().w_full().gap(8.0).center_y().flex_wrap().child(
        Badge::new(if role == Role::Guest { "Guest invite" } else { "Member invite" })
            .variant(if role == Role::Guest { BadgeVariant::Warning } else { BadgeVariant::Subtle })
            .build(k),
    );
    if let Some(issued) = &invite.issued {
        let until = app.zone.to_datetime(issued.expires).strftime("%B %-d, %Y");
        meta = meta.child(text(format!("Expires {until}")).font(k.ty.text_small).color(k.c.text_muted));
    }

    let mut body = col()
        .w_full()
        .px(20.0)
        .gap(12.0)
        .child(
            text("Share this code with the people you want to invite. It is shown once, so copy it before closing.")
                .font(k.ty.ui)
                .color(k.c.text_muted)
                .wrap(),
        )
        .child(code_box)
        .child(meta)
        .child(text(role_note).font(k.ty.text_small).color(k.c.text_muted).wrap());

    if can_pick_role {
        let member_active = role != Role::Guest;
        body = body.child(
            row()
                .w_full()
                .gap(6.0)
                .center_y()
                .role("radiogroup")
                .label("Invite role")
                .child(text("Role:").font(k.ty.small_medium).color(k.c.text_muted))
                .child(
                    row()
                        .key("invite-role-member")
                        .min_h(k.text_size(26.0))
                        .px(10.0)
                        .py(3.0)
                        .center()
                        .radius(k.radius.md)
                        .fill(if member_active { k.c.text_accent.alpha(0.14) } else { k.c.layer_01 })
                        .border(1.0, if member_active { k.c.text_accent.alpha(0.6) } else { k.c.border_weak })
                        .hover_fill(k.c.hover)
                        .role("radio")
                        .label("Member invite")
                        .focusable(true)
                        .checked(member_active)
                        .on_press(|s: &mut App| {
                            if s.invite.as_ref().is_none_or(|inv| inv.role != Role::Member || inv.error.is_some()) {
                                s.invite_with_role(Role::Member);
                            }
                        })
                        .child(text("Member").font(k.ty.text_small_medium).color(if member_active {
                            k.c.text_accent
                        } else {
                            k.c.text_base
                        })),
                )
                .child(
                    row()
                        .key("invite-role-guest")
                        .min_h(k.text_size(26.0))
                        .px(10.0)
                        .py(3.0)
                        .center()
                        .radius(k.radius.md)
                        .fill(if !member_active { k.c.text_accent.alpha(0.14) } else { k.c.layer_01 })
                        .border(1.0, if !member_active { k.c.text_accent.alpha(0.6) } else { k.c.border_weak })
                        .hover_fill(k.c.hover)
                        .role("radio")
                        .label("Guest invite")
                        .focusable(true)
                        .checked(!member_active)
                        .on_press(|s: &mut App| {
                            if s.invite.as_ref().is_none_or(|inv| inv.role != Role::Guest || inv.error.is_some()) {
                                s.invite_with_role(Role::Guest);
                            }
                        })
                        .child(text("Guest").font(k.ty.text_small_medium).color(if !member_active {
                            k.c.text_accent
                        } else {
                            k.c.text_base
                        })),
                ),
        );
    }

    let copy = Button::new("Copy code")
        .variant(ButtonVariant::Contrast)
        .control_size(ControlSize::Regular)
        .disabled(invite.issued.is_none())
        .on_press(|s: &mut App, tx: &mut Tx| {
            // Only copy when an issued code matching the currently chosen role is ready.
            let Some(code) = s.invite.as_ref().and_then(|inv| inv.issued.as_ref()).map(|issued| issued.code.expose().to_owned()) else {
                return;
            };
            s.close_invite();
            tx.copy(&code);
            tx.focus("workspace", false);
            s.toast("Invite code copied.");
        })
        .build(k)
        .key("invite-copy");

    let width = (ui.width - 32.0).min(k.text_size(460.0).min(620.0));
    Dialog::new("invite", title)
        .width(width)
        .fit()
        .open(true)
        .focus_return("workspace")
        .on_close(|s: &mut App| s.close_invite())
        .child(body)
        .child(footer(
            widgets::quiet(k, "Close", |s: &mut App, tx: &mut Tx| {
                s.close_invite();
                tx.focus("workspace", false);
            })
            .key("invite-close"),
            copy,
        ))
        .build(k, &mut ui.layer);
}
