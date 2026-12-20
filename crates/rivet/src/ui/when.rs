//! A control for choosing a date and a time: a date button that opens a calendar, beside a time
//! that can be typed or picked from a list.
//!
//! [`WhenState`] holds what the person has chosen so far, and [`WhenField`] draws it. The control
//! works in the wall-clock time that the person reads. It needs their time zone only to leave out the
//! times that a clock change skips.

use jiff::civil::Date;
use jiff::tz::TimeZone;
use rune::{El, HasPopup, Key, KeyEvent, Mods, Tx, col, icon, row, text};
use rune_kit::{DatePicker, DatePickerState, DateTimeValue, DateValue, Kit, Placement, Popover, TimeField, TimeFieldState, TimeValue};

use crate::app::App;
use crate::icons;
use crate::status::resolve_local_datetime;
use crate::ui::widgets;

/// Minutes between two times in the list.
const LIST_STEP_MINUTES: u8 = 30;
/// Minutes that an arrow key adds to or takes from the typed time.
const ARROW_STEP_MINUTES: u8 = 5;

/// Which popup of a [`WhenField`] is open. Only one can be.
#[derive(Clone, Debug, Default)]
enum Popup {
    /// Neither popup is open.
    #[default]
    Closed,
    /// The calendar is open, showing this month and day.
    Calendar(DatePickerState),
    /// The list of times is open.
    Times,
}

/// The date and time chosen in a [`WhenField`], and which of its popups is open.
#[derive(Clone, Debug, Default)]
pub struct WhenState {
    /// The chosen day, or `None` before there is one.
    date: Option<DateValue>,
    /// The time, with any digits that the person is typing.
    time: TimeFieldState,
    /// The popup that is open.
    popup: Popup,
    /// A calendar for a late event to change after the real one closed. Nothing draws it.
    stray_calendar: DatePickerState,
}

impl WhenState {
    /// Starts with `value`, or empty with `None`.
    #[must_use]
    pub fn new(value: Option<DateTimeValue>) -> Self {
        let mut state = Self::default();
        state.set_value(value);
        state
    }

    /// The chosen date and time, or `None` until both are complete.
    #[must_use]
    pub fn value(&self) -> Option<DateTimeValue> {
        Some(DateTimeValue::new(self.date?, self.time.value()?))
    }

    /// Whether a date or a time is missing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.value().is_none()
    }

    /// Replaces the date and the time. `None` empties both.
    pub fn set_value(&mut self, value: Option<DateTimeValue>) {
        self.date = value.map(DateTimeValue::date);
        self.time.set_value(value.map(DateTimeValue::time));
    }

    /// Whether the person is in the time box, perhaps with half of a time typed.
    #[must_use]
    pub fn is_typing(&self) -> bool {
        self.time.is_focused()
    }

    /// Whether the calendar or the list of times is open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        !matches!(self.popup, Popup::Closed)
    }

    /// Opens the calendar on the chosen day, or on `min` when the chosen day is missing or earlier.
    ///
    /// Returns the day to focus.
    pub fn open_calendar(&mut self, min: Option<DateTimeValue>) -> Option<DateValue> {
        // `None` sorts before any day, so this is the later of the two that exist.
        let focused = self.date.max(min.map(DateTimeValue::date))?;
        self.popup = Popup::Calendar(DatePickerState::with_focus(self.date, focused));
        Some(focused)
    }

    /// Opens the list of times. Returns the time to focus: the first one that isn't before the
    /// chosen time, or the last one. Opens nothing and returns `None` when no time is left that day.
    pub fn open_times(&mut self, min: Option<DateTimeValue>, zone: &TimeZone) -> Option<TimeValue> {
        let times = self.times(min, zone);
        let chosen = self.time.value();
        let focused = times.iter().copied().find(|&time| Some(time) >= chosen).or(times.last().copied())?;
        self.popup = Popup::Times;
        Some(focused)
    }

    /// Closes whichever popup is open.
    ///
    /// Returns the end of the key of the button that opened it, so that focus can go back there, or
    /// `None` when nothing was open.
    pub fn close(&mut self) -> Option<&'static str> {
        match std::mem::take(&mut self.popup) {
            Popup::Closed => None,
            Popup::Calendar(_) => Some("date"),
            Popup::Times => Some("times"),
        }
    }

    /// The times to offer on the chosen day: every half hour, without those at or before `min`
    /// and those that clocks skip in `zone` that day.
    fn times(&self, min: Option<DateTimeValue>, zone: &TimeZone) -> Vec<TimeValue> {
        (0..24)
            .flat_map(|hour| (0..60).step_by(usize::from(LIST_STEP_MINUTES)).filter_map(move |minute| TimeValue::hm(hour, minute)))
            .filter(|&time| {
                self.date.is_none_or(|date| {
                    let at = DateTimeValue::new(date, time);
                    min.is_none_or(|min| at > min) && resolve_local_datetime(at, zone).is_ok()
                })
            })
            .collect()
    }

    /// The open calendar, or one that nothing draws.
    fn calendar_mut(&mut self) -> &mut DatePickerState {
        match &mut self.popup {
            Popup::Calendar(calendar) => calendar,
            Popup::Closed | Popup::Times => &mut self.stray_calendar,
        }
    }
}

/// Draws a [`WhenState`] and changes it.
///
/// Both functions are plain `fn` pointers, not closures, so each handler can keep its own copy.
#[derive(Clone, Copy)]
pub struct WhenField<'a> {
    /// The start of every key in the control, such as `status-end-dt`.
    pub key: &'static str,
    /// What the date and time are for, such as `End`. Screen readers say it before `date` and `time`.
    pub name: &'static str,
    /// The state to draw.
    pub state: &'a WhenState,
    /// Today, for the calendar's mark and for the words `Today` and `Tomorrow`.
    pub today: Option<DateValue>,
    /// The choice must be later than this. Earlier days and times aren't offered, but an earlier time
    /// can still be typed, so check it when the person saves.
    pub min: Option<DateTimeValue>,
    /// The time zone that the date and time are in.
    pub zone: &'a TimeZone,
    /// Whether to draw the borders in the colour of an error.
    pub invalid: bool,
    /// Finds the state to change.
    pub edit: fn(&mut App) -> &mut WhenState,
    /// Runs after the person changes the date or the time.
    pub changed: fn(&mut App),
}

impl WhenField<'_> {
    /// Draws the control, and pushes its open popup onto `layer`.
    #[must_use]
    pub fn build(self, k: &Kit, layer: &mut Vec<El>) -> El {
        row()
            .key(self.key)
            .w_full()
            .gap(8.0)
            .center_y()
            .flex_wrap()
            .role("group")
            .label(format!("{} date and time", self.name))
            .child(self.date_button(k, layer))
            .child(self.time_box(k, layer))
    }

    /// The colour of a border, which shows an error or an open popup.
    fn border(&self, k: &Kit, active: bool) -> rune::Color {
        if self.invalid {
            k.c.danger.border
        } else if active {
            k.c.border_focus
        } else {
            k.c.border_base
        }
    }

    /// Draws the button that shows the day in words and opens the calendar.
    fn date_button(self, k: &Kit, layer: &mut Vec<El>) -> El {
        let Self { key, edit, changed, min, .. } = self;
        let calendar = match &self.state.popup {
            Popup::Calendar(calendar) => Some(calendar),
            Popup::Closed | Popup::Times => None,
        };
        let label = self.state.date.map_or_else(|| "Choose a date".to_owned(), |date| day_label(date, self.today));
        let button = row()
            .key(format!("{key}-date"))
            .w_full()
            .h(k.text_size(34.0))
            .px(10.0)
            .gap(8.0)
            .center_y()
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, self.border(k, calendar.is_some()))
            .hover_fill(k.c.hover)
            .role("button")
            .label(format!("{} date, {label}", self.name))
            .has_popup(HasPopup::Dialog)
            .expanded(calendar.is_some())
            .focusable(true)
            .on_press(move |s: &mut App, tx: &mut Tx| {
                if let Some(day) = edit(s).open_calendar(min) {
                    tx.focus_when_shown(format!("{key}-calendar-day-{day}"), false);
                }
            })
            .child(icon(&icons::CALENDAR, k.text_size(14.0)).color(k.c.icon_muted).a11y_hidden())
            .child(text(label).font(k.ty.ui).color(k.c.text_base).grow(1.0).min_w(0.0).truncate())
            .child(icon(&icons::CHEVRON_DOWN, k.text_size(13.0)).color(k.c.icon_muted).a11y_hidden());

        let mut popover = Popover::new(format!("{key}-calendar-popover"))
            .trigger(button)
            .label(format!("{} date", self.name))
            .placement(Placement::BottomStart)
            .padding(8.0)
            .focus_return_key(format!("{key}-date"))
            .open(calendar.is_some())
            .on_close_tx(move |s: &mut App, tx: &mut Tx| close(s, tx, key, edit));
        if let Some(calendar) = calendar {
            let mut picker = DatePicker::new(calendar)
                .key(format!("{key}-calendar"))
                .on_edit(move |s: &mut App| edit(s).calendar_mut())
                .on_escape(move |s: &mut App, tx: &mut Tx| close(s, tx, key, edit))
                .on_select_tx(move |s: &mut App, day, tx: &mut Tx| {
                    edit(s).date = Some(day);
                    close(s, tx, key, edit);
                    changed(s);
                });
            if let Some(today) = self.today {
                picker = picker.today(today);
            }
            if let Some(min) = min {
                picker = picker.min(min.date());
            }
            popover = popover.child(picker.build(k));
        }
        popover.build(k, layer).grow(1.0).min_w(k.text_size(170.0))
    }

    /// Draws the time, which can be typed, and the button that opens the list of times.
    fn time_box(self, k: &Kit, layer: &mut Vec<El>) -> El {
        let Self { key, edit, changed, min, .. } = self;
        let open = matches!(self.state.popup, Popup::Times);
        let times = self.state.times(min, self.zone);
        let field = TimeField::new(&self.state.time)
            .key(format!("{key}-time"))
            .label(format!("{} time", self.name))
            // The app writes every other time with AM and PM, whatever clock the system uses.
            .hour_12(true)
            .minute_step(ARROW_STEP_MINUTES)
            .allow_empty(false)
            .width(None)
            .plain()
            .on_edit(move |s: &mut App| &mut edit(s).time)
            .on_change(move |s: &mut App, _| changed(s))
            .build(k);
        let mut box_el = row()
            .key(format!("{key}-time-box"))
            .h(k.text_size(34.0))
            .pl(4.0)
            .pr(4.0)
            .gap(2.0)
            .center_y()
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, self.border(k, open || self.state.is_typing()))
            .child(field.grow(1.0));
        if !times.is_empty() {
            let side = k.text_size(24.0);
            // The handler outlives this frame, so it needs its own copy of the zone.
            let zone = self.zone.clone();
            box_el = box_el.child(
                row()
                    .key(format!("{key}-times"))
                    .size(side, side)
                    .center()
                    .radius(k.radius.sm)
                    .hover_fill(k.c.hover)
                    .role("button")
                    .label(format!("Choose {} time from a list", self.name.to_lowercase()))
                    .has_popup(HasPopup::Listbox)
                    .expanded(open)
                    .focusable(true)
                    .on_press(move |s: &mut App, tx: &mut Tx| {
                        if let Some(time) = edit(s).open_times(min, &zone) {
                            tx.focus_when_shown(time_key(key, time), false);
                            // Focus alone doesn't scroll, and the chosen time is often far down.
                            tx.scroll_center_in_instant(format!("{key}-times-scroll"), time_key(key, time));
                        }
                    })
                    .child(icon(&icons::CHEVRON_DOWN, k.text_size(13.0)).color(k.c.icon_muted).a11y_hidden()),
            );
        }

        let mut popover = Popover::new(format!("{key}-times-popover"))
            .trigger(box_el)
            .label(format!("{} time", self.name))
            .placement(Placement::BottomEnd)
            .padding(4.0)
            .width(k.text_size(150.0))
            .focus_return_key(format!("{key}-times"))
            .open(open)
            .on_key(move |s: &mut App, event: &KeyEvent, tx: &mut Tx| {
                let escape = event.key == Key::Escape && event.mods == Mods::NONE;
                if escape {
                    close(s, tx, key, edit);
                }
                escape
            })
            .on_close_tx(move |s: &mut App, tx: &mut Tx| close(s, tx, key, edit));
        if open {
            let chosen = self.state.time.value();
            let list = times
                .into_iter()
                .fold(col().w_full().gap(1.0).role("listbox").label(format!("{} time", self.name)).focus_group(), |list, time| {
                    list.child(time_row(k, key, time, chosen == Some(time), edit, changed))
                });
            popover = popover.child(col().w_full().h(k.text_size(220.0)).child(widgets::scroll(k, &format!("{key}-times-scroll"), list)));
        }
        popover.build(k, layer)
    }
}

/// Draws one time in the list.
fn time_row(k: &Kit, key: &'static str, time: TimeValue, chosen: bool, edit: fn(&mut App) -> &mut WhenState, changed: fn(&mut App)) -> El {
    let (hour, pm) = time.hour12();
    let label = format!("{hour}:{:02} {}", time.minute(), if pm { "PM" } else { "AM" });
    row()
        .key(time_key(key, time))
        .w_full()
        .min_h(k.text_size(28.0))
        .px(8.0)
        .center_y()
        .radius(k.radius.sm)
        .fill(if chosen { k.c.text_accent.alpha(0.14) } else { rune::Color::TRANSPARENT })
        .hover_fill(k.c.hover)
        .role("option")
        .label(label.clone())
        .a11y_selected(chosen)
        .focusable(true)
        .on_press(move |s: &mut App, tx: &mut Tx| {
            edit(s).time.set_value(Some(time));
            close(s, tx, key, edit);
            changed(s);
        })
        .child(text(label).font(k.ty.ui).color(if chosen { k.c.text_accent } else { k.c.text_base }))
}

/// The key of `time` in the list, such as `status-end-dt-at-1930`.
fn time_key(key: &str, time: TimeValue) -> String {
    format!("{key}-at-{:02}{:02}", time.hour(), time.minute())
}

/// Closes the open popup and puts focus back on the button that opened it.
fn close(app: &mut App, tx: &mut Tx, key: &str, edit: fn(&mut App) -> &mut WhenState) {
    if let Some(button) = edit(app).close() {
        tx.focus(format!("{key}-{button}"), false);
    }
}

/// A day in words: `Today, Dec 19`, `Tomorrow, Dec 20` or `Mon, Dec 21`, with the year once it isn't
/// the year of `today`.
fn day_label(day: DateValue, today: Option<DateValue>) -> String {
    let Some(date) = civil(day) else { return day.to_string() };
    let near = match today.map(|today| today.days_until(day)) {
        Some(0) => Some("Today"),
        Some(1) => Some("Tomorrow"),
        _ => None,
    };
    let name = near.map_or_else(|| date.strftime("%a").to_string(), str::to_owned);
    let same_year = today.is_some_and(|today| today.year() == day.year());
    let rest = if same_year { date.strftime("%b %-d") } else { date.strftime("%b %-d, %Y") };
    format!("{name}, {rest}")
}

/// Converts the kit's date into jiff's, which can format it. `None` for a year beyond 9999.
fn civil(day: DateValue) -> Option<Date> {
    Date::new(i16::try_from(day.year()).ok()?, i8::try_from(day.month()).ok()?, i8::try_from(day.day()).ok()?).ok()
}

#[cfg(test)]
mod tests {
    //! Tests for the words on the date button and for the times that the list offers.

    use super::*;

    /// Builds a date and time from its parts.
    fn at(year: i32, month: u8, day: u8, hour: u8, minute: u8) -> DateTimeValue {
        DateTimeValue::new(DateValue::new(year, month, day).unwrap(), TimeValue::hm(hour, minute).unwrap())
    }

    /// Near days have a name, other days have a weekday, and another year is written out.
    #[test]
    fn days_read_as_words() {
        let today = Some(at(2026, 12, 30, 0, 0).date());
        assert_eq!(day_label(at(2026, 12, 30, 0, 0).date(), today), "Today, Dec 30");
        assert_eq!(day_label(at(2026, 12, 31, 0, 0).date(), today), "Tomorrow, Dec 31");
        assert_eq!(day_label(at(2026, 12, 28, 0, 0).date(), today), "Mon, Dec 28");
        assert_eq!(day_label(at(2027, 1, 4, 0, 0).date(), today), "Mon, Jan 4, 2027");
    }

    /// Times that have passed aren't offered today, and every half hour is offered tomorrow.
    #[test]
    fn list_offers_only_times_after_the_minimum() {
        let min = Some(at(2026, 12, 19, 18, 30));
        let mut state = WhenState::new(Some(at(2026, 12, 19, 19, 24)));
        let today = state.times(min, &TimeZone::UTC);
        assert_eq!(today.first().copied(), TimeValue::hm(19, 0));
        assert_eq!(today.len(), 10);
        assert_eq!(state.open_times(min, &TimeZone::UTC), TimeValue::hm(19, 30), "focus starts at the next half hour");

        state.set_value(Some(at(2026, 12, 20, 19, 24)));
        assert_eq!(state.times(min, &TimeZone::UTC).len(), 48);
    }

    /// When clocks go forward, the list leaves out the hour that doesn't happen.
    #[test]
    fn list_leaves_out_times_that_clocks_skip() {
        let zone = TimeZone::get("America/New_York").unwrap();
        let times = WhenState::new(Some(at(2026, 3, 8, 9, 0))).times(None, &zone);
        assert_eq!(times.len(), 46);
        assert!(times.iter().all(|time| time.hour() != 2));
    }

    /// Late at night no half hour is left, so there is no list to open.
    #[test]
    fn list_stays_closed_when_the_day_has_no_time_left() {
        let mut state = WhenState::new(Some(at(2026, 12, 19, 23, 50)));
        assert_eq!(state.open_times(Some(at(2026, 12, 19, 23, 40)), &TimeZone::UTC), None);
        assert!(!state.is_open());
    }

    /// A chosen day that has passed doesn't trap the calendar in the past.
    #[test]
    fn calendar_opens_on_a_day_that_can_be_chosen() {
        let min = at(2026, 12, 19, 18, 30);
        let mut state = WhenState::new(Some(at(2026, 11, 2, 9, 0)));
        assert_eq!(state.open_calendar(Some(min)), Some(min.date()));
        assert_eq!(state.close(), Some("date"));
        assert_eq!(state.close(), None);
    }
}
