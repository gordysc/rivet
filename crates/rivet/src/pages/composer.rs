//! Where a message is written.

use rune::{El, TextEdit, TextStyle, col, el, icon, row, text};
use rune_kit::{Kit, TextArea};

use crate::app::{App, Home, Place};
use crate::ui::Ui;
use crate::{icons, theme};

/// The field at the foot of a conversation, and who else is writing there.
pub fn view(app: &App, home: &Home, place: Place, ui: &Ui<'_>) -> El {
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
    // Keep a local default `TextEdit` so `draft` can borrow it when no draft exists yet.
    let empty = TextEdit::default();
    let draft = home.drafts.get(&place).unwrap_or(&empty);
    let ready = !draft.text.trim().is_empty();
    let field = TextArea::new(draft)
        .label(&placeholder)
        .placeholder(&placeholder)
        .width(None)
        .plain()
        .auto_grow(1, 10)
        .on_edit(move |s: &mut App| s.draft(place))
        .on_change(move |s: &mut App, _| s.typed(place))
        .on_submit(move |s: &mut App, _| s.send(place))
        .on_key_preview(move |s: &mut App, event, _| {
            // The field would otherwise take Escape to let go of the caret.
            let close = event.key == rune::Key::Escape && place.thread.is_some();
            if close {
                s.close_thread();
            }
            close
        })
        .build(k)
        .key(composer_key(place));
    let send = row()
        .key("send")
        .size(30.0, 30.0)
        .radius(k.radius.md)
        .center()
        .fill(if ready { theme::tokens(k).copper } else { k.c.layer_02 })
        .role("button")
        .label("Send")
        .help("Send")
        .on_press(move |s: &mut App| s.send(place))
        .child(icon(&icons::SEND, 15.0).color(if ready { k.c.white } else { k.c.icon_faint }));
    col()
        .key("composer")
        .w_full()
        .px(20.0)
        .child(
            row()
                .w_full()
                .px(6.0)
                .py(5.0)
                .gap(6.0)
                .items_end()
                .radius(k.radius.lg)
                .fill(k.c.bg_base)
                .border(1.0, k.c.border_strong)
                // Writing is what people do here most of the time, so it doesn't shout.
                .focus_within_ring(1.0, 0.0, k.c.text_accent.alpha(0.55))
                .child(field.grow(1.0).min_w(0.0))
                .child(send),
        )
        .child(typing(app, home, k, place))
}

/// The key of a place's field, for putting the caret in it.
#[must_use]
pub fn composer_key(place: Place) -> &'static str {
    if place.thread.is_some() { "reply-field" } else { "message-field" }
}

/// Who's writing, on a line that's always there so that nothing jumps.
fn typing(app: &App, home: &Home, k: &Kit, place: Place) -> El {
    let writers = home.store.typing(place.channel, place.thread, app.now);
    let names: Vec<&str> = writers.iter().map(|id| home.member_name(*id)).collect();
    row()
        .w_full()
        .h(24.0)
        .px(4.0)
        .center_y()
        .child(text(sentence(&names)).font(TextStyle::new(12.0, 450.0)).color(k.c.text_muted).truncate())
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
