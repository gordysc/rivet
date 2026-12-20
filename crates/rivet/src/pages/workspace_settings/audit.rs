//! Human-readable audit history. Show the action code for new actions and omit the raw details.

use rune::{El, col};
use rune_kit::Kit;

use super::{caption, field, line, note, stack};
use crate::app::{App, Home};
use crate::ui::{settings, time, widgets};
use crate::workspace_settings::Settings;

/// Filters the pages already received. Older pages use the same filters as soon as they arrive.
pub(super) fn view(app: &App, home: &Home, p: &Settings, k: &Kit) -> El {
    let f = &p.filters;
    let who = f.who.text.trim().to_lowercase();
    let what = f.what.text.trim().to_lowercase();
    let when = f.when.text.trim();
    let mut form = stack()
        .child(
            line()
                .child(field(k, &f.who, "Who", "Name", |p| &mut p.filters.who).w(140.0).grow(1.0))
                .child(field(k, &f.what, "What", "Action", |p| &mut p.filters.what).w(140.0).grow(1.0))
                .child(field(k, &f.when, "When", "YYYY-MM-DD", |p| &mut p.filters.when).w(140.0).grow(1.0)),
        )
        .child(settings::setting_row(
            k,
            "Filter loaded entries",
            "The CSV file includes the full audit log.",
            widgets::secondary(k, "Export CSV", App::export_audit).key("audit-export"),
        ));
    let mut rows = Vec::new();
    for entry in &p.entries {
        let actor = home.member_name(entry.actor);
        let action = sentence(&entry.action);
        let local = app.zone.to_datetime(entry.created_at);
        if !actor.to_lowercase().contains(&who)
            || (!action.to_lowercase().contains(&what) && !entry.action.to_lowercase().contains(&what))
            || !local.date().to_string().starts_with(when)
        {
            continue;
        }
        let date = time::date_long(entry.created_at, &app.zone);
        let clock = time::clock(entry.created_at, &app.zone);
        let target = entry
            .target_id
            .and_then(|id| match entry.target_kind.as_str() {
                "member" => home.store.member(rivet_core::MemberId(id)).map(|m| m.display_name.clone()),
                "channel" => home.store.channel(rivet_core::ChannelId(id)).map(|e| format!("#{}", e.channel.name)),
                _ => None,
            })
            .map(|name| format!(" · {name}"))
            .unwrap_or_default();
        rows.push(
            col()
                .key(format!("audit-{}", entry.id))
                .w_full()
                .gap(4.0)
                .padding(12.0)
                .child(caption(k, &format!("{actor} {action}.")))
                .child(note(k, &format!("{date} · {clock}{target}"))),
        );
    }
    if rows.is_empty() && !p.busy && p.error.is_none() {
        form = form.child(note(k, "No matching entries on these pages.").key("audit-empty"));
    } else if !rows.is_empty() {
        form = form.child(settings::card_list(k, rows));
    }
    if p.next_audit.is_some() {
        form = form.child(widgets::secondary(k, "Load older entries", App::load_audit).key("audit-more"));
    }
    form
}

/// Describes each action the server records, keeping the code for actions from newer servers.
fn sentence(action: &str) -> &str {
    match action {
        "member.role_changed" => "changed a member’s role",
        "member.deactivated" => "deactivated a member",
        "member.reactivated" => "reactivated a member",
        "member.joined" => "joined the workspace",
        "member.left" => "left the workspace",
        "member.profile_updated" => "updated a profile",
        "guest.access_updated" => "changed guest access",
        "workspace.ownership_transferred" => "transferred workspace ownership",
        "workspace.settings_updated" => "changed workspace settings",
        "invite.created" => "created an invite",
        "invite.revoked" => "revoked an invite",
        "invites.revoked" => "revoked open invites",
        "legal_hold.created" => "created a legal hold",
        "legal_hold.updated" => "edited a legal hold",
        "legal_hold.released" => "released a legal hold",
        "channel.retention_updated" => "changed channel retention",
        "sso.provider_configured" => "configured single sign-on",
        "sso.provider_updated" => "changed single sign-on",
        "sso.provider_deleted" => "removed single sign-on",
        "scim.token_created" => "created a SCIM token",
        "scim.token_revoked" => "revoked a SCIM token",
        "app.enabled" => "enabled an app",
        "app.disabled" => "disabled an app",
        "app.created" => "created an app",
        "app.updated" => "updated an app",
        "app.token_created" => "created an app token",
        "app.token_revoked" => "revoked an app token",
        "app.webhook_created" => "created a webhook",
        "app.webhook_rotated" => "rotated a webhook",
        "app.webhook_revoked" => "revoked a webhook",
        "app.events_configured" => "configured app events",
        "app.events_secret_rotated" => "rotated the app event signing secret",
        "app.events_tested" => "tested app event delivery",
        "app.events_paused" => "paused app event delivery",
        "app.events_resumed" => "resumed app event delivery",
        "app.events_removed" => "removed an app event subscription",
        "app.events_auto_paused" => "automatically paused app event delivery",
        "app.events_ended" => "ended app event delivery",
        "import.uploaded" => "uploaded an import archive",
        "import.checked" => "checked an import archive",
        "import.started" => "started an import",
        "import.stopped" => "stopped an import",
        "import.continued" => "resumed an import",
        "import.deleted" => "deleted an import archive",
        "export.started" => "started an export",
        "export.cancelled" => "cancelled an export",
        "export.deleted" => "deleted an export",
        "export.downloaded" => "downloaded an export",
        "group.created" => "created a group",
        "group.disabled" => "disabled a group",
        "group.enabled" => "enabled a group",
        "group.updated" => "updated a group",
        "group.members_updated" => "changed group membership",
        "emoji.added" => "added a custom emoji",
        "emoji.removed" => "removed a custom emoji",
        "emoji.renamed" => "renamed a custom emoji",
        _ => action,
    }
}
