//! Only the topmost app form, picker or confirmation owns the keyboard.

use super::{
    Choice, Control, Owner, choose,
    controls::{button, definition, variant},
    escape,
    layout::{self, label, note},
    submit,
};
use crate::app::{App, Home};
use crate::later;
use crate::ui::{Ui, dialogs::footer, widgets};
use rivet_core::blocks::{ActionValue as V, ConfirmDialog, FoundElement as E, TextObject};
use rune::{El, Key, ScrollSpec, TextEdit, Tx, col, row, text};
use rune_kit::{ButtonVariant, DatePicker, DatePickerState, DateValue, Dialog, Kit, TextInput, TimeField, TimeFieldState, TimeValue};

/// One searchable choice and the value the server expects.
#[derive(Clone)]
struct OptionRow {
    /// Visible text, including any description.
    title: String,
    /// Opaque app value or workspace ID.
    value: V,
    /// Only overflow options can open links.
    url: Option<String>,
}

/// Which kit control to use for a picker.
#[derive(Clone)]
enum Kind {
    /// Static or overflow options.
    Options(Vec<OptionRow>),
    /// Active workspace members.
    People,
    /// Visible channels.
    Channels,
    /// Calendar grid.
    Date,
    /// Hour and minute segments.
    Time,
}

/// A picker owns the option list while the originating virtual row is off screen.
#[derive(Clone)]
pub(super) struct Picker {
    /// Control to receive the selected value.
    key: Control,
    /// Optional confirmation shown after selection.
    confirm: Option<ConfirmDialog>,
    /// Whether choosing sends an immediate callback.
    dispatch: bool,
    /// Kind and available options.
    kind: Kind,
    /// Accessible heading.
    title: String,
    /// Filter, local to the open list.
    query: TextEdit,
    /// Current value for highlighting.
    selected: Option<V>,
    /// [`super::controls::definition`] of the element that opened the picker.
    definition: u64,
}

impl Picker {
    /// Creates a picker without borrowing a virtual row across frames.
    fn new(key: Control, e: E<'_>, selected: Option<V>, name: Option<&str>, dispatch: bool) -> Option<Self> {
        let (kind, placeholder, default, confirm) = match e {
            E::StaticSelect(s) => (
                Kind::Options(
                    s.options
                        .iter()
                        .map(|o| OptionRow {
                            title: o
                                .description
                                .as_ref()
                                .map_or_else(|| label(&o.text).into(), |d| format!("{} · {}", label(&o.text), label(d))),
                            value: V::StaticSelect { selected: o.value.clone() },
                            url: None,
                        })
                        .collect(),
                ),
                &s.placeholder,
                "Choose an option",
                &s.confirm,
            ),
            E::Overflow(s) => (
                Kind::Options(
                    s.options
                        .iter()
                        .map(|o| OptionRow {
                            title: label(&o.text).into(),
                            value: V::Overflow { selected: o.value.clone() },
                            url: o.url.clone(),
                        })
                        .collect(),
                ),
                &None,
                "More actions",
                &s.confirm,
            ),
            E::MemberSelect(s) => (Kind::People, &s.placeholder, "Choose a member", &s.confirm),
            E::ChannelSelect(s) => (Kind::Channels, &s.placeholder, "Choose a channel", &s.confirm),
            E::DatePicker(s) => (Kind::Date, &s.placeholder, "Choose a date", &s.confirm),
            E::TimePicker(s) => (Kind::Time, &s.placeholder, "Choose a time", &s.confirm),
            _ => return None,
        };
        let title = name.or_else(|| placeholder.as_ref().and_then(TextObject::as_str)).unwrap_or(default).to_owned();
        Some(Self { key, confirm: confirm.clone(), dispatch, kind, title, query: TextEdit::default(), selected, definition: definition(e) })
    }

    /// Resolves names only when the list opens, even in a large workspace.
    fn show(mut self, app: &mut App) {
        let Some(home) = &mut app.home else { return };
        if !home.blocks.current(self.key.owner) || home.blocks.pending.contains(&self.key) {
            return;
        }
        match &self.kind {
            Kind::Date => {
                let selected = match &self.selected {
                    Some(V::DatePicker { selected }) => selected
                        .parse::<jiff::civil::Date>()
                        .ok()
                        .and_then(|d| DateValue::new(i32::from(d.year()), d.month() as u8, d.day() as u8)),
                    _ => None,
                };
                let focus = selected.or_else(|| later::today_value(app.now, &app.zone));
                home.blocks.date = focus.map_or_else(DatePickerState::default, |day| DatePickerState::with_focus(selected, day));
            }
            Kind::Time => {
                let selected = match &self.selected {
                    Some(V::TimePicker { selected }) => {
                        selected.split_once(':').and_then(|(h, m)| TimeValue::hm(h.parse().ok()?, m.parse().ok()?))
                    }
                    _ => None,
                };
                home.blocks.time =
                    TimeFieldState::new(selected.or_else(|| later::timestamp_to_date_time(app.now, &app.zone).map(|d| d.time())));
            }
            Kind::People | Kind::Channels => {
                let mut options: Vec<_> = if matches!(self.kind, Kind::People) {
                    home.store
                        .members()
                        .filter(|m| !m.deactivated)
                        .map(|m| OptionRow { title: m.display_name.clone(), value: V::MemberSelect { selected: m.id }, url: None })
                        .collect()
                } else {
                    home.store
                        .channels()
                        .filter(|c| !c.channel.archived)
                        .map(|c| OptionRow {
                            title: home.channel_title(&c.channel),
                            value: V::ChannelSelect { selected: c.channel.id },
                            url: None,
                        })
                        .collect()
                };
                options.sort_by_cached_key(|o| o.title.to_lowercase());
                self.kind = Kind::Options(options);
            }
            Kind::Options(_) => {}
        }
        home.blocks.picker = Some(self);
    }
}

/// Uses an ordinary button so Tab and Return work even inside virtual rows.
pub(super) fn trigger(home: &Home, k: &Kit, key: Control, e: E<'_>, selected: Option<V>, name: Option<&str>, dispatch: bool) -> El {
    let Some(picker) = Picker::new(key, e, selected, name, dispatch) else { return note(k, layout::UNKNOWN) };
    let value = match &picker.selected {
        Some(V::MemberSelect { selected }) => Some(home.member_name(*selected).to_owned()),
        Some(V::ChannelSelect { selected }) => home.store.channel(*selected).map(|c| home.channel_title(&c.channel)),
        Some(V::DatePicker { selected } | V::TimePicker { selected }) => Some(selected.clone()),
        Some(v) => {
            if let Kind::Options(options) = &picker.kind {
                options.iter().find(|o| &o.value == v).map(|o| o.title.clone())
            } else {
                None
            }
        }
        None => None,
    };
    let placeholder = match e {
        E::StaticSelect(s) => s.placeholder.as_ref(),
        E::MemberSelect(s) => s.placeholder.as_ref(),
        E::ChannelSelect(s) => s.placeholder.as_ref(),
        E::DatePicker(s) => s.placeholder.as_ref(),
        E::TimePicker(s) => s.placeholder.as_ref(),
        _ => None,
    };
    let title = value.as_deref().or_else(|| placeholder.map(label)).unwrap_or(&picker.title);
    let spoken = if picker.title != title { format!("{}, {title}", picker.title) } else { title.to_owned() };
    button(&format!("{title}  ▾"))
        .on_press(move |app: &mut App| {
            picker.clone().show(app);
        })
        .build(k)
        .label(spoken)
        .max_w(218.)
}

/// Completes the picker using the live target and the original confirmation prompt.
fn pick(app: &mut App, tx: &mut Tx, value: V, url: Option<String>) {
    let Some(picker) = app.home.as_mut().and_then(|h| h.blocks.picker.take()) else { return };
    let choice = Choice { key: picker.key, dispatch: picker.dispatch, value, url, definition: picker.definition };
    choose(app, Some(tx), choice, picker.confirm);
}

/// Handles the kit dialog's close button and outside click.
fn cancel(app: &mut App) {
    escape(app);
}

/// Draws one list of matches. Tab traverses the visible options and Return picks one.
fn options(k: &Kit, picker: &Picker, items: &[OptionRow], height: f32) -> El {
    let query = picker.query.text.to_lowercase();
    let mut list = col().w_full().min_w(0.).gap(3.);
    let mut first = None;
    for (i, o) in items.iter().enumerate().filter(|(_, o)| o.title.to_lowercase().contains(&query)) {
        first.get_or_insert_with(|| o.clone());
        let selected = picker.selected.as_ref() == Some(&o.value);
        let value = o.value.clone();
        let url = o.url.clone();
        let mut option = row()
            .w_full()
            .min_w(0.)
            .key(format!("app-option-{i}"))
            .padding(9.)
            .radius(k.radius.sm)
            .hover_fill(k.c.hover)
            .role("button")
            .label(o.title.clone())
            .focusable(true)
            .on_press(move |app: &mut App, tx: &mut Tx| pick(app, tx, value.clone(), url.clone()))
            .child(text(o.title.clone()).font(k.ty.ui).color(k.c.text_base).wrap_anywhere().min_w(0.));
        if selected {
            option = option.fill(k.c.layer_02).a11y_selected(true);
        }
        list = list.child(option);
    }
    if first.is_none() {
        list = list.child(note(k, "No matches").key("no-app-matches"));
    }
    let search = TextInput::new(&picker.query)
        .label("Search options")
        .placeholder("Search options")
        .width(None)
        .on_edit_opt(|app: &mut App| Some(&mut app.home.as_mut()?.blocks.picker.as_mut()?.query))
        .on_submit(move |app: &mut App, tx| {
            if let Some(o) = &first {
                pick(app, tx, o.value.clone(), o.url.clone());
            }
        })
        .on_key_preview(|app: &mut App, event, tx| event.key == Key::Escape && app.close_top(tx))
        .build(k)
        .key("app-option-filter");
    col()
        .w_full()
        .gap(8.)
        .child(search)
        .child(list.max_h((height - 220.).clamp(90., 330.)).scroll(ScrollSpec { stick_bottom: false }).key("app-option-list"))
}

/// Draws the calendar, time field, or searchable menu.
fn picker_body(app: &App, home: &Home, ui: &Ui<'_>, picker: &Picker) -> El {
    let k = ui.k;
    match &picker.kind {
        Kind::Options(items) => options(k, picker, items, ui.height),
        Kind::Date => {
            let mut calendar = DatePicker::new(&home.blocks.date)
                .key("app-calendar")
                .label(&picker.title)
                .on_edit(|app: &mut App| &mut app.home.as_mut().expect("The calendar mounts only in a workspace").blocks.date)
                .on_select_tx(|app: &mut App, d, tx| {
                    pick(app, tx, V::DatePicker { selected: format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day()) }, None)
                })
                .on_escape(|app: &mut App, tx| {
                    app.close_top(tx);
                });
            if let Some(today) = later::today_value(app.now, &app.zone) {
                calendar = calendar.today(today);
            }
            col().w_full().items_center().child(calendar.build(k))
        }
        Kind::Time => {
            let input = TimeField::new(&home.blocks.time)
                .key("app-time")
                .label(&picker.title)
                .hour_12(false)
                .allow_empty(false)
                .on_edit(|app: &mut App| &mut app.home.as_mut().expect("The time field mounts only in a workspace").blocks.time)
                .build(k);
            row().w_full().gap(10.).center_y().flex_wrap().child(input).child(
                widgets::primary(k, "Set time", |app: &mut App, tx: &mut Tx| {
                    if let Some(time) = app.home.as_ref().and_then(|h| h.blocks.time.value()) {
                        pick(app, tx, V::TimePicker { selected: format!("{:02}:{:02}", time.hour(), time.minute()) }, None);
                    } else {
                        app.toast_error("Enter a valid time.");
                    }
                })
                .key("app-set-time"),
            )
        }
        _ => note(k, layout::UNKNOWN),
    }
}

/// Keeps app attribution and the footer outside the scrolling content.
pub(crate) fn dialogs(app: &App, ui: &mut Ui<'_>) {
    let Some(home) = &app.home else { return };
    let state = &home.blocks;
    let k = ui.k;
    let width = (ui.width - 40.).min(490.);
    let max_h = (ui.height - 210.).max(100.);
    if !state.blocking() {
        return;
    }
    let source = if let Some(form) = &state.dialog {
        home.store
            .member_name(form.view.bot_member)
            .map_or_else(|| format!("Workspace app · {}", form.view.app), |name| format!("App · {name}"))
    } else {
        let target = state.picker.as_ref().map(|p| p.key.owner).or_else(|| state.question.as_ref().map(|(c, _)| c.key.owner));
        let author = match target {
            Some(Owner::Message(id)) => [home.thread.as_ref(), Some(&home.transcript)]
                .into_iter()
                .flatten()
                .filter_map(|t| t.place())
                .find_map(|place| home.store.find_message(place.channel, place.thread, id))
                .map(|m| m.author),
            _ => None,
        };
        author.and_then(|id| home.store.member_name(id)).map_or_else(|| "Workspace app".to_owned(), |name| format!("App · {name}"))
    };
    if let Some((_, prompt)) = &state.question {
        let deny = button(label(&prompt.deny)).variant(ButtonVariant::Ghost).on_press(cancel).build(k).key("app-deny");
        let accept = button(label(&prompt.confirm))
            .variant(variant(prompt.style))
            .on_press(|app: &mut App, tx: &mut Tx| {
                if let Some((choice, _)) = app.home.as_mut().and_then(|h| h.blocks.question.take()) {
                    choose(app, Some(tx), choice, None);
                }
            })
            .build(k)
            .key("app-confirm");
        Dialog::alert("app-confirmation", source)
            .width(width)
            .fit()
            .open(true)
            .on_close(cancel)
            .child(
                col()
                    .w_full()
                    .px(20.)
                    .gap(10.)
                    .max_h(max_h)
                    .scroll(ScrollSpec { stick_bottom: false })
                    .child(layout::words(k, home, &prompt.title))
                    .child(layout::words(k, home, &prompt.text)),
            )
            .child(footer(deny, accept))
            .build(k, &mut ui.layer);
    } else if let Some(picker) = &state.picker {
        Dialog::new("app-picker", source)
            .width(width)
            .fit()
            .open(true)
            .on_close(cancel)
            .child(
                col()
                    .w_full()
                    .px(20.)
                    .pb(16.)
                    .gap(10.)
                    .child(text(picker.title.clone()).font(k.ty.body_medium).color(k.c.text_base).truncate())
                    .child(picker_body(app, home, ui, picker)),
            )
            .build(k, &mut ui.layer);
    } else if let Some(form) = &state.dialog {
        let view = &form.view;
        let owner = Owner::Modal(view.id, view.revision);
        let body = col()
            .key("app-form-fields")
            .w_full()
            .px(20.)
            .gap(14.)
            .max_h(max_h)
            .scroll(ScrollSpec { stick_bottom: false })
            .child(text(view.title.clone()).font(k.text(widgets::TITLE)).color(k.c.text_base).wrap_anywhere())
            .child(layout::view(app, home, k, owner, &view.blocks));
        let mut buttons = row().w_full().padding(16.).gap(8.).flex_wrap().justify_end().center_y().child(
            button(view.close.as_deref().unwrap_or("Cancel"))
                .variant(ButtonVariant::Ghost)
                .disabled(form.sending)
                .on_press(cancel)
                .build(k)
                .key("app-cancel"),
        );
        if let Some(title) = &view.submit {
            buttons = buttons.child(
                button(title)
                    .variant(ButtonVariant::Contrast)
                    .disabled(form.sending || state.pending.iter().any(|key| key.owner == owner))
                    .on_press(submit)
                    .build(k)
                    .key("app-submit"),
            );
        }
        if form.sending {
            buttons = buttons.child(widgets::busy(k, "Working…").key("app-sending"));
        }
        Dialog::new(format!("app-form-{}", view.id), source)
            .width(width)
            .fit()
            .open(true)
            .on_close(cancel)
            .child(body)
            .child(buttons)
            .build(k, &mut ui.layer);
    }
}

/// Uses the live button or picker behaviour for deterministic snapshots.
pub(crate) fn preview_control(app: &mut App, message: rivet_core::MessageId, block: &str, id: &str, e: E<'_>) {
    let key = Control::new(Owner::Message(message), block, id);
    if let E::Button(button) = e {
        let choice = Choice {
            key,
            dispatch: true,
            value: V::Button { value: button.value.clone() },
            url: button.url.clone(),
            definition: definition(e),
        };
        choose(app, None, choice, button.confirm.clone());
    } else if let Some(picker) = Picker::new(key, e, super::controls::initial(e), None, true) {
        picker.show(app);
    }
}
