//! Where a message is written.

use rune::{El, TextStyle, col, el, row, text};
use rune_kit::{Checkbox, Kit};

use crate::app::{App, Home, Place};
use crate::compose::ComposerTarget;
use crate::pages::schedule;
use crate::ui::{Ui, composer};

/// The field at the foot of a conversation, and who else is writing there.
pub fn view(app: &App, home: &Home, place: Place, ui: &mut Ui<'_>) -> El {
    let k = ui.k;
    let Some(channel) = home.store.channel(place.channel).map(|entry| &entry.channel) else { return el() };
    if channel.archived {
        return row()
            .key("composer")
            .w_full()
            .padding(20.0)
            .center()
            .child(text("This channel is archived, so nothing can be added to it.").font(k.ty.ui).color(k.c.text_muted));
    }
    let title = home.channel_title(channel);
    let placeholder = match (place.thread, channel.kind.is_direct()) {
        (Some(_), _) => "Reply…".to_owned(),
        (None, true) => format!("Message {title}"),
        (None, false) => format!("Message #{title}"),
    };
    let card = composer::channel_view(app, home, place, &placeholder, ui);
    let compact = ui.prefs.density == crate::preferences::Density::Compact;
    let mut stack = col().key(if place.thread.is_some() { "reply-composer" } else { "composer" }).w_full().px(20.0);
    if let Some(bar) = schedule::composer_bar(app, home, place, ui) {
        stack = stack.child(bar);
    }
    stack = stack.child(card);
    if place.thread.is_some() {
        let target_label = if channel.kind.is_direct() { format!("Also send to {title}") } else { format!("Also send to #{title}") };
        let checked = home.broadcast_places.contains(&place);
        let broadcast = row().w_full().pt(if compact { 4.0 } else { 8.0 }).px(4.0).center_y().child(
            Checkbox::new(checked)
                .label(target_label)
                .on_toggle(move |s: &mut App| s.toggle_broadcast(place))
                .build(k)
                .key("reply-broadcast"),
        );
        stack = stack.child(broadcast);
    }
    stack.child(typing(app, home, ui.k, place, compact))
}

/// The key of a place's field, for putting the caret in it.
#[must_use]
pub fn composer_key(place: Place) -> &'static str {
    composer::field_key(ComposerTarget::Place(place))
}

/// Who's writing, on a line that's always there so that nothing jumps.
fn typing(app: &App, home: &Home, k: &Kit, place: Place, compact: bool) -> El {
    let writers = home.store.typing(place.channel, place.thread, app.now);
    let names: Vec<&str> = writers.iter().map(|id| home.member_name(*id)).collect();
    row()
        .w_full()
        .h(k.text_size(if compact { 20.0 } else { 24.0 }))
        .px(4.0)
        .center_y()
        .live_region(rune::LiveRegion::Polite)
        .child(text(sentence(&names)).font(k.text(TextStyle::new(12.0, 450.0))).color(k.c.text_muted).truncate())
}

/// Formats `names` into a typing status line, collapsing three or more people.
fn sentence(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => format!("{one} is typing…"),
        [one, two] => format!("{one} and {two} are typing…"),
        _ => "Several people are typing…".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for typing indicator phrasing.

    use super::*;

    /// Checks empty, single, pair, and three-or-more writer lists.
    #[test]
    fn a_crowd_is_not_named() {
        assert_eq!(sentence(&[]), "");
        assert_eq!(sentence(&["Ada"]), "Ada is typing…");
        assert_eq!(sentence(&["Ada", "Bob"]), "Ada and Bob are typing…");
        assert_eq!(sentence(&["Ada", "Bob", "Cleo"]), "Several people are typing…");
    }
}
