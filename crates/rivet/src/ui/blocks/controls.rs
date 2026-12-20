//! Kit controls shared by action rows, input blocks and section accessories.

use super::{
    Choice, Control, Owner, choose, dialogs,
    layout::{UNKNOWN, label, note},
};
use crate::app::{App, Home};
use crate::ui::widgets;
use rivet_core::blocks::{
    ActionElement, ActionValue as V, ButtonStyle, FoundElement as E, InputElement, PlainTextInputElement, SectionAccessory, TextObject,
};
use rune::{El, Key, TextEdit, Tx, col, text};
use rune_kit::{Button, ButtonVariant, Checkbox, Kit, RadioGroup, RadioItem, TextArea, TextInput};
use std::fmt::{self, Write as _};
use std::hash::{DefaultHasher, Hasher};

/// Borrows the shared core element without copying its option list into each frame.
macro_rules! borrow_element {
    ($name:ident,$kind:ident,$($variant:ident),+) => {
        /// Resolves an element and its action ID, if this client recognizes the tag.
        pub(super) fn $name(value:&$kind)->Option<(&str,E<'_>)>{
            match value {
                $($kind::$variant(e)=>Some((&e.action_id,E::$variant(e))),)+
                _=>None,
            }
        }
    };
}
borrow_element!(
    action,
    ActionElement,
    Button,
    StaticSelect,
    MemberSelect,
    ChannelSelect,
    Overflow,
    DatePicker,
    TimePicker,
    Checkboxes,
    RadioButtons
);
borrow_element!(
    accessory,
    SectionAccessory,
    Button,
    StaticSelect,
    MemberSelect,
    ChannelSelect,
    Overflow,
    DatePicker,
    TimePicker,
    Checkboxes,
    RadioButtons
);
borrow_element!(
    input,
    InputElement,
    PlainTextInput,
    StaticSelect,
    MemberSelect,
    ChannelSelect,
    DatePicker,
    TimePicker,
    Checkboxes,
    RadioButtons
);

/// Initial selections count as answers even when the person never opens the control.
pub(super) fn initial(e: E<'_>) -> Option<V> {
    Some(match e {
        E::StaticSelect(s) => V::StaticSelect { selected: s.initial_option.clone()? },
        E::MemberSelect(s) => V::MemberSelect { selected: s.initial_member? },
        E::ChannelSelect(s) => V::ChannelSelect { selected: s.initial_channel? },
        E::DatePicker(s) => V::DatePicker { selected: s.initial_date.clone()? },
        E::TimePicker(s) => V::TimePicker { selected: s.initial_time.clone()? },
        E::Checkboxes(s) => V::Checkboxes { selected: s.initial_options.clone() },
        E::RadioButtons(s) => V::RadioButtons { selected: s.initial_option.clone()? },
        _ => return None,
    })
}

/// Sends formatted text straight to a hasher, so that no string is built in each frame.
struct HashText(DefaultHasher);

impl fmt::Write for HashText {
    fn write_str(&mut self, part: &str) -> fmt::Result {
        self.0.write(part.as_bytes());
        Ok(())
    }
}

/// Identifies an element by its options, initial value and limits. Valid only while the app runs.
pub(super) fn definition(e: E<'_>) -> u64 {
    let mut text = HashText(DefaultHasher::new());
    // `write_str` above never fails, and neither does a derived `Debug`.
    let _ = write!(text, "{e:?}");
    text.0.finish()
}

/// The same button palette applies to a confirmation and its initiating control.
pub(super) fn variant(style: Option<ButtonStyle>) -> ButtonVariant {
    match style {
        Some(ButtonStyle::Primary) => ButtonVariant::Contrast,
        Some(ButtonStyle::Danger) => ButtonVariant::Danger,
        _ => ButtonVariant::Neutral,
    }
}

/// Keeps long button labels within the narrowest thread column.
pub(super) fn button(title: &str) -> Button {
    let name = title.to_owned();
    Button::new(title).help(title).label_with(move |font, ink| text(name).font(font).color(ink).min_w(0.).truncate())
}

/// Ties each returned edit buffer to the current borrow of the app.
fn accessor(access_key: Control, definition: u64, initial: String) -> impl Fn(&mut App) -> Option<&mut TextEdit> {
    move |app: &mut App| -> Option<&mut TextEdit> {
        let state = &mut app.home.as_mut()?.blocks;
        if !state.current(access_key.owner) {
            return None;
        }
        state.adopt(&access_key, definition);
        Some(state.editors.entry(access_key.clone()).or_insert_with(|| TextEdit::new(&initial)))
    }
}

/// Gives each input its own edit buffer. A stale callback cannot recreate a closed form.
fn editor(home: &Home, k: &Kit, key: Control, e: &PlainTextInputElement, name: &str, dispatch: bool) -> El {
    let initial = e.initial_value.clone().unwrap_or_default();
    let fallback = TextEdit::new(&initial);
    let definition = definition(E::PlainTextInput(e));
    let edit = home.blocks.editors.get(&key).filter(|_| home.blocks.fits(&key, definition)).unwrap_or(&fallback);
    let placeholder = e.placeholder.as_ref().and_then(TextObject::as_str).unwrap_or_default();
    let access = accessor(key.clone(), definition, initial);
    let disabled = key.owner == Owner::Snapshot || !home.blocks.current(key.owner) || home.blocks.pending.contains(&key);
    let changed_key = key.clone();
    let changed = move |app: &mut App, _: &mut Tx| {
        if let Some(home) = &mut app.home {
            home.blocks.version = home.blocks.version.wrapping_add(1);
            if dispatch {
                home.blocks.dirty.insert(changed_key.clone());
            }
            if matches!(changed_key.owner, Owner::Modal(..))
                && let Some(form) = &mut home.blocks.dialog
            {
                form.errors.remove(&changed_key.block);
            }
        }
    };
    let send = move |app: &mut App, _: &mut Tx| {
        if dispatch
            && let Some(home) = &mut app.home
            && home.blocks.fits(&key, definition)
            && home.blocks.dirty.remove(&key)
            && let Some(edit) = home.blocks.editors.get(&key)
        {
            let value = V::PlainTextInput { value: edit.text.clone() };
            choose(app, None, Choice { key: key.clone(), dispatch, value, url: None, definition }, None);
        }
    };
    if e.multiline {
        TextArea::new(edit)
            .width(None)
            .label(name)
            .placeholder(placeholder)
            .auto_grow(2, 5)
            .wrap_anywhere()
            .on_edit_opt(access)
            .on_change(changed)
            .on_key_preview(|app: &mut App, event, tx| event.key == Key::Escape && app.close_top(tx))
            .on_blur(send)
            .read_only(disabled)
            .build(k)
    } else {
        TextInput::new(edit)
            .width(None)
            .label(name)
            .placeholder(placeholder)
            .on_edit_opt(access)
            .on_change(changed)
            .on_key_preview(|app: &mut App, event, tx| event.key == Key::Escape && app.close_top(tx))
            .on_submit(send.clone())
            .on_blur(send)
            .read_only(disabled)
            .build(k)
    }
}

/// Renders the current value, retaining focus while a callback is running.
pub(super) fn view(
    home: &Home,
    k: &Kit,
    owner: Owner,
    block: &str,
    element: Option<(&str, E<'_>)>,
    name: Option<&str>,
    dispatch: bool,
) -> El {
    let Some((id, e)) = element else { return note(k, UNKNOWN) };
    let key = Control::new(owner, block, id);
    let busy = home.blocks.pending.contains(&key);
    let locked = busy || !home.blocks.current(owner);
    let disabled = locked || owner == Owner::Snapshot;
    let definition = definition(e);
    let selected = home.blocks.values.get(&key).filter(|_| home.blocks.fits(&key, definition)).cloned().or_else(|| initial(e));
    let item = match e {
        E::Button(b) => {
            let choice = Choice { key, dispatch, value: V::Button { value: b.value.clone() }, url: b.url.clone(), definition };
            let confirm = b.confirm.clone();
            button(label(&b.text))
                .variant(variant(b.style))
                .disabled(locked || (owner == Owner::Snapshot && b.url.is_none()))
                .on_press(move |app: &mut App, tx: &mut Tx| choose(app, Some(tx), choice.clone(), confirm.clone()))
                .build(k)
                .max_w(210.)
        }
        E::Checkboxes(s) => {
            let mut list = col().min_w(0.).gap(6.).pr(10.);
            let checked = match selected {
                Some(V::Checkboxes { selected }) => selected,
                _ => Vec::new(),
            };
            for (i, o) in s.options.iter().enumerate() {
                let on = checked.contains(&o.value);
                let mut next = checked.clone();
                if on {
                    next.retain(|v| v != &o.value);
                } else {
                    next.push(o.value.clone());
                }
                let choice = Choice { key: key.clone(), dispatch, value: V::Checkboxes { selected: next }, url: None, definition };
                let confirm = s.confirm.clone();
                let mut check = Checkbox::new(on).label(label(&o.text)).wrap_anywhere().disabled(disabled);
                if let Some(d) = &o.description {
                    check = check.description(label(d));
                }
                list = list.child(
                    check
                        .on_toggle(move |app: &mut App| choose(app, None, choice.clone(), confirm.clone()))
                        .build(k)
                        .key(format!("check-{i}")),
                );
            }
            list
        }
        E::RadioButtons(s) => {
            let mut group = RadioGroup::new().label(name.unwrap_or("Choose one")).hide_label().disabled(disabled);
            for (i, o) in s.options.iter().enumerate() {
                let value = V::RadioButtons { selected: o.value.clone() };
                let on = selected.as_ref() == Some(&value);
                let choice = Choice { key: key.clone(), dispatch, value, url: None, definition };
                let confirm = s.confirm.clone();
                let title = label(&o.text).to_owned();
                let mut radio = RadioItem::new(title.clone(), on)
                    .key(format!("radio-{i}"))
                    .label_with(move |font, ink| text(title).font(font).color(ink).wrap_anywhere());
                if let Some(d) = &o.description {
                    radio = radio.description(label(d));
                }
                group = group.item(radio.on_select(move |app: &mut App| choose(app, None, choice.clone(), confirm.clone())));
            }
            group.build(k)
        }
        E::PlainTextInput(t) => editor(home, k, key, t, name.unwrap_or("Enter text"), dispatch),
        _ => dialogs::trigger(home, k, key, e, selected, name, dispatch).disabled(disabled),
    };
    let mut body = col().min_w(0.).gap(4.).child(item.key(format!("app-control-{}-{block}-{id}", block.len())));
    if busy {
        body = body.child(widgets::busy(k, "Working…").key("app-working"));
    }
    body
}
