//! The Writing help section of Preferences: who refines drafts, and the setup, model and effort of
//! each provider.

use rivet_core::account::Secret;
use rune::{Color, El, TextEdit, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, RadioItem, Select, SelectAppearance, SelectOption, SelectState, State, TextInput};

use crate::app::App;
use crate::models::{Catalog, Choice, Effort, Model};
use crate::preferences::Section;
use crate::providers::{self, Provider, Readiness};
use crate::ui::{settings, widgets};
use crate::{icons, theme};

/// The ID of the option that leaves the model to the provider's tool. No model has an empty ID.
const PROVIDER_DEFAULT: &str = "";
/// What it means that nobody refines drafts.
const NOBODY: &str = "No draft goes to an AI provider.";
/// The space at both sides of a row, in points.
const ROW_PADDING: f32 = 14.0;
/// The space between a provider's name and its menus, in points.
const MENU_GAP: f32 = 8.0;
/// The width of the column of models, in points at standard text size.
const MODEL_WIDTH: f32 = 188.0;
/// The width of the column of efforts, in points at standard text size.
const EFFORT_WIDTH: f32 = 132.0;
/// How far a status starts from the row's side, in points, to line up with the provider's name.
const BELOW_NAME: f32 = 24.0;

/// What the Writing help section knows about the providers.
#[derive(Debug, Default)]
pub struct WritingHelp {
    /// What is known about Claude.
    claude: ProviderSetup,
    /// What is known about Codex.
    codex: ProviderSetup,
    /// What is known about Antigravity.
    antigravity: ProviderSetup,
    /// The field for an Anthropic API key. It's emptied as soon as the key is saved.
    pub key: TextEdit,
    /// A key is being checked, saved or removed.
    pub saving: bool,
    /// Why the key couldn't be saved or removed.
    pub error: Option<String>,
}

/// What is known about one provider, and which of its menus is open.
#[derive(Debug, Default)]
pub struct ProviderSetup {
    /// Whether it can be used.
    pub readiness: Readiness,
    /// The models that it offers.
    pub catalog: Catalog,
    /// Whether the menu of models is open.
    pub model_menu: SelectState,
    /// Whether the menu of efforts is open.
    pub effort_menu: SelectState,
    /// Counts checks, so that a late answer to an old one is ignored.
    check: u64,
}

impl WritingHelp {
    /// What is known about `provider`.
    #[must_use]
    pub const fn of(&self, provider: Provider) -> &ProviderSetup {
        match provider {
            Provider::Claude => &self.claude,
            Provider::Codex => &self.codex,
            Provider::Antigravity => &self.antigravity,
        }
    }

    /// What is known about `provider`, to change it.
    pub const fn of_mut(&mut self, provider: Provider) -> &mut ProviderSetup {
        match provider {
            Provider::Claude => &mut self.claude,
            Provider::Codex => &mut self.codex,
            Provider::Antigravity => &mut self.antigravity,
        }
    }

    /// Closes the open menu of models or efforts. Returns `true` when there was one.
    pub fn close_menus(&mut self) -> bool {
        let mut closed = false;
        for provider in Provider::ALL {
            let setup = self.of_mut(provider);
            for menu in [&mut setup.model_menu, &mut setup.effort_menu] {
                closed |= menu.is_open();
                menu.close();
            }
        }
        closed
    }
}

/// Draws the section: one row for each provider, with who refines drafts, what it still needs, and its
/// model and effort.
///
/// `narrow` puts the menus below the names, for a small window or large text. An open menu goes into
/// `menus`. The caller puts it above the dialog, where the dialog can't cut it off.
pub fn view(app: &App, k: &Kit, narrow: bool, menus: &mut Vec<El>) -> El {
    let chosen = app.preferences.refine_with;
    // The rows aren't a kit `RadioGroup`, because that has no place for the menus beside each choice.
    // The controls that aren't choices opt out of the group, so arrow keys move between choices only.
    let mut list = col()
        .key("refine-with")
        .role("radiogroup")
        .label("Refine drafts with")
        .focus_group()
        .focus_follows()
        .w_full()
        .radius(k.radius.lg)
        .clip_rounded(k.radius.lg)
        .fill(k.c.bg_base)
        .border(1.0, k.c.border_base);
    for provider in Provider::ALL {
        list = list.child(provider_row(app, k, provider, narrow, menus)).child(settings::divider(k));
    }
    let off = RadioItem::new("Off", chosen.is_none())
        .key("refine-with-off")
        .description(NOBODY)
        .hide_description()
        .on_select(|s: &mut App| s.refine_with(None))
        .build(k)
        .w_full();
    // The choice already says this line to a screen reader, so the visible one is hidden from it.
    let nobody = row().pl(BELOW_NAME).a11y_hidden().child(quiet_line(k, NOBODY));
    list = list.child(choice_row(k, "off", chosen.is_none()).gap(2.0).child(off).child(nobody));

    let mut table = col().w_full().gap(6.0);
    // The headings name the columns only when there are columns, and something in them.
    if !narrow && Provider::ALL.into_iter().any(|provider| has_menus(app.writing.of(provider))) {
        table = table.child(headings(k));
    }
    let mut body = col().w_full().padding(20.0).gap(14.0).child(settings::setting_block(
        k,
        "Refine drafts with",
        "Press the sparkles button in the message box to make a draft clear and concise. You can undo it, and you still choose when to send it.",
        table.child(list),
    ));
    if let Some(provider) = chosen {
        body = body.child(privacy(k, provider));
    }
    body
}

/// Whether `setup` has models to choose from.
const fn has_menus(setup: &ProviderSetup) -> bool {
    matches!(setup.catalog, Catalog::Ready(_)) && !setup.readiness.needs_setup()
}

/// Draws the names of the two columns of menus.
fn headings(k: &Kit) -> El {
    let heading = |words: &str, width: f32| {
        text(words.to_owned()).font(k.ty.text_small_medium).color(k.c.text_muted).w(k.text_size(width)).pl(2.0).a11y_hidden()
    };
    // Each menu has its own accessible name, so a screen reader doesn't need these.
    row().w_full().px(ROW_PADDING).gap(MENU_GAP).justify_end().child(heading("Model", MODEL_WIDTH)).child(heading("Effort", EFFORT_WIDTH))
}

/// An empty row of the list. `selected` tints the one that refines drafts.
fn choice_row(k: &Kit, slug: &str, selected: bool) -> El {
    let row = col().key(format!("refine-row-{slug}")).w_full().px(ROW_PADDING).py(12.0).gap(8.0);
    if selected { row.fill(k.c.text_accent.alpha(0.08)) } else { row }
}

/// Draws the row of `provider`: the choice, its menus or its next step, and its status below them.
fn provider_row(app: &App, k: &Kit, provider: Provider, narrow: bool, menus: &mut Vec<El>) -> El {
    let writing = &app.writing;
    let setup = writing.of(provider);
    let slug = provider.slug();
    let selected = app.preferences.refine_with == Some(provider);
    let radio = RadioItem::new(provider.label(), selected)
        .key(format!("refine-with-{slug}"))
        .label_with(move |font, color| text(provider.label()).font(TextStyle { weight: 500.0, ..font }).color(color).wrap())
        .on_select(move |s: &mut App| s.refine_with(Some(provider)))
        .build(k)
        .grow(1.0)
        .min_w(k.text_size(140.0));

    let mut top = row().w_full().gap(MENU_GAP).min_h(k.text_size(28.0)).center_y().flex_wrap().child(radio);
    if has_menus(setup) {
        top = top.child(model_and_effort(app, k, provider, narrow, menus));
    } else if let Some(step) = next_step(k, writing, provider) {
        top = top.child(step);
    }
    let mut below = col().w_full().pl(BELOW_NAME).gap(8.0).child(status(writing, k, provider));
    if provider == Provider::Claude && setup.readiness.needs_setup() {
        below = below.child(key_field(writing, k));
    }
    if provider == Provider::Claude
        && let Some(reason) = &writing.error
    {
        below = below.child(widgets::problem(k, reason));
    }
    // The name and its status read as one thing, so they sit closer than the rest.
    choice_row(k, slug, selected).key(format!("refine-setup-{slug}")).gap(2.0).child(top).child(below)
}

/// Draws the buttons that help to set `provider` up. `None` when nothing is left to do.
fn next_step(k: &Kit, writing: &WritingHelp, provider: Provider) -> Option<El> {
    let setup = writing.of(provider);
    let slug = provider.slug();
    let guide = |label: &str| {
        let url = provider.setup_url();
        widgets::quiet(k, label, move |s: &mut App, tx: &mut Tx| open(s, url, tx))
            .key(format!("refine-help-{slug}"))
            .focus_group_item(false)
    };
    let check = || {
        widgets::secondary(k, "Check again", move |s: &mut App| s.check_provider(provider))
            .key(format!("refine-check-{slug}"))
            .focus_group_item(false)
    };
    let steps = row().gap(4.0).flex_wrap().center_y();
    match (&setup.readiness, &setup.catalog) {
        (Readiness::NoKey, _) => Some(steps.child(guide("Get a key"))),
        (Readiness::NotInstalled, _) => Some(steps.child(guide("How to install")).child(check())),
        // Anthropic may have refused the saved key, and removing it makes room for another.
        (Readiness::Ready, Catalog::Failed(_)) if provider == Provider::Claude => Some(steps.child(remove_key(writing, k)).child(check())),
        (Readiness::SignedOut | Readiness::Failed(_), _) | (Readiness::Ready | Readiness::Installed, Catalog::Failed(_)) => {
            Some(steps.child(check()))
        }
        _ => None,
    }
}

/// Draws the field for an Anthropic API key, with the button that saves it.
fn key_field(writing: &WritingHelp, k: &Kit) -> El {
    // Return in the field and the button do the same thing.
    let save = if writing.saving {
        widgets::busy(k, "Checking…").key("refine-key-saving")
    } else {
        widgets::beside_field(k, "Save key", |s: &mut App| s.save_anthropic_key()).key("refine-key-save").focus_group_item(false)
    };
    let field = TextInput::new(&writing.key)
        .label("Anthropic API key")
        .placeholder("Paste your API key")
        .secure()
        .width(None)
        .on_edit(|s: &mut App| &mut s.writing.key)
        .on_submit(|s: &mut App, _: &mut Tx| s.save_anthropic_key())
        .build(k);
    // A text field can't opt out of the list's group. A group of its own keeps the arrow keys from
    // leaving the field and choosing a provider.
    let field = row().key("refine-key").focus_group().grow(1.0).min_w(k.text_size(200.0).min(280.0)).w(0.0).child(field);
    row().w_full().gap(8.0).flex_wrap().center_y().child(field).child(save)
}

/// Draws the menus for the model and the effort of `provider`. Each has a visible label when `narrow`,
/// because there are no columns then.
fn model_and_effort(app: &App, k: &Kit, provider: Provider, narrow: bool, menus: &mut Vec<El>) -> El {
    let setup = app.writing.of(provider);
    let slug = provider.slug();
    let Choice { model, effort } = app.preferences.choice(provider);
    let known = model.as_deref().and_then(|id| setup.catalog.find(id));

    let default = provider.has_own_default().then(|| SelectOption::new(PROVIDER_DEFAULT, "Automatic"));
    let options: Vec<SelectOption> =
        default.into_iter().chain(setup.catalog.models().iter().map(|model| SelectOption::new(&model.id, &model.label))).collect();
    let current = model.as_deref().unwrap_or(PROVIDER_DEFAULT);
    let mut models = Select::options(format!("refine-model-{slug}"), options)
        .current(Some(current))
        .open_state(&setup.model_menu, move |s: &mut App| &mut s.writing.of_mut(provider).model_menu)
        .on_choose(move |s: &mut App, id, _| s.choose_model(provider, id));
    if known.is_none() && !current.is_empty() {
        // The provider doesn't list the saved model any more, or not for this account.
        models = models.current_label(Some(current));
    }

    let levels: &[Effort] = known.map_or(&[], |model: &Model| &model.efforts);
    // `Copy` values, so the closure below can own them and outlive this frame's kit.
    let (on, off, scale) = (k.c.text_accent, k.c.text_accent.alpha(0.28), k.text_size(1.0));
    let mut efforts = Select::options(
        format!("refine-effort-{slug}"),
        levels.iter().map(|effort| SelectOption::new(effort.slug(), effort.label())).collect::<Vec<_>>(),
    )
    .current_label(Some(effort.map_or("Automatic", Effort::label)))
    .current(effort.map(Effort::slug))
    .option_leading(move |option| Effort::from_slug(option.id).map(|effort| effort_bars(effort, on, off, scale)))
    .open_state(&setup.effort_menu, move |s: &mut App| &mut s.writing.of_mut(provider).effort_menu)
    .on_choose(move |s: &mut App, id, _| s.choose_effort(provider, Effort::from_slug(id)));
    if let Some(effort) = effort {
        efforts = efforts.leading(effort_bars(effort, on, off, scale));
    }
    if levels.is_empty() {
        efforts = efforts.state(State::Disabled);
    }

    // `menus` is borrowed by one closure call at a time, so both selects can add to it.
    let mut field = |select: Select, label: &str, width: f32| {
        let select = select
            .label(format!("{label} for {}", provider.label()))
            .appearance(SelectAppearance::Field)
            .fill()
            .match_trigger_width()
            // The kit's own colour for menus is the dialog's, so an open one would hardly show.
            .surface_fill(theme::tokens(k).raised)
            .build(k, menus)
            .focus_group_item(false);
        if narrow {
            widgets::labelled(k, label, select).w(0.0).grow(width).min_w(k.text_size(width * 0.8).min(width))
        } else {
            row().w(k.text_size(width)).child(select)
        }
    };
    let pair = row().key(format!("refine-models-{slug}")).gap(MENU_GAP).child(field(models, "Model", MODEL_WIDTH)).child(field(
        efforts,
        "Effort",
        EFFORT_WIDTH,
    ));
    if narrow { pair.w_full().flex_wrap().pl(BELOW_NAME).py(6.0) } else { pair }
}

/// Draws `effort` as rising bars, like the strength of a signal: one for low and all five for maximum.
///
/// `on` and `off` colour the bars that count and those that don't. `scale` is the size of text.
fn effort_bars(effort: Effort, on: Color, off: Color, scale: f32) -> El {
    let mut bars = row().h(11.0 * scale).gap(1.5 * scale).items_end().a11y_hidden();
    // Lossless: there are five efforts.
    for (height, level) in [3.0, 5.0, 7.0, 9.0, 11.0].into_iter().zip(Effort::ALL) {
        // The variants are in order, so comparing them says which bars count.
        let color = if level <= effort { on } else { off };
        bars = bars.child(el().size(2.0 * scale, height * scale).radius(scale).fill(color));
    }
    bars
}

/// Draws one quiet line that says whether `provider` can be used, and what to do when it can't.
fn status(writing: &WritingHelp, k: &Kit, provider: Provider) -> El {
    let setup = writing.of(provider);
    let slug = provider.slug();
    let key = format!("refine-status-{slug}");
    let failed = |reason: &str| widgets::problem(k, reason).key(format!("refine-status-{slug}"));
    // The saved choice still works without the list of models, so only changing it has to wait.
    if let (false, Catalog::Failed(reason)) = (setup.readiness.needs_setup(), &setup.catalog) {
        return failed(reason);
    }
    let (glyph, color, words) = match (&setup.readiness, provider) {
        (Readiness::Unknown | Readiness::Checking, _) => return widgets::busy(k, "Checking…").key(key),
        (Readiness::Failed(reason), _) => return failed(reason),
        (Readiness::Ready | Readiness::Installed, _) if setup.catalog == Catalog::Loading => {
            return widgets::busy(k, "Getting the list of models…").key(key);
        }
        (Readiness::Installed, _) => (&icons::CHECK, k.c.text_accent, "Uses the Antigravity CLI. If refining fails, sign in with:"),
        (Readiness::Ready, _) => (&icons::CHECK, k.c.text_accent, provider.description()),
        (Readiness::NoKey, _) => (&icons::KEY, k.c.icon_muted, "Needs an API key. Rivet keeps it in your system's keychain."),
        (Readiness::NotInstalled, _) => (&icons::UNPLUG, k.c.icon_muted, "Not installed. Install it, then run this in a terminal:"),
        (Readiness::SignedOut, _) => (&icons::UNPLUG, k.c.icon_muted, "Signed out. To sign in, run this in a terminal:"),
    };
    let mut line = row().grow(1.0).min_w(0.0).gap(6.0).flex_wrap().center_y().child(quiet_line(k, words));
    if let Some(command) = provider.sign_in_command().filter(|_| setup.readiness != Readiness::Ready) {
        line = line.child(command_chip(k, slug, command));
    }
    if provider == Provider::Claude && setup.readiness == Readiness::Ready {
        line = line.child(remove_key(writing, k));
    }
    // The icon stays outside of the part that wraps, so it never ends up on a line of its own.
    let glyph = row().h(k.text_size(20.0)).center_y().a11y_hidden().child(icon(glyph, k.text_size(14.0)).color(color));
    row().key(key).w_full().gap(6.0).items_start().role("status").child(glyph).child(line)
}

/// Draws the button that removes the saved API key, or that it's being removed.
fn remove_key(writing: &WritingHelp, k: &Kit) -> El {
    if writing.saving {
        return widgets::busy(k, "Removing…").key("refine-key-saving");
    }
    Button::new("Remove key")
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Small)
        .on_press(|s: &mut App| s.remove_anthropic_key())
        .build(k)
        .key("refine-key-remove")
        .focus_group_item(false)
}

/// Draws the small text below a name.
fn quiet_line(k: &Kit, words: &str) -> El {
    text(words.to_owned()).font(k.ty.text_small).color(k.c.text_muted).wrap().shrink().min_w(0.0)
}

/// Draws a command for the terminal that copies itself when pressed.
fn command_chip(k: &Kit, slug: &str, command: &'static str) -> El {
    row()
        .key(format!("refine-copy-{slug}"))
        .px(6.0)
        .py(2.0)
        .gap(6.0)
        .center_y()
        .radius(k.radius.sm)
        .fill(k.c.layer_02)
        .border(1.0, k.c.border_weak)
        .hover_fill(k.c.hover)
        .role("button")
        .label(format!("Copy {command}"))
        .help("Copy this command")
        .focusable(true)
        .focus_group_item(false)
        .on_press(move |s: &mut App, tx: &mut Tx| {
            tx.copy(command);
            s.toast("Command copied.");
        })
        .child(text(command).font(TextStyle { size: k.text_size(12.0), ..k.ty.mono }).color(k.c.text_base).a11y_hidden())
        .child(icon(&icons::COPY, k.text_size(12.0)).color(k.c.icon_muted).a11y_hidden())
}

/// Draws what leaves this computer when `provider` refines a draft.
fn privacy(k: &Kit, provider: Provider) -> El {
    row()
        .key("refine-privacy")
        .w_full()
        .px(ROW_PADDING)
        .gap(8.0)
        .items_start()
        .child(icon(&icons::LOCK, k.text_size(16.0)).color(k.c.icon_muted).a11y_hidden())
        .child(
            text(format!(
                "When you press Refine, {} gets the text of that draft under the terms of your account. Mentions, links and code stay on this computer.",
                provider.company()
            ))
            .font(k.ty.text_small)
            .color(k.c.text_muted)
            .wrap()
            .grow(1.0)
            .min_w(0.0),
        )
}

/// Opens a provider's own page in the browser.
fn open(app: &mut App, url: &str, tx: &mut Tx) {
    if tx.open_url(url).is_err() {
        app.toast_error("That page couldn't be opened.");
    }
}

/// Choosing who refines drafts, and setting up each provider.
impl App {
    /// Chooses who refines drafts, or nobody, and saves immediately.
    pub fn refine_with(&mut self, provider: Option<Provider>) {
        if self.preferences.refine_with == provider {
            return;
        }
        self.preferences.refine_with = provider;
        self.save_preferences();
    }

    /// Chooses the model with the ID `id` for `provider`, or the provider's default for an empty ID,
    /// and saves immediately. Ignores a model that the provider doesn't list.
    pub fn choose_model(&mut self, provider: Provider, id: &str) {
        let model = self.writing.of(provider).catalog.find(id);
        if model.is_none() && !(id == PROVIDER_DEFAULT && provider.has_own_default()) {
            return;
        }
        let mut choice = self.preferences.choice(provider);
        choice.pick(model);
        self.preferences.refine_choices.insert(provider, choice);
        self.save_preferences();
    }

    /// Chooses how hard `provider`'s model thinks, and saves immediately.
    pub fn choose_effort(&mut self, provider: Provider, effort: Option<Effort>) {
        let choice = Choice { effort, ..self.preferences.choice(provider) };
        self.preferences.refine_choices.insert(provider, choice);
        self.save_preferences();
    }

    /// Finds out in the background which providers can be used, and which models they offer.
    pub fn check_providers(&mut self) {
        for provider in Provider::ALL {
            self.check_provider(provider);
        }
    }

    /// Looks again for the tools that weren't ready, when the window gets the focus back.
    ///
    /// The person has probably installed one or signed in to it in a terminal, so this saves them from
    /// pressing "Check again". Does nothing unless Writing help is open.
    pub fn recheck_tools(&mut self) {
        if self.preferences_open != Some(Section::Writing) {
            return;
        }
        for provider in Provider::ALL {
            if matches!(self.writing.of(provider).readiness, Readiness::NotInstalled | Readiness::SignedOut) {
                self.check_provider(provider);
            }
        }
    }

    /// Finds out in the background whether `provider` can be used, and then which models it offers.
    pub fn check_provider(&mut self, provider: Provider) {
        let setup = self.writing.of_mut(provider);
        setup.check += 1;
        setup.readiness = Readiness::Checking;
        // An old failure would hide that Rivet is looking again. Models from before stay usable.
        if matches!(setup.catalog, Catalog::Failed(_)) {
            setup.catalog = Catalog::Unknown;
        }
        let check = setup.check;
        self.backend.spawn(providers::check(provider), move |app, readiness| {
            let setup = app.writing.of_mut(provider);
            // The person may have checked again or saved a key in the meantime.
            if setup.check != check {
                return;
            }
            let usable = matches!(readiness, Readiness::Ready | Readiness::Installed);
            setup.readiness = readiness;
            if usable {
                app.load_models(provider);
            } else {
                setup.catalog = Catalog::Unknown;
            }
        });
    }

    /// Asks `provider` in the background which models it offers. Models from before stay until then.
    fn load_models(&mut self, provider: Provider) {
        let setup = self.writing.of_mut(provider);
        if !matches!(setup.catalog, Catalog::Ready(_)) {
            setup.catalog = Catalog::Loading;
        }
        let check = setup.check;
        self.backend.spawn(providers::models(provider), move |app, models| {
            let setup = app.writing.of_mut(provider);
            if setup.check == check {
                setup.catalog = models.map_or_else(Catalog::Failed, Catalog::Ready);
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
                self.check_provider(Provider::Claude);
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
                Ok(()) => app.check_provider(Provider::Claude),
                Err(reason) => app.writing.error = Some(reason),
            }
        });
    }

    /// Opens Preferences at Writing help, where the providers are checked again.
    pub(crate) fn open_writing_help(&mut self) {
        self.open_preferences(Section::Writing);
    }
}
