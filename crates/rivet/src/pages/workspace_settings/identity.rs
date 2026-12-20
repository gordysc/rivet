//! Organisation sign-in configuration and SCIM provisioning.

use rivet_core::member::Update;
use rivet_core::scim::{RevokeToken, SCIM_BASE_PATH};
use rune::{El, TextEdit, Tx};
use rune_kit::Kit;

use super::{caption, choice, field, line, note, stack};
use crate::app::{App, Home};
use crate::ui::{settings, time, widgets};
use crate::workspace_settings::{Editor, Provider, Settings};

/// Shows a public integration address with an accessible copy button.
fn address(k: &Kit, label: &'static str, url: &str) -> El {
    let value = url.to_owned();
    rune::row()
        .key(format!("settings-{label}"))
        .w_full()
        .center_y()
        .gap(10.0)
        .child(
            rune::col()
                .min_w(0.0)
                .grow(1.0)
                .gap(4.0)
                .child(caption(k, label))
                .child(rune::text(url.to_owned()).font(k.ty.text_small).color(k.c.text_muted).wrap_anywhere()),
        )
        .child(
            widgets::secondary(k, "Copy", move |app: &mut App, tx: &mut Tx| {
                tx.copy(&value);
                app.toast("Address copied.");
            })
            .key(format!("copy-{label}"))
            .label(format!("Copy {label}")),
        )
}

/// Lists only token metadata. A newly created secret appears in the blocking dialog.
pub(super) fn view(app: &App, home: &Home, p: &Settings, k: &Kit) -> El {
    let Some(provider) = &p.provider else { return stack() };
    if p.editor == Some(Editor::Provider) {
        return provider_form(app, home, provider, k);
    }
    if p.editor == Some(Editor::Token) {
        return stack()
            .child(caption(k, "New SCIM token"))
            .child(field(k, &p.token_name, "Token name", "Identity provider", |p| &mut p.token_name))
            .child(field(k, &p.token_end, "Token expires at midnight UTC", "YYYY-MM-DD or no end date", |p| &mut p.token_end))
            .child(widgets::primary(k, "Create token", App::ask_token).key("token-submit"));
    }
    let org_id = home.store.workspace().org_id;
    let mut body = stack().child(note(k, "These settings apply to every workspace in the organisation."));
    let configured = provider.source.provider.as_ref();
    let summary = configured.map_or_else(
        || "No provider".into(),
        |v| format!("{} · {}", v.issuer_url, if v.required { "Single sign-on required" } else { "Passwords allowed" }),
    );
    body = body.child(settings::setting_row(
        k,
        "OpenID Connect",
        &summary,
        widgets::secondary(k, if configured.is_some() { "Edit provider" } else { "Add provider" }, |app: &mut App, tx: &mut Tx| {
            if let Some(p) = &mut app.workspace_settings {
                p.edit(Editor::Provider, "provider-edit", tx);
            }
        })
        .key("provider-edit"),
    ));
    if let Some(url) = &provider.source.callback_url {
        body = body.child(address(k, "Redirect address", url));
    } else {
        body = body.child(note(k, "Ask the server operator to configure the public redirect address."));
    }
    let origin = app
        .backend
        .api()
        .map(|api| api.server().as_str())
        .or_else(|| app.saved.last_server.as_ref().map(url::Url::as_str))
        .unwrap_or("https://your-server");
    body = body
        .child(settings::divider(k))
        .child(address(k, "SCIM address", &format!("{}{SCIM_BASE_PATH}", origin.trim_end_matches('/'))))
        .child(
            widgets::primary(k, "New SCIM token", |app: &mut App, tx: &mut Tx| {
                if let Some(p) = &mut app.workspace_settings {
                    p.token_name = TextEdit::default();
                    p.token_end = TextEdit::default();
                    p.edit(Editor::Token, "token-new", tx);
                }
            })
            .key("token-new"),
        );
    if p.tokens.is_empty() && !p.busy && p.error.is_none() {
        return body.child(note(k, "No SCIM tokens yet."));
    }
    let rows = p.tokens.iter().map(|token| {
        let id = token.id;
        let name = token.name.clone();
        let expiry = token.expires_at.map_or_else(|| "No expiry".into(), |date| format!("Expires {}", time::date_long(date, &app.zone)));
        let detail = format!("Created {} · {expiry}", time::date_long(token.created_at, &app.zone));
        settings::setting_row(
            k,
            &token.name,
            &detail,
            widgets::secondary(k, "Revoke", move |app: &mut App| {
                if let Some(p) = &mut app.workspace_settings {
                    p.ask(
                        format!("Revoke “{name}”?"),
                        "The identity provider can no longer use this token to manage accounts.",
                        "Revoke",
                        format!("token-revoke-{id}"),
                        move |app| app.save_settings(RevokeToken { org_id, token: id }),
                    );
                }
            })
            .label(format!("Revoke {}", token.name))
            .key(format!("token-revoke-{id}")),
        )
        .padding(12.0)
        .key(format!("token-{id}"))
    });
    body.child(settings::card_list(k, rows))
}

/// Lets the admin replace or clear a secret without exposing the stored value.
fn provider_form(app: &App, home: &Home, v: &Provider, k: &Kit) -> El {
    let org_id = home.store.workspace().org_id;
    let hint = match v.secret {
        Update::Keep if v.source.provider.as_ref().is_some_and(|s| s.has_client_secret) => "Keep the current secret",
        Update::Keep => "No secret",
        Update::Set(_) => "New secret ready",
        Update::Clear => "Remove the current secret",
    };
    let secret = line()
        .child(widgets::secondary(k, "Paste secret", App::paste_client_secret).key("provider-paste"))
        .child(choice(k, "provider-clear", "Remove", matches!(v.secret, Update::Clear), |p| {
            if let Some(v) = &mut p.provider {
                v.secret = Update::Clear;
            }
        }))
        .child(choice(k, "provider-keep", "Keep", v.secret.is_keep(), |p| {
            if let Some(v) = &mut p.provider {
                v.secret = Update::Keep;
            }
        }));
    let mut defaults = line().child(choice(k, "default-none", "None", v.default.is_none(), |p| {
        if let Some(v) = &mut p.provider {
            v.default = None;
        }
    }));
    for entry in app.workspaces.iter().filter(|w| w.workspace.org_id == org_id) {
        let id = entry.workspace.id;
        defaults = defaults.child(choice(k, format!("default-{id}"), &entry.workspace.name, v.default == Some(id), move |p| {
            if let Some(v) = &mut p.provider {
                v.default = Some(id);
            }
        }));
    }
    let mut body = stack()
        .child(super::optional_field(k, &v.issuer, "Issuer URL", "https://id.example.com", |p| Some(&mut p.provider.as_mut()?.issuer)))
        .child(super::optional_field(k, &v.client, "Client ID", "Public identifier", |p| Some(&mut p.provider.as_mut()?.client)))
        .child(settings::setting_block(k, "Client secret", hint, secret))
        .child(super::optional_field(k, &v.domains, "Sign-in domains", "example.com", |p| Some(&mut p.provider.as_mut()?.domains)))
        .child(note(k, &format!("Verified domains · {}", v.source.verified_domains.join(", "))))
        .child(caption(k, "Default workspace"))
        .child(defaults)
        .child(choice(k, "provider-auto", "Create accounts at first sign-in", v.provision, |p| {
            if let Some(v) = &mut p.provider {
                v.provision = !v.provision;
            }
        }))
        .child(choice(k, "provider-password", "Allow password sign-in", !v.required, |p| {
            if let Some(v) = &mut p.provider {
                v.required = !v.required;
            }
        }))
        .child(note(k, "Warning! If you disable passwords, a provider error can lock people out. Test single sign-on first."))
        .child(widgets::primary(k, "Save provider", App::ask_provider).key("provider-save"));
    if let Some(provider) = &v.source.provider {
        let issuer = provider.issuer_url.clone();
        body = body.child(
            widgets::secondary(k, "Remove provider", move |app: &mut App| {
                if let Some(p) = &mut app.workspace_settings {
                    p.ask(
                        format!("Remove {issuer}?"),
                        "Warning! People without a password may lose access to every workspace in the organisation.",
                        "Remove provider",
                        "provider-remove",
                        move |app| app.delete_provider(org_id),
                    );
                }
            })
            .key("provider-remove"),
        );
    }
    body
}
