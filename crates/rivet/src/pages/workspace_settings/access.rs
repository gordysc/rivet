//! Member search, access changes, invitations and the shared guest controls.

use rivet_core::admin::{Deactivate, RevokeInvite, TransferOwnership};
use rivet_core::workspace::Role;
use rune::{El, Tx, col, row};
use rune_kit::Kit;

use super::{caption, choice, field, line, note, stack};
use crate::app::{App, Home};
use crate::ui::{avatar, settings, time, widgets};
use crate::workspace_settings::{Editor, Settings};

/// Role order for invitations, member changes and filtering.
const ROLES: [Role; 4] = [Role::Owner, Role::Admin, Role::Member, Role::Guest];

/// Reads members directly from the store so gateway events immediately change the results.
pub(super) fn members(app: &App, home: &Home, p: &Settings, k: &Kit) -> El {
    if let Some(Editor::Member(id)) = p.editor
        && let Some(m) = home.store.member(id)
    {
        return member_form(app, p, m, k);
    }
    let filters = &p.people;
    let query = filters.search.text.trim().to_lowercase();
    let mut people: Vec<_> = home
        .store
        .members()
        .filter(|m| {
            !m.bot
                && filters.role.is_none_or(|r| m.role == r)
                && filters.inactive.is_none_or(|i| i == m.is_deactivated(app.now))
                && (m.display_name.to_lowercase().contains(&query) || m.full_name.to_lowercase().contains(&query))
        })
        .collect();
    people.sort_by_cached_key(|m| (m.display_name.to_lowercase(), m.id));
    let mut roles = line().child(choice(k, "role-all", "All roles", filters.role.is_none(), |p| p.people.role = None));
    for role in ROLES {
        roles = roles.child(choice(k, format!("role-{role:?}"), &format!("{role:?}"), filters.role == Some(role), move |p| {
            p.people.role = Some(role)
        }));
    }
    let mut status = line();
    for (value, label) in [(None, "All statuses"), (Some(false), "Active"), (Some(true), "Inactive")] {
        status = status.child(choice(k, format!("status-{label}"), label, filters.inactive == value, move |p| p.people.inactive = value));
    }
    let mut body = stack().child(field(k, &filters.search, "Search members", "Name", |p| &mut p.people.search)).child(roles).child(status);
    if people.is_empty() {
        return body.child(note(k, "No members match these filters.").key("members-empty"));
    }
    let limit = 50 * (filters.more + 1);
    let rows = people.iter().take(limit).map(|m| {
        let id = m.id;
        let status = if m.is_deactivated(app.now) { "Inactive" } else { "Active" };
        let expiry = m.guest_expires_at.map(|d| format!(" · Ends {}", time::date_long(d, &app.zone))).unwrap_or_default();
        let mut item =
            row().key(format!("member-row-{id}")).w_full().padding(12.0).center_y().gap(10.0).child(avatar::member(k, m, 32.0)).child(
                col()
                    .min_w(0.0)
                    .grow(1.0)
                    .gap(3.0)
                    .child(caption(k, &m.display_name))
                    .child(note(k, &format!("{:?} · {status}{expiry}", m.role))),
            );
        if m.role <= p.role && id != home.store.me().id {
            item = item.child(
                widgets::secondary(k, "Manage", move |app: &mut App, tx: &mut Tx| app.manage_member(id, tx))
                    .label(format!("Manage {}", m.display_name))
                    .key(format!("manage-{id}")),
            );
        }
        item
    });
    body = body.child(settings::card_list(k, rows));
    if people.len() > limit {
        body = body.child(
            widgets::secondary(k, "More members", |app: &mut App| {
                if let Some(p) = &mut app.workspace_settings {
                    p.people.more += 1;
                }
            })
            .key("members-more"),
        );
    }
    body
}

/// Hides ownership actions from admins and role changes from inactive members.
fn member_form(app: &App, p: &Settings, m: &rivet_core::member::Member, k: &Kit) -> El {
    let member = m.id;
    let mut form = stack().child(caption(k, &m.display_name)).child(note(k, &format!("Current role · {:?}", m.role)));
    if m.is_deactivated(app.now) {
        if m.role == Role::Guest {
            form = form.child(end_date(p, k));
        }
        return form.child(widgets::primary(k, "Reactivate", App::ask_access).key("access-save"));
    }
    form = form.child(roles(p, k));
    if p.access.role == Role::Guest {
        form = form.child(guest(app, p, k, m.role == Role::Guest));
    }
    if p.access.role != m.role || m.role == Role::Guest {
        form = form.child(widgets::primary(k, "Save access", App::ask_access).key("access-save"));
    }
    let name = m.display_name.clone();
    form = form.child(settings::divider(k)).child(
        widgets::secondary(k, "Deactivate", move |app: &mut App| {
            if let Some(p) = &mut app.workspace_settings {
                p.ask(
                    format!("Deactivate {name}?"),
                    "This ends workspace access immediately and revokes their open invites.",
                    "Deactivate",
                    "member-deactivate",
                    move |app| app.save_settings(Deactivate { member }),
                );
            }
        })
        .key("member-deactivate"),
    );
    if p.role == Role::Owner && m.role != Role::Owner {
        let name = m.display_name.clone();
        form = form.child(
            widgets::secondary(k, "Transfer ownership", move |app: &mut App| {
                if let Some(p) = &mut app.workspace_settings {
                    p.ask(
                        format!("Transfer ownership to {name}?"),
                        "You become an admin. You lose access to legal holds and the audit log.",
                        "Transfer ownership",
                        "member-transfer",
                        move |app| app.save_settings(TransferOwnership { member }),
                    );
                }
            })
            .key("member-transfer"),
        );
    }
    form
}

/// Never offers a role above the caller.
fn roles(p: &Settings, k: &Kit) -> El {
    let options = ROLES
        .into_iter()
        .filter(|r| *r <= p.role)
        .map(|role| choice(k, format!("access-{role:?}"), &format!("{role:?}"), p.access.role == role, move |p| p.access.role = role));
    line().child(caption(k, "Role")).children(options)
}

/// The first day the guest cannot sign in.
fn end_date(p: &Settings, k: &Kit) -> El {
    field(k, &p.access.end, "Guest access ends at midnight UTC", "YYYY-MM-DD or no end date", |p| &mut p.access.end)
}

/// Existing guests keep all current channels unless an admin explicitly replaces them.
fn guest(app: &App, p: &Settings, k: &Kit, existing: bool) -> El {
    let a = &p.access;
    let mut form = stack().child(end_date(p, k));
    if existing {
        form = form.child(choice(k, "guest-replace", "Replace channel access", a.replace, |p| p.access.replace = !p.access.replace));
        if !a.replace {
            return form;
        }
    }
    let Some(home) = &app.home else { return form };
    let query = a.search.text.trim().to_lowercase();
    let channels = super::data::channels(home, p, &query).into_iter().filter(|c| !c.archived);
    let options = channels.map(|c| {
        let id = c.id;
        choice(k, format!("guest-channel-{id}"), &format!("#{}", c.name), a.channels.contains(&id), move |p| {
            let list = &mut p.access.channels;
            if list.contains(&id) {
                list.retain(|i| *i != id);
            } else {
                list.push(id);
            }
        })
    });
    form.child(field(k, &a.search, "Guest channels", "Filter your channels", |p| &mut p.access.search))
        .child(line().children(options))
        .children(super::data::browse(p, k))
        .child(note(k, &format!("{} channels selected", a.channels.len())))
}

/// Open invites never include the original bearer code.
pub(super) fn invites(app: &App, home: &Home, p: &Settings, k: &Kit) -> El {
    if p.editor == Some(Editor::Invite) {
        return invite_form(app, p, k);
    }
    let mut body = stack();
    if home.store.can_invite_members() {
        body = body.child(
            widgets::primary(k, "Invite people", |app: &mut App, tx: &mut Tx| {
                if let Some(p) = &mut app.workspace_settings {
                    p.access = Default::default();
                    p.edit(Editor::Invite, "invite-new", tx);
                }
            })
            .key("invite-new"),
        );
    }
    if p.invites.is_empty() {
        if !p.busy && p.error.is_none() {
            body = body.child(
                widgets::empty(
                    k,
                    &crate::icons::USER_PLUS,
                    "No open invites",
                    "New invitations appear here until they expire or reach their limit.",
                    None,
                )
                .h(210.0),
            );
        }
        return body;
    }
    let rows = p.invites.iter().map(|i| {
        let invite = i.id;
        let name = i.email.clone().unwrap_or_else(|| format!("Invite link · {}", &invite.to_string()[28..]));
        let uses = match i.max_uses {
            Some(1) => "Single use".to_owned(),
            Some(n) => format!("{} of {n} uses", i.uses),
            None => format!("{} uses", i.uses),
        };
        let mut item = row().key(format!("invite-{invite}")).w_full().padding(12.0).center_y().gap(10.0).child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(4.0)
                .child(caption(k, &name))
                .child(note(k, &format!("{:?} · {uses} · Expires {}", i.role, time::date_long(i.expires_at, &app.zone)))),
        );
        if i.role <= p.role {
            item = item.child(
                widgets::secondary(k, "Revoke", move |app: &mut App| {
                    if let Some(p) = &mut app.workspace_settings {
                        p.ask(
                            format!("Revoke the invite for {name}?"),
                            "This invite stops working immediately.",
                            "Revoke",
                            format!("invite-revoke-{invite}"),
                            move |app| app.save_settings(RevokeInvite { invite }),
                        );
                    }
                })
                .label(format!("Revoke invite for {}", i.email.as_deref().unwrap_or("this link")))
                .key(format!("invite-revoke-{invite}")),
            );
        }
        item
    });
    body = body.child(settings::card_list(k, rows));
    if p.next_invite.is_some() {
        body = body.child(widgets::secondary(k, "More invites", App::load_invites).key("invites-more"));
    }
    body
}

/// Only an email invitation can carry channel assignments or a guest end date.
fn invite_form(app: &App, p: &Settings, k: &Kit) -> El {
    let a = &p.access;
    let mut form = stack()
        .child(line().child(choice(k, "invite-email", "Email", !a.link, |p| p.access.link = false)).child(choice(
            k,
            "invite-link",
            "Link",
            a.link,
            |p| p.access.link = true,
        )))
        .child(roles(p, k));
    if a.link {
        form = form.child(field(k, &a.limit, "Maximum uses", "Leave blank for unlimited uses", |p| &mut p.access.limit));
        if a.role == Role::Guest {
            form = form.child(note(k, "A guest link grants no channels. Use email to choose channels and an access end date."));
        }
    } else {
        form = form.child(field(k, &a.email, "Email addresses", "alex@example.com, sam@example.com", |p| &mut p.access.email));
        if a.role == Role::Guest {
            form = form.child(guest(app, p, k, false));
        }
    }
    form.child(field(k, &a.days, "Invite expiry in UTC", "YYYY-MM-DD or 1 to 365 days", |p| &mut p.access.days))
        .child(note(k, "Enter an end date or 1 to 365 days. The invite expires at the time you send it on that date."))
        .child(widgets::primary(k, if a.link { "Create link" } else { "Send invites" }, App::ask_invites).key("invite-submit"))
}
