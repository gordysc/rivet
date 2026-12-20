//! People, guest access and invitations. Member rows come from the live boot store.

use jiff::{SignedDuration, Timestamp};
use rivet_core::admin;
use rivet_core::member::Update;
use rivet_core::workspace::{CreateInvite, Role};
use rivet_core::{ChannelId, MemberId};
use rune::{TextEdit, Tx};
use uuid::Uuid;

use super::{Editor, Reveal, words};
use crate::actions::ReadTarget;
use crate::actions::data::dispatch_request;
use crate::app::App;
use crate::link::InviteLink;

/// Local filters for the complete member list.
#[derive(Default)]
pub(crate) struct People {
    /// Search both names.
    pub search: TextEdit,
    /// Limit results to one role.
    pub role: Option<Role>,
    /// True selects deactivated or expired accounts.
    pub inactive: Option<bool>,
    /// Number of extra batches the reader requested.
    pub more: usize,
}

/// The same guest fields work for existing members and new email invitations.
pub(crate) struct Access {
    /// Proposed role.
    pub role: Role,
    /// Selected channel IDs, independent of store order.
    pub channels: Vec<ChannelId>,
    /// False preserves all current memberships.
    pub replace: bool,
    /// Filter for the channel list.
    pub search: TextEdit,
    /// First day without guest access, in UTC.
    pub end: TextEdit,
    /// One or more recipient addresses.
    pub email: TextEdit,
    /// Create a reusable invite instead of individual emails.
    pub link: bool,
    /// Maximum uses of a link. Blank means no cap.
    pub limit: TextEdit,
    /// A UTC expiry date or a number of days from now.
    pub days: TextEdit,
}

impl Default for Access {
    fn default() -> Self {
        Self {
            role: Role::Member,
            channels: Vec::new(),
            replace: false,
            search: TextEdit::default(),
            end: TextEdit::default(),
            email: TextEdit::default(),
            link: false,
            limit: TextEdit::new("1"),
            days: TextEdit::new("7"),
        }
    }
}

/// Interprets an optional date at midnight UTC.
///
/// # Errors
/// Returns a short instruction if the date is invalid or has passed.
pub(super) fn expiry(edit: &TextEdit, now: Timestamp) -> Result<Option<Timestamp>, String> {
    if edit.text.trim().is_empty() {
        return Ok(None);
    }
    let at = format!("{}T00:00:00Z", edit.text.trim()).parse::<Timestamp>().ok().filter(|at| *at > now);
    at.map(Some).ok_or_else(|| "Enter a future date in YYYY-MM-DD format.".into())
}

impl App {
    /// Starts from the person's latest role and date. The server does not list guest memberships.
    pub(crate) fn manage_member(&mut self, id: MemberId, tx: &mut Tx) {
        let (Some(home), Some(p)) = (&self.home, &mut self.workspace_settings) else { return };
        let Some(m) = home.store.member(id) else { return };
        if m.bot || m.role > p.role || id == home.store.me().id {
            return;
        }
        let end = m.guest_expires_at.filter(|t| *t > self.now).map(|t| t.strftime("%F").to_string()).unwrap_or_default();
        p.access = Access { role: m.role, end: TextEdit::new(&end), ..Default::default() };
        p.edit(Editor::Member(id), format!("manage-{id}"), tx);
    }

    /// Prepares the appropriate role, guest or reactivation request.
    pub(crate) fn ask_access(&mut self) {
        let (Some(home), Some(p)) = (&self.home, &mut self.workspace_settings) else { return };
        let Some(Editor::Member(member)) = p.editor else { return };
        let Some(m) = home.store.member(member) else { return };
        let a = &p.access;
        let role = a.role;
        let mut guest_expires_at = None;
        let mut channels = Vec::new();
        if role == Role::Guest {
            match expiry(&a.end, self.now) {
                Ok(end) => guest_expires_at = end,
                Err(error) => {
                    p.error = Some(error);
                    return;
                }
            }
            channels = a.channels.clone();
        }
        let name = &m.display_name;
        if m.is_deactivated(self.now) {
            p.ask(format!("Reactivate {name}?"), "This restores access to the workspace.", "Reactivate", "access-save", move |app| {
                app.save_data(admin::Reactivate { member, guest_expires_at })
            });
        } else if m.role == Role::Guest && role == Role::Guest {
            let channels = a.replace.then_some(channels);
            let expires_at = if m.guest_expires_at.map(|t| t.strftime("%F").to_string()).unwrap_or_default() == a.end.text {
                Update::Keep
            } else {
                guest_expires_at.map_or(Update::Clear, Update::Set)
            };
            let detail = if a.replace {
                "The selected channels replace all current channels you can manage. Other private channels stay unchanged."
            } else {
                "Only the guest end date changes."
            };
            p.ask(format!("Update access for {name}?"), detail, "Update access", "access-save", move |app| {
                app.save_data(admin::SetGuestAccess { member, channels, expires_at })
            });
        } else {
            let detail = if role == Role::Guest {
                "They lose access to all other channels except direct messages."
            } else {
                "Their permissions change immediately. Some open invites may stop working."
            };
            p.ask(format!("Change the role for {name} to {role:?}?"), detail, "Change role", "access-save", move |app| {
                app.save_data(admin::SetRole { member, role, channels, guest_expires_at })
            });
        }
    }

    /// Appends open invites in server order.
    pub(crate) fn load_invites(&mut self) {
        let after = self.workspace_settings.as_ref().and_then(|p| p.next_invite);
        self.data_call(admin::ListInvites { after, include_inactive: false }, |app, list| {
            if let Some(p) = &mut app.workspace_settings {
                p.invites.extend(list.invites);
                p.next_invite = list.next;
            }
        });
    }

    /// Validates the lifetime and link limit before asking for confirmation.
    pub(crate) fn ask_invites(&mut self) {
        let Some(p) = &mut self.workspace_settings else { return };
        let a = &p.access;
        let role = a.role;
        // Invites last whole 24-hour periods. UTC dates avoid daylight-saving transitions.
        let raw = a.days.text.trim();
        let days = raw.parse::<u16>().ok().or_else(|| {
            let end = raw.parse::<jiff::civil::Date>().ok()?;
            let today = jiff::tz::TimeZone::UTC.to_datetime(self.now).date();
            u16::try_from(end.duration_since(today).as_secs() / 86_400).ok()
        });
        let Some(expires_in_days) = days.filter(|d| (1..=365).contains(d)) else {
            p.error = Some("Enter 1 to 365 days or a date in that range.".into());
            return;
        };
        let end = self.now.saturating_add(SignedDuration::from_hours(i64::from(expires_in_days) * 24)).unwrap_or(Timestamp::MAX);
        let role_name = format!("{role:?}").to_lowercase();
        let detail = format!("Role · {role_name}. The invite expires on {} UTC.", end.strftime("%F %R"));
        if a.link {
            let max_uses = if a.limit.text.trim().is_empty() {
                None
            } else if let Ok(n @ 1..) = a.limit.text.trim().parse::<i32>() {
                Some(n)
            } else {
                p.error = Some("Enter at least one use or leave the limit blank.".into());
                return;
            };
            let req = CreateInvite { role, max_uses, expires_in_days };
            p.ask(
                "Create an invite link?".into(),
                format!("Anyone with this link can join. {detail}"),
                "Create link",
                "invite-submit",
                move |app| app.create_link(req),
            );
        } else {
            let mut emails = words(&a.email);
            emails.sort_by_key(|s| s.to_lowercase());
            emails.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
            if emails.is_empty() || emails.iter().any(|e| !e.contains('@')) {
                p.error = Some("Enter each email address. Separate addresses with commas.".into());
                return;
            }
            let mut req = admin::SendInvite { email: String::new(), role, expires_in_days, channels: Vec::new(), guest_expires_at: None };
            if role == Role::Guest {
                req.channels = a.channels.clone();
                match expiry(&a.end, self.now) {
                    Ok(end) => req.guest_expires_at = end,
                    Err(error) => {
                        p.error = Some(error);
                        return;
                    }
                }
            }
            let names = emails.join(", ");
            p.ask(
                if emails.len() == 1 { "Send this invite?".into() } else { format!("Invite {} people?", emails.len()) },
                format!("{names}\n{detail}"),
                "Send invites",
                "invite-submit",
                move |app| {
                    if let Some(id) = app.begin_settings() {
                        app.send_emails(id, req, emails)
                    }
                },
            );
        }
    }

    /// Wraps the invite code in a link the join form accepts.
    fn create_link(&mut self, request: CreateInvite) {
        let Some((server, _)) = self.cache_identity() else {
            self.toast_error("Cannot find the server address. Sign in again.");
            return;
        };
        self.settings_call(request, move |app, invite| {
            let invite = InviteLink { server, code: invite.code };
            let link = invite.to_secret();
            // A long deployment path can exceed the desktop link limit. The code still works.
            let (label, value) =
                if link.expose().len() > crate::link::MAX_RIVET_LINK_LEN { ("Invite code", invite.code) } else { ("Invite link", link) };
            app.settings_saved(Some(Reveal { label, value: Some(value), focus: "invite-new" }));
        });
    }

    /// Sends one request at a time. On failure only unsent addresses remain for retry.
    fn send_emails(&mut self, id: Uuid, mut request: admin::SendInvite, mut emails: Vec<String>) {
        let Some(email) = emails.pop() else {
            self.settings_saved(None);
            return;
        };
        request.email = email;
        dispatch_request(self, request.clone(), ReadTarget::Window, move |app, result| {
            let Some(p) = app.current_settings(id) else { return };
            if let Err(error) = result {
                emails.push(request.email);
                p.busy = false;
                p.access.email = TextEdit::new(emails.join(", "));
                p.error = Some(format!("{} Only unsent addresses remain.", error.message));
            } else {
                app.send_emails(id, request, emails);
            }
        });
    }
}
