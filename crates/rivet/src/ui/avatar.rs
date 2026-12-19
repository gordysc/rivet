//! Faces: a person's initials on their colour, and whether they're here.

use rivet_core::workspace::Member;
use rune::{El, TextStyle, el, row, text};
use rune_kit::Kit;
use uuid::Uuid;

use crate::theme;

/// The first letters of up to two words of a name, for a face without a picture.
#[must_use]
pub fn initials(name: &str) -> String {
    let mut words = name.split_whitespace().filter_map(|word| word.chars().find(|c| c.is_alphanumeric()));
    // `next` and `next_back` take the first and last words from both ends without allocating a `Vec`.
    let first = words.next();
    let last = words.next_back();
    // `Option::into_iter` yields zero or one `char`, so `chain` joins both cleanly.
    first.into_iter().chain(last).flat_map(char::to_uppercase).collect()
}

/// A square `size` points wide with `name`'s initials, in the colour `id` always has.
#[must_use]
pub fn tile(k: &Kit, id: Uuid, name: &str, size: f32) -> El {
    // Two letters need room that small faces don't have.
    let letters: String = if size < 28.0 { initials(name).chars().take(1).collect() } else { initials(name) };
    row()
        .size(size, size)
        .radius((size * 0.24).round())
        .center()
        .fill(theme::person_colour(k, id))
        .child(text(letters).font(TextStyle::new((size * 0.40).round(), 600.0)).color(k.c.white))
        .a11y_hidden()
}

/// A member's face.
#[must_use]
pub fn member(k: &Kit, member: &Member, size: f32) -> El {
    tile(k, member.id.0, &member.display_name, size)
}

/// Whether someone is here: a filled dot if so, a ring if not.
#[must_use]
pub fn presence(k: &Kit, active: bool) -> El {
    let dot = el().size(8.0, 8.0).radius(4.0).label(if active { "Active" } else { "Away" });
    if active { dot.fill(theme::tokens(k).present) } else { dot.border(1.5, k.c.icon_muted) }
}

#[cfg(test)]
mod tests {
    //! Unit tests for extracting avatar initials.

    use super::*;

    /// Checks multi-word, single-word, punctuated, blank, and emoji-only names.
    #[test]
    fn initials_take_the_first_and_last_word() {
        for (name, want) in
            [("Ada Lovelace", "AL"), ("grace", "G"), ("Mary Ann von Trapp", "MT"), ("(Bot) 7", "B7"), ("  ", ""), ("🎉", "")]
        {
            assert_eq!(initials(name), want, "{name:?}");
        }
    }
}
