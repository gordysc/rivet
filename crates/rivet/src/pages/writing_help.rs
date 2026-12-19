//! The Writing help section of Preferences: who refines drafts, and what that provider needs.

use rivet_core::account::Secret;
use rune::{El, TextEdit, Tx, col, icon, row, text};
use rune_kit::{Kit, RadioGroup, RadioItem};

use crate::app::App;
use crate::icons;
use crate::preferences::Section;
use crate::providers::{self, Provider, Readiness};
use crate::ui::{settings, widgets};

/// What the Writing help section knows about the chosen provider.
#[derive(Debug, Default)]
pub struct WritingHelp {
    /// Whether the chosen provider can be used.
    pub readiness: Readiness,
    /// The field for an Anthropic API key. It's emptied as soon as the key is saved.
    pub key: TextEdit,
    /// A key is being checked, saved or removed.
    pub saving: bool,
    /// Why the key couldn't be saved or removed.
    pub error: Option<String>,
    /// Counts checks, so that a late answer to an old one is ignored.
    check: u64,
}

/// Draws the section: the choice of provider, its setup, and what a provider gets to see.
pub fn view(app: &App, k: &Kit) -> El {
    let chosen = app.preferences.refine_with;
    let off = RadioItem::new("Off", chosen.is_none())
        .key("refine-with-off")
        .description("No draft goes to an AI provider.")
        .on_select(|s: &mut App| s.refine_with(None));
    let choices = Provider::ALL
        .into_iter()
        .fold(RadioGroup::new().key("refine-with").label("Refine drafts with").hide_label().item(off), |group, provider| {
            group.item(
                RadioItem::new(provider.label(), chosen == Some(provider))
                    .key(format!("refine-with-{}", provider.slug()))
                    .description(provider.description())
                    .on_select(move |s: &mut App| s.refine_with(Some(provider))),
            )
        })
        .build(k);

    let mut body = col().w_full().padding(20.0).gap(16.0).child(settings::setting_block(
        k,
        "Refine drafts with",
        "Press the sparkles button in the message box to make a draft clear and concise. You can undo it, and nothing is sent to the channel until you send it.",
        choices,
    ));
    if let Some(provider) = chosen {
        body = body.child(settings::divider(k)).child(setup(app, k, provider)).child(settings::divider(k)).child(
            col()
                .key("refine-privacy")
                .w_full()
                .gap(2.0)
                .child(text("What leaves this computer").font(k.ty.ui_medium).color(k.c.text_base).wrap())
                .child(
                    text(format!(
                        "When you press Refine, {} gets the text of that draft under the terms of your account. Mentions, links and code in it stay here.",
                        provider.company()
                    ))
                    .font(k.ty.text_small)
                    .color(k.c.text_muted)
                    .wrap(),
                ),
        );
    }
    body
}

/// Draws what `provider` still needs, or that it's ready.
fn setup(app: &App, k: &Kit, provider: Provider) -> El {
    let writing = &app.writing;
    let title = if provider == Provider::Claude { "Anthropic API key" } else { "Command-line tool" };
    let mut body = col()
        .key(format!("refine-setup-{}", provider.slug()))
        .w_full()
        .gap(10.0)
        .child(text(title).font(k.ty.ui_medium).color(k.c.text_base).wrap())
        .child(status(k, provider, &writing.readiness));
    let claude_needs_key = provider == Provider::Claude && !matches!(writing.readiness, Readiness::Ready | Readiness::Checking);
    if claude_needs_key {
        // Return in the field and the button do the same thing.
        let save = if writing.saving {
            widgets::busy(k, "Checking…").key("refine-key-saving")
        } else {
            widgets::beside_field(k, "Save key", |s: &mut App| s.save_anthropic_key()).key("refine-key-save")
        };
        let field = widgets::password(k, &writing.key, "API key", |s| &mut s.writing.key, |s, _| s.save_anthropic_key());
        body = body.child(
            row().w_full().gap(8.0).flex_wrap().items_end().child(field.grow(1.0).min_w(k.text_size(200.0).min(280.0)).w(0.0)).child(save),
        );
    }
    if let Some(reason) = &writing.error {
        body = body.child(widgets::problem(k, reason));
    }

    let url = provider.setup_url();
    let mut actions = row().gap(8.0).flex_wrap().center_y();
    if provider == Provider::Claude {
        if writing.readiness == Readiness::Ready {
            actions = if writing.saving {
                actions.child(widgets::busy(k, "Removing…").key("refine-key-saving"))
            } else {
                actions.child(widgets::secondary(k, "Remove key", |s: &mut App| s.remove_anthropic_key()).key("refine-key-remove"))
            };
        } else {
            actions = actions.child(
                widgets::secondary(k, "Get a key from Anthropic", move |s: &mut App, tx: &mut Tx| open(s, url, tx)).key("refine-help"),
            );
        }
    } else {
        if writing.readiness != Readiness::Checking {
            actions = actions.child(widgets::secondary(k, "Check again", |s: &mut App| s.check_provider()).key("refine-check"));
        }
        if writing.readiness == Readiness::NotInstalled {
            actions =
                actions.child(widgets::quiet(k, "How to install it", move |s: &mut App, tx: &mut Tx| open(s, url, tx)).key("refine-help"));
        }
    }
    body.child(actions)
}

/// Draws one line that says whether `provider` can be used, and what to do when it can't.
fn status(k: &Kit, provider: Provider, readiness: &Readiness) -> El {
    let (glyph, color, words) = match (readiness, provider) {
        (Readiness::Unknown | Readiness::Checking, _) => return widgets::busy(k, "Checking…").key("refine-status"),
        (Readiness::Failed(reason), _) => return widgets::problem(k, reason).key("refine-status"),
        (Readiness::Ready, Provider::Claude) => (&icons::CHECK, k.c.text_accent, "Your key is saved in your system's keychain."),
        (Readiness::Ready, _) => (&icons::CHECK, k.c.text_accent, "Installed, and you're signed in."),
        (Readiness::Installed, _) => {
            (&icons::CHECK, k.c.text_accent, "Installed. If refining fails, run agy login in a terminal to sign in.")
        }
        (Readiness::NoKey, _) => (&icons::INFO, k.c.icon_muted, "Paste a key to start. Rivet keeps it in your system's keychain."),
        (Readiness::NotInstalled, Provider::Antigravity) => (
            &icons::INFO,
            k.c.icon_muted,
            "Rivet can't find the Antigravity CLI. Install it, run agy login in a terminal, then check again.",
        ),
        (Readiness::NotInstalled, _) => {
            (&icons::INFO, k.c.icon_muted, "Rivet can't find the Codex CLI. Install it, run codex login in a terminal, then check again.")
        }
        (Readiness::SignedOut, _) => {
            (&icons::INFO, k.c.icon_muted, "You're not signed in to Codex. Run codex login in a terminal, then check again.")
        }
    };
    row()
        .key("refine-status")
        .w_full()
        .gap(8.0)
        .items_start()
        .role("status")
        .child(icon(glyph, k.text_size(16.0)).color(color).a11y_hidden())
        .child(text(words).font(k.ty.ui).color(k.c.text_base).wrap().grow(1.0).min_w(0.0))
}

/// Opens a provider's own page in the browser.
fn open(app: &mut App, url: &str, tx: &mut Tx) {
    if tx.open_url(url).is_err() {
        app.toast_error("That page couldn't be opened.");
    }
}

/// Choosing and setting up the provider that refines drafts.
impl App {
    /// Chooses who refines drafts, or nobody, and saves immediately.
    pub fn refine_with(&mut self, provider: Option<Provider>) {
        if self.preferences.refine_with == provider {
            return;
        }
        self.preferences.refine_with = provider;
        self.save_preferences();
        self.writing.key = TextEdit::default();
        self.writing.error = None;
        self.check_provider();
    }

    /// Finds out in the background whether the chosen provider can be used.
    pub fn check_provider(&mut self) {
        self.writing.check += 1;
        let Some(provider) = self.preferences.refine_with else {
            self.writing.readiness = Readiness::Unknown;
            return;
        };
        self.writing.readiness = Readiness::Checking;
        let check = self.writing.check;
        self.backend.spawn(providers::check(provider), move |app, readiness| {
            // The person may have chosen another provider or saved a key in the meantime.
            if app.writing.check == check {
                app.writing.readiness = readiness;
            }
        });
    }

    /// Checks the typed API key with Anthropic and keeps it in the keychain when it works.
    pub fn save_anthropic_key(&mut self) {
        if self.writing.saving {
            return;
        }
        let key = self.writing.key.text.trim().to_owned();
        if key.is_empty() {
            self.writing.error = Some("Paste your Anthropic API key first.".to_owned());
            return;
        }
        self.writing.saving = true;
        self.writing.error = None;
        self.backend.spawn(providers::save_key(Secret::new(key)), Self::anthropic_key_saved);
    }

    /// Takes in whether the key was saved. The field keeps the key only when it wasn't.
    pub fn anthropic_key_saved(&mut self, answer: Result<(), String>) {
        self.writing.saving = false;
        match answer {
            Ok(()) => {
                // A new field has no history either, so undo can't bring the key back.
                self.writing.key = TextEdit::default();
                self.check_provider();
            }
            Err(reason) => self.writing.error = Some(reason),
        }
    }

    /// Removes the API key from the keychain.
    pub fn remove_anthropic_key(&mut self) {
        if self.writing.saving {
            return;
        }
        self.writing.saving = true;
        self.writing.error = None;
        self.backend.spawn(providers::forget_key(), |app, answer| {
            app.writing.saving = false;
            match answer {
                Ok(()) => app.check_provider(),
                Err(reason) => app.writing.error = Some(reason),
            }
        });
    }

    /// Opens Preferences at Writing help, where the chosen provider is checked again.
    pub(crate) fn open_writing_help(&mut self) {
        self.open_preferences(Section::Writing);
    }
}
