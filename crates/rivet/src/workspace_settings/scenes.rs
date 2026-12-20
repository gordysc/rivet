//! Offline examples of the settings page. The credential preview contains only a mask.

use jiff::SignedDuration;
use rivet_core::admin::{AuditEntry, InviteInfo};
use rivet_core::compliance::{HoldTarget, LegalHold};
use rivet_core::scim::ScimTokenInfo;
use rivet_core::sso::{GetProviderOutput, SsoProvider};
use rivet_core::workspace::Role;
use rivet_core::{AuditLogId, Event, EventSeq, InviteId, LegalHoldId, ScimTokenId, SsoProviderId};
use rune::TextEdit;
use uuid::Uuid;

use super::{Provider, Reveal, Section, Settings};
use crate::app::App;

/// Selects an example by the suffix of its registered scene name.
pub(crate) fn show(app: &mut App, scene: &str) {
    let (Some(home), Some(account)) = (&mut app.home, &app.account) else { return };
    if scene == "admin" {
        let mut member = home.store.me().clone();
        member.role = Role::Admin;
        home.store.apply(EventSeq(1001), Event::MemberUpdated { member });
    }
    let ws = home.store.workspace();
    let me = home.store.me().id;
    let now = app.now;
    let mut p = Settings::new(home, Some("workspace".into()));
    let callback_url = Some("https://chat.northwind.example/auth/sso/callback".into());
    let domains = vec!["northwind.example".into()];
    p.general.domains = TextEdit::new("northwind.example");
    if scene != "admin" {
        p.provider = Some(Provider::new(GetProviderOutput {
            provider: Some(SsoProvider {
                id: SsoProviderId(Uuid::from_u128(5)),
                org_id: ws.org_id,
                org_slug: "northwind".into(),
                issuer_url: "https://id.northwind.example".into(),
                client_id: "northwind-desktop".into(),
                has_client_secret: true,
                domains: domains.clone(),
                auto_provision: true,
                default_workspace_id: Some(ws.id),
                required: false,
                callback_url: callback_url.clone(),
                created_at: now,
                updated_at: now,
            }),
            verified_domains: domains,
            callback_url,
        }));
    }
    p.section = match scene {
        "members" | "large" => Section::Members,
        "invites" | "empty" | "loading" | "error" => Section::Invites,
        "sign-in" | "secret" => Section::SignIn,
        "data" | "retention" | "admin" => Section::Data,
        "audit" => Section::Audit,
        _ => Section::General,
    };
    match scene {
        "large" => {
            app.preferences.text_size = 150;
            app.preferences.density = crate::preferences::Density::Compact;
        }
        "loading" => p.busy = true,
        "error" => p.error = Some("Cannot load invites. Check your connection and try again.".into()),
        "invites" => {
            for (n, email, role) in
                [(1, Some("alex@northwind.example"), Role::Member), (2, None, Role::Member), (3, Some("kai@studio.example"), Role::Guest)]
            {
                p.invites.push(InviteInfo {
                    id: InviteId(Uuid::from_u128(n)),
                    created_by: me,
                    role,
                    email: email.map(str::to_owned),
                    uses: 0,
                    max_uses: Some(if email.is_some() { 1 } else { 12 }),
                    guest_channels: Vec::new(),
                    guest_expires_at: None,
                    expires_at: now.checked_add(SignedDuration::from_hours(168)).unwrap_or(now),
                    revoked_at: None,
                    created_at: now,
                });
            }
        }
        "sign-in" | "secret" => {
            p.tokens.push(ScimTokenInfo {
                id: ScimTokenId(Uuid::from_u128(7)),
                org_id: ws.org_id,
                name: "People directory".into(),
                created_by: account.id,
                created_at: now,
                expires_at: None,
                last_used_at: None,
                revoked_at: None,
            });
            if scene == "secret" {
                p.reveal = Some(Reveal { label: "SCIM token", value: None, focus: "token-new" });
            }
        }
        "audit" => {
            for (index, action) in [
                "workspace.settings_updated",
                "member.role_changed",
                "invite.created",
                "channel.retention_updated",
                "legal_hold.created",
                "unknown",
            ]
            .into_iter()
            .enumerate()
            {
                p.entries.push(AuditEntry {
                    id: AuditLogId(Uuid::from_u128(index as u128 + 1)),
                    actor: me,
                    action: action.into(),
                    target_kind: "workspace".into(),
                    target_id: Some(ws.id.0),
                    details: serde_json::Value::Null,
                    created_at: now.checked_sub(SignedDuration::from_mins(index as i64 * 17)).unwrap_or(now),
                });
            }
        }
        "retention" | "data" => {
            p.data.days = TextEdit::new("90");
            if let Some(channel) = home.store.channels().find(|e| e.channel.name == "launch-mk2") {
                p.holds.push(LegalHold {
                    id: LegalHoldId(Uuid::from_u128(6)),
                    name: "Launch review".into(),
                    reason: "Preserve the design decisions for the review.".into(),
                    target: HoldTarget::Channel(channel.channel.id),
                    created_by: me,
                    created_at: now,
                    updated_at: now,
                    released_at: None,
                    released_by: None,
                });
            }
        }
        _ => {}
    }
    app.workspace_settings = Some(p);
    if scene == "retention" {
        app.ask_retention();
    }
}
