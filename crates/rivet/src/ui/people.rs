//! Choosing several people: the search, the choice, and the chips that show who is chosen.
//!
//! "New message" and both "Add people" lists share this. A list alone can't show the whole choice,
//! because a search or a scroll hides the checks. The chips stay in view and each one can be removed.

use rivet_core::MemberId;
use rivet_core::member::Member;
use rune::{El, ScrollFade, ScrollSpec, TextEdit, Tx, col, row, text};
use rune_kit::{ControlSize, IconButton, IconButtonVariant, Kit, ScrollBar};

use crate::app::{App, Home};
use crate::icons;
use crate::ui::avatar;

/// The tallest the chips get before they scroll, in points at the usual text size: about two lines.
const CHIPS_HEIGHT: f32 = 66.0;
/// The widest a name gets in a chip before it's cut short, in points at the usual text size.
const NAME_WIDTH: f32 = 180.0;

/// The people whose display or full name contains `query`, sorted by display name.
///
/// `keep` says who may be in this list at all. An empty `query` matches everyone. The lifetime `'a`
/// ties the members to `home`, which they are borrowed from.
#[must_use]
pub fn matching<'a>(home: &'a Home, query: &str, keep: impl Fn(&Member) -> bool) -> Vec<&'a Member> {
    let query = query.trim().to_lowercase();
    let mut people: Vec<_> = home
        .store
        .members()
        .filter(|member| !member.deactivated && keep(member))
        .filter(|member| member.display_name.to_lowercase().contains(&query) || member.full_name.to_lowercase().contains(&query))
        .collect();
    // `sort_by_cached_key` lowercases each display name once rather than on every comparison.
    people.sort_by_cached_key(|member| (member.display_name.to_lowercase(), member.id));
    people
}

/// Adds `id` to `chosen` and empties the search, so that the next name can be typed at once.
///
/// Does nothing to `chosen` when `id` is already in it.
pub fn choose(chosen: &mut Vec<MemberId>, query: &mut TextEdit, id: MemberId) {
    if !chosen.contains(&id) {
        chosen.push(id);
    }
    // The field keeps its focus in the `TextEdit` itself. A new one starts without it, and then the
    // next key would go nowhere, so the flag moves over.
    let focused = query.focused;
    *query = TextEdit::default();
    query.focused = focused;
}

/// Adds `id` to `chosen`, or takes it out if it's there.
///
/// Returns whether this emptied a search. The caller then moves the focus to the search field,
/// because the row that was pressed can be gone from the longer list.
pub fn toggle(chosen: &mut Vec<MemberId>, query: &mut TextEdit, id: MemberId) -> bool {
    if chosen.contains(&id) {
        chosen.retain(|other| *other != id);
        return false;
    }
    let searched = !query.text.is_empty();
    choose(chosen, query, id);
    searched
}

/// Draws a chip for each person in `chosen`, in the order they were chosen, or nothing for nobody.
///
/// `remove` runs when a chip's button is pressed. It's a plain `fn` pointer, which is `Copy`, so each
/// button can have its own without a clone.
#[must_use]
pub fn chips(k: &Kit, home: &Home, chosen: &[MemberId], remove: fn(&mut App, &mut Tx, MemberId)) -> Option<El> {
    if chosen.is_empty() {
        return None;
    }
    let chips = chosen
        .iter()
        .filter_map(|id| home.store.member(*id))
        .fold(row().w_full().min_w(0.0).gap(6.0).flex_wrap(), |chips, member| chips.child(chip(k, member, remove)));
    let list = col()
        .key("chosen-people")
        .role("list")
        .label("Chosen people")
        .w_full()
        .min_w(0.0)
        .max_h(k.text_size(CHIPS_HEIGHT))
        // The newest chip is last, so a full list stays at its end.
        .scroll(ScrollSpec { stick_bottom: true })
        .scroll_fade(ScrollFade::strength(8.0))
        .child(chips);
    Some(row().w_full().px(20.0).pb(10.0).child(ScrollBar::scroll_bar(list, k)))
}

/// Draws one chosen person: their face, their name, and a button that takes them out.
fn chip(k: &Kit, member: &Member, remove: fn(&mut App, &mut Tx, MemberId)) -> El {
    let id = member.id;
    let button = IconButton::new(&icons::CLOSE)
        .control_size(ControlSize::Small)
        .variant(IconButtonVariant::GhostMuted)
        .label(format!("Remove {}", member.display_name))
        .help("Remove")
        // `move` copies `id` and `remove` into the closure, which outlives this function.
        .on_press(move |s: &mut App, tx: &mut Tx| remove(s, tx, id))
        .build(k)
        .key(format!("chosen-remove-{id}"));
    row()
        .key(format!("chosen-person-{id}"))
        .role("listitem")
        .label(member.display_name.clone())
        .pl(5.0)
        .pr(3.0)
        .py(2.0)
        .gap(6.0)
        .center_y()
        .radius(k.radius.md)
        .fill(k.c.layer_02)
        .border(1.0, k.c.border_weak)
        .child(avatar::member(k, member, k.text_size(18.0).min(26.0)))
        .child(
            text(member.display_name.clone())
                .font(k.ty.small_medium)
                .color(k.c.text_base)
                .truncate()
                .max_w(k.text_size(NAME_WIDTH))
                .a11y_hidden(),
        )
        .child(button)
}
