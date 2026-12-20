//! The "Edit profile" dialog: a short form beside a live preview of what other people see.
//!
//! The preview uses the same drawing code as the hover card, so it can't drift from the real one.
//! Each problem shows under the field it's about, and closing with unsaved edits asks first.

use std::rc::Rc;

use jiff::tz::TimeZone;
use rivet_client::store::MemberPatch;
use rivet_core::member::{MAX_DISPLAY_NAME, MAX_FULL_NAME, MAX_PHONE, MAX_PRONOUNS, MAX_TITLE, Member, UpdateProfile};
use rune::{El, TextEdit, TextStyle, Tx, col, el, row, text};
use rune_kit::{Button, ButtonVariant, Combobox, ComboboxOption, ComboboxState, ControlSize, Dialog, Field, Kit, TextInput};

use crate::app::{App, Home};
use crate::pages::profile;
use crate::theme;
use crate::ui::{Ui, avatar, time, widgets, zones};

/// Width of the form at 100% text size, in points.
const FORM_WIDTH: f32 = 440.0;
/// Width of the preview beside the form at 100% text size, in points.
const PREVIEW_WIDTH: f32 = 300.0;
/// Height kept for the form and the preview side by side at 100% text size, in points.
///
/// The card gains and loses a line with the time zone. Room for the tallest usual card keeps the
/// dialog still, so the buttons don't move from under the pointer.
const BESIDE_HEIGHT: f32 = 388.0;
/// Height of the dialog's header, footer and margins at 100% text size, in points.
const CHROME_HEIGHT: f32 = 150.0;
/// Key of the time zone picker. The kit adds `-trigger` for the control that opens it.
const ZONE_KEY: &str = "profile-field-time-zone";
/// Key of the part of the time zone picker that takes focus. The kit makes it from [`ZONE_KEY`].
pub(crate) const ZONE_FOCUS: &str = "profile-field-time-zone-value-trigger";
/// Key of the control that opens the time zone picker.
const ZONE_TRIGGER: &str = "profile-field-time-zone-trigger";
/// Key of the button that keeps editing when the dialog asks about unsaved edits.
const KEEP_EDITING: &str = "profile-discard-keep";
/// Pronouns that one press fills in. People can still type any others.
const COMMON_PRONOUNS: [&str; 3] = ["she/her", "he/him", "they/them"];

/// One line of text in the form.
///
/// An enum keeps each field's label, limit and key together, so the form, the checks and the save
/// all loop over the same list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileField {
    /// The name beside their messages.
    DisplayName,
    /// Their full name.
    FullName,
    /// What they do.
    Title,
    /// How to refer to them.
    Pronouns,
    /// How to call them.
    Phone,
}

impl ProfileField {
    /// Every field, in the order the form shows them.
    pub const ALL: [Self; 5] = [Self::DisplayName, Self::FullName, Self::Title, Self::Phone, Self::Pronouns];

    /// The words above the field, which also start its error messages.
    fn label(self) -> &'static str {
        match self {
            Self::DisplayName => "Display name",
            Self::FullName => "Full name",
            Self::Title => "Title",
            Self::Pronouns => "Pronouns",
            Self::Phone => "Phone",
        }
    }

    /// An example shown while the field is empty.
    fn placeholder(self) -> &'static str {
        match self {
            Self::DisplayName => "What people call you",
            Self::FullName => "Your full name",
            Self::Title => "What you do",
            Self::Pronouns => "Add your own",
            Self::Phone => "+1 555 0100",
        }
    }

    /// Where people see the value, for the two names that are easy to confuse.
    fn hint(self) -> Option<&'static str> {
        match self {
            Self::DisplayName => Some("Shown beside your messages."),
            Self::FullName => Some("Shown on your profile."),
            Self::Title | Self::Pronouns | Self::Phone => None,
        }
    }

    /// The most characters the server accepts.
    fn max(self) -> usize {
        match self {
            Self::DisplayName => MAX_DISPLAY_NAME,
            Self::FullName => MAX_FULL_NAME,
            Self::Title => MAX_TITLE,
            Self::Pronouns => MAX_PRONOUNS,
            Self::Phone => MAX_PHONE,
        }
    }

    /// Whether the field must have a value.
    fn required(self) -> bool {
        matches!(self, Self::DisplayName | Self::FullName)
    }

    /// Element key of the input, for focus and tests.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::DisplayName => "profile-field-display-name",
            Self::FullName => "profile-field-full-name",
            Self::Title => "profile-field-title",
            Self::Pronouns => "profile-field-pronouns",
            Self::Phone => "profile-field-phone",
        }
    }

    /// Reads this field from a member. The returned text borrows from `member`.
    fn of(self, member: &Member) -> &str {
        match self {
            Self::DisplayName => &member.display_name,
            Self::FullName => &member.full_name,
            Self::Title => &member.title,
            Self::Pronouns => &member.pronouns,
            Self::Phone => &member.phone,
        }
    }

    /// Says what's wrong with a trimmed `value`, or `None` when the server would accept it.
    fn problem(self, value: &str) -> Option<String> {
        let label = self.label();
        if value.is_empty() {
            // `then` runs the closure only for `true`, so optional fields may stay empty.
            return self.required().then(|| format!("Enter a {}.", label.to_lowercase()));
        }
        // `len()` counts UTF-8 bytes. The server's limit is in characters, so count those.
        if value.chars().count() > self.max() {
            return Some(format!("{label} can be up to {} characters.", self.max()));
        }
        value.chars().any(char::is_control).then(|| format!("{label} must be one line."))
    }
}

/// Everything the open "Edit profile" dialog holds until it's saved.
#[derive(Clone, Debug)]
pub struct EditProfileDialog {
    /// Editable display name.
    pub display_name: TextEdit,
    /// Editable full name.
    pub full_name: TextEdit,
    /// Editable job title.
    pub title: TextEdit,
    /// Editable pronouns.
    pub pronouns: TextEdit,
    /// Editable phone number.
    pub phone: TextEdit,
    /// IANA name of the chosen time zone, or `None` to share no local time.
    pub time_zone: Option<String>,
    /// Whether the time zone picker is open, what's typed in it and which row is highlighted.
    pub zone_picker: ComboboxState,
    /// Rows of the time zone picker. Built once, because reading the time zone database each frame
    /// is slow. `Rc` makes a clone of the dialog share the rows instead of copying them.
    zones: Rc<[ComboboxOption]>,
    /// The profile as it was when the dialog opened, to tell what the reader changed.
    before: Member,
    /// Whether the reader has tried to save. An empty required field is only an error after that.
    pub tried: bool,
    /// Whether the footer asks what to do with unsaved edits.
    pub confirm_discard: bool,
}

impl EditProfileDialog {
    /// Fills the form from `me`. `zone` is this computer's time zone, which the picker lists first.
    #[must_use]
    pub fn new(me: &Member, zone: &TimeZone) -> Self {
        let edit = |field: ProfileField| TextEdit::new(field.of(me));
        Self {
            display_name: edit(ProfileField::DisplayName),
            full_name: edit(ProfileField::FullName),
            title: edit(ProfileField::Title),
            pronouns: edit(ProfileField::Pronouns),
            phone: edit(ProfileField::Phone),
            time_zone: me.time_zone.clone(),
            zone_picker: ComboboxState::default(),
            zones: zones::options(me.time_zone.as_deref(), zone.iana_name()),
            before: me.clone(),
            tried: false,
            confirm_discard: false,
        }
    }

    /// The text being edited in `field`.
    fn edit(&self, field: ProfileField) -> &TextEdit {
        match field {
            ProfileField::DisplayName => &self.display_name,
            ProfileField::FullName => &self.full_name,
            ProfileField::Title => &self.title,
            ProfileField::Pronouns => &self.pronouns,
            ProfileField::Phone => &self.phone,
        }
    }

    /// The text being edited in `field`, to change. Like [`Self::edit`] with exclusive access.
    fn edit_mut(&mut self, field: ProfileField) -> &mut TextEdit {
        match field {
            ProfileField::DisplayName => &mut self.display_name,
            ProfileField::FullName => &mut self.full_name,
            ProfileField::Title => &mut self.title,
            ProfileField::Pronouns => &mut self.pronouns,
            ProfileField::Phone => &mut self.phone,
        }
    }

    /// What `field` would be saved as, without spaces around it.
    fn value(&self, field: ProfileField) -> &str {
        self.edit(field).text.trim()
    }

    /// Whether saving would change `field`.
    fn field_changed(&self, field: ProfileField) -> bool {
        self.value(field) != field.of(&self.before)
    }

    /// Whether saving would change anything.
    #[must_use]
    pub fn changed(&self) -> bool {
        self.time_zone != self.before.time_zone || ProfileField::ALL.into_iter().any(|field| self.field_changed(field))
    }

    /// What's wrong with `field`, once it's fair to say so.
    ///
    /// Someone who clears a name is usually about to type a new one, so an empty field is only a
    /// problem after they try to save. Text that's too long is a problem at once.
    fn shown_problem(&self, field: ProfileField) -> Option<String> {
        let value = self.value(field);
        if value.is_empty() && !self.tried { None } else { field.problem(value) }
    }

    /// `me` with only the changed fields replaced, as a save would leave it. For the preview.
    ///
    /// `me` is the live profile, so a change made elsewhere shows here too.
    fn applied_to(&self, me: &Member) -> Member {
        let shown = |field: ProfileField| {
            let value = self.value(field);
            // An empty name can't be saved, so the preview never draws a person without one.
            let savable = !(field.required() && value.is_empty());
            if self.field_changed(field) && savable { value } else { field.of(me) }.to_owned()
        };
        Member {
            display_name: shown(ProfileField::DisplayName),
            full_name: shown(ProfileField::FullName),
            title: shown(ProfileField::Title),
            pronouns: shown(ProfileField::Pronouns),
            phone: shown(ProfileField::Phone),
            time_zone: if self.time_zone == self.before.time_zone { me.time_zone.clone() } else { self.time_zone.clone() },
            // `..` fills the fields not named here from a copy of `me`.
            ..me.clone()
        }
    }

    /// Steps back one layer for Escape, the close button or a press outside the dialog: closes the
    /// time zone picker, takes back the question about unsaved edits, or asks that question.
    ///
    /// Returns `false` when there's nothing to step back from, so the dialog itself can close.
    pub fn step_back(&mut self, tx: &mut Tx) -> bool {
        if self.zone_picker.is_open() {
            self.zone_picker.close();
            tx.focus(ZONE_TRIGGER, false);
        } else if self.confirm_discard {
            self.confirm_discard = false;
            tx.focus(ProfileField::DisplayName.key(), false);
        } else if self.changed() {
            self.confirm_discard = true;
            // The button isn't drawn until the next frame, so focus has to wait for it.
            tx.focus_when_shown(KEEP_EDITING, false);
        } else {
            return false;
        }
        true
    }
}

impl App {
    /// Opens the "Edit profile" dialog, filled in with the reader's profile.
    pub fn open_edit_profile(&mut self, tx: &mut Tx) {
        self.profile.close_self_menu();
        let Some(home) = &mut self.home else { return };
        home.attach.drop_hover = None;
        self.profile.edit_dialog = Some(EditProfileDialog::new(home.store.me(), &self.zone));
        tx.focus_when_shown(ProfileField::DisplayName.key(), false);
    }

    /// Closes the "Edit profile" dialog, or asks first when there are unsaved edits.
    fn leave_edit_profile(&mut self, tx: &mut Tx) {
        if !self.profile.close_inner_escape(tx) {
            let _ = self.profile.close_dialogs(tx);
        }
    }

    /// Saves the edits in [`ProfileUi::edit_dialog`](profile::ProfileUi::edit_dialog) through
    /// `members.updateProfile`.
    ///
    /// Sends only what the reader changed, so a change made elsewhere meanwhile isn't undone. When a
    /// field has a problem, shows it and moves focus there instead.
    pub fn save_profile(&mut self, tx: &mut Tx) {
        let Some(dialog) = &mut self.profile.edit_dialog else { return };
        dialog.tried = true;
        if let Some(field) = ProfileField::ALL.into_iter().find(|&field| field.problem(dialog.value(field)).is_some()) {
            dialog.confirm_discard = false;
            tx.focus(field.key(), false);
            return;
        }
        if !dialog.changed() {
            let _ = self.profile.close_dialogs(tx);
            return;
        }
        // `None` leaves a field as it is. `then` makes the copy only for a field that changed.
        let changed = |field: ProfileField| dialog.field_changed(field).then(|| dialog.value(field).to_owned());
        let time_zone = (dialog.time_zone != dialog.before.time_zone).then(|| dialog.time_zone.clone());
        let request = UpdateProfile {
            member: None,
            display_name: changed(ProfileField::DisplayName),
            full_name: changed(ProfileField::FullName),
            title: changed(ProfileField::Title),
            pronouns: changed(ProfileField::Pronouns),
            phone: changed(ProfileField::Phone),
            // The outer `Option` says whether it changed. An empty string clears it on the server.
            time_zone: time_zone.clone().map(Option::unwrap_or_default),
        };
        let patch = MemberPatch {
            display_name: request.display_name.clone(),
            full_name: request.full_name.clone(),
            title: request.title.clone(),
            pronouns: request.pronouns.clone(),
            phone: request.phone.clone(),
            time_zone,
            ..MemberPatch::default()
        };
        let Some(home) = &self.home else { return };
        let workspace = home.store.workspace().id;
        let me = home.store.me().id;
        let _ = self.profile.close_dialogs(tx);
        // `move` gives the closure its own copy of the ID, because it runs after this returns.
        crate::actions::profile::dispatch_update_profile(self, me, request, patch, move |app, answer| {
            if let Err(error) = answer
                && app.home.as_ref().is_some_and(|home| home.store.workspace().id == workspace)
            {
                app.toast_error(error.message);
            }
        });
    }
}

/// Draws the "Edit profile" dialog into `ui.layer` when it's open.
pub fn view(app: &App, ui: &mut Ui<'_>) {
    let (Some(dialog), Some(home)) = (&app.profile.edit_dialog, &app.home) else { return };
    let k = ui.k;
    let wide = k.text_size(FORM_WIDTH + PREVIEW_WIDTH);
    // A narrow window or large text has no room for both, and the form matters more.
    let beside = ui.width - 48.0 >= wide;
    let width = if beside { wide } else { (ui.width - 32.0).min(k.text_size(FORM_WIDTH + 40.0)) };

    let mut body = row().w_full().child(form(app, dialog, k).grow(1.0).min_w(0.0));
    if beside {
        // A short window gets what fits, so a scroll bar doesn't appear only for empty space.
        body = body.min_h(k.text_size(BESIDE_HEIGHT).min((ui.height - k.text_size(CHROME_HEIGHT)).max(0.0)));
        body = body.child(preview(app, home, dialog, k).w(k.text_size(PREVIEW_WIDTH)));
    }
    Dialog::new("edit-profile-dialog", "Edit profile")
        .width(width)
        .fit()
        .open(true)
        .body_scrollable(true)
        .focus_return(app.profile.dialog_return_focus.unwrap_or("self-menu-trigger"))
        .on_close_tx(|s: &mut App, tx: &mut Tx| s.leave_edit_profile(tx))
        .child(body)
        .footer(footer(dialog, k))
        .build(k, &mut ui.layer);
    // Later layers draw on top, so the open list has to follow the dialog that holds its trigger.
    zone_picker(app, dialog, k).build_overlay(k, &mut ui.layer);
}

/// Draws the fields.
fn form(app: &App, dialog: &EditProfileDialog, k: &Kit) -> El {
    // Two fields on a line, or one below the other when the text is too large for that.
    let pair = |left: ProfileField, right: ProfileField| {
        let half = |field| line(dialog, field, k).grow(1.0).min_w(k.text_size(150.0));
        row().w_full().gap(12.0).items_start().flex_wrap().child(half(left)).child(half(right))
    };
    col()
        .w_full()
        .px(16.0)
        .py(20.0)
        // The preview draws the rest of this line. Its fill would cover one drawn behind both.
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_weak)
        .gap(18.0)
        .child(pair(ProfileField::DisplayName, ProfileField::FullName))
        .child(pair(ProfileField::Title, ProfileField::Phone))
        .child(pronouns(dialog, k))
        .child(time_zone(app, dialog, k))
}

/// Draws the input of `field` alone, without its label.
fn input(dialog: &EditProfileDialog, field: ProfileField, k: &Kit) -> El {
    TextInput::new(dialog.edit(field))
        .label(field.label())
        .placeholder(field.placeholder())
        .width(None)
        .required(field.required())
        .invalid(dialog.shown_problem(field).is_some())
        // An event can arrive after the dialog closes. It then edits `stray`, which nothing reads.
        .on_edit(move |s: &mut App| s.profile.edit_dialog.as_mut().map_or(&mut s.stray, |d| d.edit_mut(field)))
        .on_submit(|s: &mut App, tx: &mut Tx| s.save_profile(tx))
        .build(k)
        .key(field.key())
}

/// Draws `field` with its label, and below it what's wrong or where people see it.
fn line(dialog: &EditProfileDialog, field: ProfileField, k: &Kit) -> El {
    let mut line = Field::new().label(field.label()).error_opt(dialog.shown_problem(field)).control(input(dialog, field, k));
    // The kit keeps room for an empty hint, so leave it out instead of passing `""`.
    if let Some(hint) = field.hint() {
        line = line.suffix(hint);
    }
    line.build(k)
}

/// Draws the pronouns field with the most common choices beside it.
fn pronouns(dialog: &EditProfileDialog, k: &Kit) -> El {
    let field = ProfileField::Pronouns;
    let chips = COMMON_PRONOUNS.into_iter().fold(row().gap(6.0).role("radiogroup").label("Common pronouns"), |chips, choice| {
        let active = dialog.value(field) == choice;
        chips.child(
            row()
                .key(format!("profile-pronouns-{choice}"))
                .h(k.text_size(30.0))
                .px(10.0)
                .center()
                .radius(k.radius.md)
                .fill(if active { theme::tokens(k).mention } else { k.c.layer_02 })
                // Both states have a border, so the chip keeps its size when pressed.
                .border(1.0, if active { k.c.border_focus } else { k.c.border_weak })
                .hover_fill(k.c.hover)
                .role("radio")
                .label(choice)
                .checked(active)
                .focusable(true)
                .press_on_return()
                .on_press(move |s: &mut App| {
                    if let Some(d) = &mut s.profile.edit_dialog {
                        d.pronouns = TextEdit::new(choice);
                    }
                })
                .child(text(choice).font(k.ty.text_small_medium).color(if active { k.c.text_accent } else { k.c.text_base }).a11y_hidden()),
        )
    });
    let control =
        row().w_full().gap(8.0).center_y().flex_wrap().child(input(dialog, field, k).grow(1.0).min_w(k.text_size(120.0))).child(chips);
    Field::new().label(field.label()).error_opt(dialog.shown_problem(field)).control(control).build(k)
}

/// Draws the time zone picker, a shortcut to this computer's zone, and the time in the chosen one.
fn time_zone(app: &App, dialog: &EditProfileDialog, k: &Kit) -> El {
    let system = app.zone.iana_name();
    let matches_system = system.is_some() && dialog.time_zone.as_deref() == system;
    let hint = match dialog.time_zone.as_deref() {
        // `and_then` drops to the last arm's text when this computer doesn't know the zone.
        Some(name) => TimeZone::get(name).ok().map_or_else(
            || "This computer doesn't know this time zone.".to_owned(),
            |zone| {
                let (clock, offset) = (time::clock(app.now, &zone), zones::offset(&zone, app.now));
                let same = if matches_system { ", the same as this computer" } else { "" };
                format!("It's {clock} there now ({offset}){same}.")
            },
        ),
        None => "Choose one so people know what time it is for you.".to_owned(),
    };
    let mut control = row().w_full().gap(8.0).center_y().child(zone_picker(app, dialog, k).build_trigger(k).grow(1.0).min_w(0.0));
    if let Some(system) = system.filter(|_| !matches_system) {
        // The closure outlives this frame, so it needs its own copy of the name.
        let name = system.to_owned();
        control = control.child(
            widgets::beside_field(k, &format!("Use {}", zones::city(system)), move |s: &mut App| {
                if let Some(d) = &mut s.profile.edit_dialog {
                    d.time_zone = Some(name.clone());
                }
            })
            .help("This computer's time zone")
            .key("profile-use-system-tz"),
        );
    }
    Field::new().label("Time zone").suffix(hint).control(control).build(k)
}

/// Builds the time zone picker. Its trigger and its list draw in different layers, so the dialog
/// calls this once for each.
fn zone_picker(app: &App, dialog: &EditProfileDialog, k: &Kit) -> Combobox<App> {
    // The kit copies the rows each time, so pass them only while someone can see them.
    let rows: &[ComboboxOption] = if dialog.zone_picker.is_open() { &dialog.zones } else { &[] };
    let current = dialog.time_zone.as_deref();
    let now = app.now;
    let system = app.zone.iana_name().map(str::to_owned);
    let (name_font, note_font) = (k.ty.ui, k.ty.small);
    let (name_ink, note_ink) = (k.c.text_base, k.c.text_muted);
    Combobox::new(ZONE_KEY, &dialog.zone_picker, rows, |s: &mut App| {
        // The picker can't close the dialog, but an event queued behind a save can still arrive.
        s.profile.edit_dialog.as_mut().map_or(&mut s.profile.stray_picker, |d| &mut d.zone_picker)
    })
    .label("Time zone")
    .placeholder("Choose a time zone")
    .search_placeholder("Search by city, country or time zone")
    .empty_message("No time zone matches. Try a large city nearby.")
    .current(Some(current.unwrap_or(zones::NONE)))
    .current_label(current.map(zones::city).as_deref())
    .fill()
    .match_trigger_width()
    .menu_min_width(k.text_size(340.0))
    .max_height(k.text_size(240.0))
    .filter_with(zones::search)
    // The kit calls this only for rows in view, so looking up their clocks here is cheap.
    .render_option(move |option, _| {
        let name = text(option.label.clone()).font(name_font).color(name_ink).truncate();
        let mut line = row().w_full().gap(8.0).center_y().child(name);
        let note = if system.as_deref() == Some(option.id.as_str()) { "This computer".to_owned() } else { zones::region(&option.id) };
        line = line.child(text(note).font(note_font).color(note_ink).truncate().grow(1.0).min_w(0.0));
        if let Ok(zone) = TimeZone::get(&option.id) {
            let there = format!("{} · {}", time::clock(now, &zone), zones::offset(&zone, now));
            line = line.child(text(there).font(note_font).color(note_ink));
        }
        line
    })
    .on_choose(|s: &mut App, id, _| {
        if let Some(d) = &mut s.profile.edit_dialog {
            d.time_zone = (id != zones::NONE).then(|| id.to_owned());
        }
    })
}

/// Draws what people see with the edits applied: the reader's name on a message, and their card.
fn preview(app: &App, home: &Home, dialog: &EditProfileDialog, k: &Kit) -> El {
    let member = dialog.applied_to(home.store.me());
    let heading = |label: &str| text(label.to_owned()).font(k.ty.small_medium).color(k.c.text_muted);
    // Bars stand in for the words, because only the name above them is the reader's to change.
    let bar = |width: f32| el().h(8.0).w(k.text_size(width)).radius(4.0).fill(k.c.layer_03);
    let message = row().w_full().gap(10.0).items_start().child(avatar::member(k, &member, 36.0)).child(
        col()
            .grow(1.0)
            .min_w(0.0)
            .gap(7.0)
            .child(
                row()
                    .w_full()
                    .gap(6.0)
                    .center_y()
                    .child(
                        text(member.display_name.clone())
                            .key("profile-preview-name")
                            .font(k.text(TextStyle::new(15.0, 650.0)))
                            .color(k.c.text_base)
                            .truncate(),
                    )
                    .child(text(time::clock(app.now, &app.zone)).font(k.ty.small).color(k.c.text_faint)),
            )
            .child(bar(170.0))
            .child(bar(110.0)),
    );
    let card = col()
        .key("profile-preview-card")
        .w_full()
        .padding(12.0)
        .radius(k.radius.lg)
        .fill(theme::tokens(k).raised)
        .border(1.0, k.c.border_weak)
        .shadow(4.0, 16.0, k.c.black.alpha(0.14))
        .child(profile::card_summary(app, home, k, &member));
    col()
        .key("profile-preview")
        .role("group")
        .label("Preview of what people see")
        .padding(20.0)
        .gap(10.0)
        .fill(if k.dark { k.c.bg_base } else { k.c.layer_01 })
        .border_sides([1.0, 0.0, 0.0, 1.0], k.c.border_weak)
        .child(heading("On your messages"))
        .child(message)
        .child(el().h(8.0))
        .child(heading("On your card"))
        .child(card)
}

/// Draws the buttons, or the question about unsaved edits in their place.
fn footer(dialog: &EditProfileDialog, k: &Kit) -> El {
    let bar = row().w_full().gap(8.0).center_y().justify_end().flex_wrap();
    let discard = |s: &mut App, tx: &mut Tx| {
        let _ = s.profile.close_dialogs(tx);
    };
    if dialog.confirm_discard {
        return bar
            .key("profile-discard")
            .child(text("Discard your changes?").font(k.ty.ui_medium).color(k.c.text_base).role("alert").grow(1.0).min_w(0.0).wrap())
            .child(
                widgets::quiet(k, "Keep editing", |s: &mut App, tx: &mut Tx| {
                    if let Some(d) = &mut s.profile.edit_dialog {
                        d.step_back(tx);
                    }
                })
                .key(KEEP_EDITING),
            )
            .child(
                Button::new("Discard")
                    .variant(ButtonVariant::Danger)
                    .control_size(ControlSize::Regular)
                    .on_press(discard)
                    .build(k)
                    .key("profile-discard-confirm"),
            );
    }
    bar.child(widgets::quiet(k, "Cancel", discard).key("profile-edit-cancel")).child(
        Button::new("Save changes")
            .variant(ButtonVariant::Contrast)
            .control_size(ControlSize::Regular)
            .disabled(!dialog.changed())
            .on_press(|s: &mut App, tx: &mut Tx| s.save_profile(tx))
            .build(k)
            .key("profile-edit-save"),
    )
}

#[cfg(test)]
mod tests {
    //! Unit tests for what the dialog checks, sends and previews.

    use rivet_core::samples;

    use super::*;

    /// Opens the dialog on a sample member with a time zone.
    fn dialog() -> EditProfileDialog {
        let mut me = samples::member();
        me.display_name = "Maya".into();
        me.full_name = "Maya Okafor".into();
        me.time_zone = Some("Europe/London".into());
        EditProfileDialog::new(&me, &TimeZone::UTC)
    }

    /// Checks that spaces around a value don't count as a change, and that real edits do.
    #[test]
    fn only_real_edits_count_as_changes() {
        let mut dialog = dialog();
        assert!(!dialog.changed());
        dialog.display_name = TextEdit::new("  Maya ");
        assert!(!dialog.changed());
        dialog.time_zone = None;
        assert!(dialog.changed());
    }

    /// Checks that an empty name waits for a save before it's an error, but a long one doesn't.
    #[test]
    fn problems_show_when_they_help() {
        let mut dialog = dialog();
        dialog.display_name = TextEdit::default();
        assert_eq!(dialog.shown_problem(ProfileField::DisplayName), None);
        dialog.tried = true;
        assert_eq!(dialog.shown_problem(ProfileField::DisplayName).as_deref(), Some("Enter a display name."));
        assert_eq!(dialog.shown_problem(ProfileField::Title), None, "a title is optional");
        dialog.tried = false;
        dialog.title = TextEdit::new("é".repeat(MAX_TITLE));
        assert_eq!(dialog.shown_problem(ProfileField::Title), None, "the limit counts characters, not bytes");
        dialog.title = TextEdit::new("é".repeat(MAX_TITLE + 1));
        assert!(dialog.shown_problem(ProfileField::Title).is_some());
    }

    /// Checks that the preview shows edits and keeps the old name while its field is empty.
    #[test]
    fn the_preview_applies_edits() {
        let mut dialog = dialog();
        dialog.display_name = TextEdit::default();
        dialog.title = TextEdit::new(" Product lead ");
        let shown = dialog.applied_to(&dialog.before);
        assert_eq!((shown.display_name.as_str(), shown.title.as_str()), ("Maya", "Product lead"));
    }

    /// Checks that fields the reader didn't edit follow a change made on another device.
    #[test]
    fn the_preview_keeps_changes_made_elsewhere() {
        let mut dialog = dialog();
        dialog.pronouns = TextEdit::new("they/them");
        let mut live = dialog.before.clone();
        live.title = "Head of product".into();
        live.time_zone = Some("Asia/Tokyo".into());
        let shown = dialog.applied_to(&live);
        assert_eq!((shown.title.as_str(), shown.pronouns.as_str()), ("Head of product", "they/them"));
        assert_eq!(shown.time_zone.as_deref(), Some("Asia/Tokyo"));
    }
}
