//! Organisation access, OpenID Connect, SCIM tokens and workspace icon uploads.

use rivet_client::upload::UploadSource;
use rivet_core::account::Secret;
use rivet_core::file::FileKind;
use rivet_core::member::Update;
use rivet_core::{ErrorCode, WorkspaceId, scim, sso};
use rune::{FileDialogOptions, TextEdit, Tx};
use uuid::Uuid;

use super::{Reveal, Section, access::expiry, words};
use crate::app::App;

/// A public provider record and its unsaved replacement.
pub(crate) struct Provider {
    /// The server never includes the credential here.
    pub source: sso::GetProviderOutput,
    /// OpenID Connect discovery issuer.
    pub issuer: TextEdit,
    /// Public client identifier.
    pub client: TextEdit,
    /// A replacement stays here until the save succeeds or the editor closes.
    pub secret: Update<Secret>,
    /// Verified domains selected for this organisation.
    pub domains: TextEdit,
    /// Create accounts on first sign-in.
    pub provision: bool,
    /// Automatically join this workspace, if any.
    pub default: Option<WorkspaceId>,
    /// Require single sign-on for non-owners.
    pub required: bool,
}

impl Provider {
    /// Prefills only values safe to read back.
    pub(super) fn new(source: sso::GetProviderOutput) -> Self {
        let value = source.provider.as_ref();
        Self {
            issuer: TextEdit::new(value.map_or("", |p| &p.issuer_url)),
            client: TextEdit::new(value.map_or("", |p| &p.client_id)),
            domains: TextEdit::new(value.map_or_else(String::new, |p| p.domains.join(", "))),
            secret: Update::Keep,
            provision: value.is_some_and(|p| p.auto_provision),
            required: value.is_some_and(|p| p.required),
            default: value.and_then(|p| p.default_workspace_id),
            source,
        }
    }

    /// Discards any unsubmitted secret and other edits.
    pub(super) fn reset(self) -> Self {
        Self::new(self.source)
    }

    /// Reports only the presence of a draft.
    pub(super) fn has_draft_secret(&self) -> bool {
        matches!(self.secret, Update::Set(_))
    }
}

impl App {
    /// Organisation roles are independent of workspace roles. Reveal the section only on success.
    pub(crate) fn probe_provider(&mut self) {
        let (Some(home), Some(page)) = (&self.home, &mut self.workspace_settings) else { return };
        page.visit = Uuid::new_v4();
        let visit = page.visit;
        page.probe_failed = false;
        let org_id = home.store.workspace().org_id;
        self.backend.call(sso::GetProvider { org_id }, move |app, answer| {
            let Some(p) = app.workspace_settings.as_mut().filter(|p| p.visit == visit) else { return };
            match answer {
                Ok(source) => p.provider = Some(Provider::new(source)),
                Err(err) => p.probe_failed = err.code != ErrorCode::Forbidden,
            }
        });
    }

    /// Reads a credential directly into a secret without putting it in a text field or undo history.
    pub(crate) fn paste_client_secret(&mut self, tx: &mut Tx) {
        // Keep the secret choices disabled until the clipboard answers or the editor closes.
        let Some(id) = self.begin_settings() else { return };
        tx.read_clipboard(move |app: &mut App, content, _| {
            let Some(p) = app.current_settings(id) else { return };
            p.busy = false;
            if content.text().trim().is_empty() {
                p.error = Some("Copy the client secret first.".into());
            } else if let Some(provider) = &mut p.provider {
                provider.secret = Update::Set(Secret::new(content.text().trim()));
                p.error = None;
            }
        });
    }

    /// Warns about lockout before sending the provider settings.
    pub(crate) fn ask_provider(&mut self) {
        let (Some(home), Some(p)) = (&self.home, &mut self.workspace_settings) else { return };
        let Some(provider) = &p.provider else { return };
        let org_id = home.store.workspace().org_id;
        let issuer = provider.issuer.text.trim();
        if provider.source.provider.as_ref().is_some_and(|old| old.has_client_secret && old.issuer_url != issuer)
            && provider.secret.is_keep()
        {
            p.error = Some("Paste a new secret or remove the old one before you change the issuer.".into());
            return;
        }
        let detail = if provider.required {
            "Warning! Password sign-in stops for non-owners. A provider error can lock people out. Test sign-in first. Keep an owner password available."
        } else {
            "Warning! An incorrect provider can lock people out of single sign-on across the organisation. Check the redirect address first."
        };
        p.ask(format!("Use {issuer} for sign-in?"), detail, "Save provider", "provider-save", move |app| {
            let Some(form) = app.workspace_settings.as_ref().and_then(|p| p.provider.as_ref()) else { return };
            let req = sso::SetProvider {
                org_id,
                issuer_url: form.issuer.text.trim().into(),
                client_id: form.client.text.trim().into(),
                // The request owns a copy so a rejected form can retry the same choice.
                client_secret: form.secret.clone(),
                domains: words(&form.domains),
                auto_provision: form.provision,
                default_workspace_id: form.default,
                required: form.required,
            };
            app.settings_call(req, |app, value| app.provider_saved(Some(value)));
        });
    }

    /// Removes the provider after confirmation.
    pub(crate) fn delete_provider(&mut self, org_id: rivet_core::OrgId) {
        self.settings_call(sso::DeleteProvider { org_id }, |app, _| app.provider_saved(None));
    }

    /// Replaces cached public metadata and discards the secret draft.
    fn provider_saved(&mut self, value: Option<sso::SsoProvider>) {
        if let Some(form) = self.workspace_settings.as_mut().and_then(|p| p.provider.as_mut()) {
            form.source.provider = value;
        }
        self.settings_saved(None);
    }

    /// Reads token metadata without any bearer values.
    pub(crate) fn load_tokens(&mut self) {
        let Some(home) = &self.home else { return };
        let org_id = home.store.workspace().org_id;
        let Some(id) = self.begin_settings() else { return };
        self.backend.call(scim::ListTokens { org_id, include_revoked: false }, move |app, answer| {
            let Some(p) = app.current_settings(id) else { return };
            p.busy = false;
            match answer {
                Ok(out) => p.tokens = out.tokens,
                Err(e) if e.code == ErrorCode::Forbidden => {
                    p.provider = None;
                    app.select_settings(Section::General);
                }
                Err(e) => p.error = Some(e.message),
            }
        });
    }

    /// Names the integration and describes the authority of a new bearer token.
    pub(crate) fn ask_token(&mut self) {
        let (Some(home), Some(p)) = (&self.home, &mut self.workspace_settings) else { return };
        let name = match scim::check_token_name(&p.token_name.text) {
            Ok(n) => n,
            Err(e) => {
                p.error = Some(e.message);
                return;
            }
        };
        let expires_at = match expiry(&p.token_end, self.now) {
            Ok(date) => date,
            Err(e) => {
                p.error = Some(e);
                return;
            }
        };
        let org_id = home.store.workspace().org_id;
        p.ask(
            format!("Create a SCIM token for {name}?"),
            "Anyone with the token can change accounts in this organisation.",
            "Create token",
            "token-submit",
            move |app| {
                app.settings_call(scim::CreateToken { org_id, name, expires_at }, |app, out| {
                    app.settings_saved(Some(Reveal { label: "SCIM token", value: Some(out.token), focus: "token-new" }));
                });
            },
        );
    }

    /// Uses the platform picker and checks file size off the UI thread.
    pub(crate) fn choose_icon(&mut self, tx: &mut Tx) {
        let Some(id) = self.begin_settings() else { return };
        let opts = FileDialogOptions {
            title: "Choose workspace icon".into(),
            filters: vec![("Images".into(), vec!["png".into(), "jpg".into(), "jpeg".into(), "webp".into()])],
            ..Default::default()
        };
        tx.open_file(opts, move |app: &mut App, result, _| {
            let Some(p) = app.current_settings(id) else { return };
            match result {
                Ok(Some(path)) => app.backend.background(
                    move || {
                        let size = path.metadata().ok()?.len();
                        let name = path.file_name()?.to_string_lossy().into_owned();
                        Some((name, size, UploadSource::Path(path)))
                    },
                    move |app, file| app.upload_icon(id, file),
                ),
                Ok(None) => p.busy = false,
                Err(_) => {
                    p.busy = false;
                    p.error = Some("Cannot open the file dialog. Try again.".into());
                }
            }
        });
    }

    /// Stages the fresh upload until the reader confirms the workspace changes.
    fn upload_icon(&mut self, id: Uuid, file: Option<(String, u64, UploadSource)>) {
        let Some(p) = self.current_settings(id) else { return };
        let Some((name, size, source)) = file else {
            p.busy = false;
            p.error = Some("Cannot read this image. Choose another file.".into());
            return;
        };
        let Some(home) = &mut self.home else { return };
        self.backend.upload(
            home.attach.next_id(),
            name,
            size,
            source,
            |_, _| {},
            move |app, result| {
                let Some(p) = app.current_settings(id) else { return };
                p.busy = false;
                match result {
                    Ok(file) if file.kind == FileKind::Image => {
                        p.general.icon = Update::Set(file.id);
                        p.general.image = Some(file.name);
                    }
                    _ => p.error = Some("Cannot use this image. Choose another image file.".into()),
                }
            },
        );
    }
}
