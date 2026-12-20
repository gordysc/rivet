//! Choosing several people to write to or to add to a channel: what's chosen stays in view, a choice
//! empties the search, and Return chooses the first match.

use rivet::launch::{DEFAULT_SIZE, MIN_SIZE, SCENES, spec};
use rivet_core::channel::{Invite, OpenDirect};
use rivet_core::{MemberId, Method};
use rune::{App, Env, Key, KeyEvent, Mods, Runtime, TextEdit};

/// The search field of the "New message" dialog and of the step after a channel is made.
const DIALOG_FIELD: &str = "browse-first";
/// The search field of "Add people" in a channel's details.
const DETAILS_FIELD: &str = "details-add-people-search";

/// Opens one registered demo scene in a headless Rune runtime at `size`.
fn window(scene: &str, size: (f32, f32)) -> Runtime<rivet::app::App> {
    let (_, draw) = SCENES.iter().find(|(name, _)| *name == scene).expect("the scene exists");
    let mut runtime = App::new(spec()).headless_runtime(size, Env::new(true, 1.0));
    runtime.update(|s, _| draw(s));
    settle(&mut runtime);
    runtime.state.backend.clear_pending();
    runtime
}

/// Advances layout and animations until settled.
fn settle(runtime: &mut Runtime<rivet::app::App>) {
    runtime.frame(0.0);
    runtime.settle_all();
    runtime.frame(0.0);
}

/// Clicks the element keyed by `key` and settles the resulting frame.
fn press(runtime: &mut Runtime<rivet::app::App>, key: &str) {
    let (x, y) = runtime.find(key).unwrap_or_else(|| panic!("{key} is on the page"));
    runtime.pointer_move(x, y);
    runtime.pointer_down(x, y);
    runtime.pointer_up(x, y);
    settle(runtime);
}

/// Presses Return with the focus where it is, and settles the resulting frame.
fn enter(runtime: &mut Runtime<rivet::app::App>) {
    runtime.key(KeyEvent { key: Key::Enter, mods: Mods::default() });
    settle(runtime);
}

/// Returns whether the focus is in the field keyed by `key`.
///
/// The field's key is on its frame and the focus is on the input inside, so this looks at the path.
fn has_focus(runtime: &Runtime<rivet::app::App>, key: &str) -> bool {
    runtime.elements().into_iter().any(|element| element.focused && element.path.contains(key))
}

/// Returns the ID of the colleague called `name`.
fn person(runtime: &Runtime<rivet::app::App>, name: &str) -> MemberId {
    let home = runtime.state.home.as_ref().expect("signed in");
    home.store.members().find(|member| member.display_name == name).unwrap_or_else(|| panic!("{name} works here")).id
}

/// Types `name` in the search of a dialog that [`rivet::pages::browse`] draws, and focuses the field.
fn search_dialog(runtime: &mut Runtime<rivet::app::App>, name: &str) {
    runtime.update(|s, tx| {
        *s.browser.query_mut() = TextEdit::new(name);
        tx.focus(DIALOG_FIELD, false);
    });
    settle(runtime);
}

/// A search hides the rows of the people who are chosen, and their chips stay.
#[test]
fn chosen_people_stay_in_view_during_a_search() {
    for size in [DEFAULT_SIZE, MIN_SIZE] {
        let mut runtime = window("new-message", size);
        let (dev, luca) = (person(&runtime, "Dev"), person(&runtime, "Luca"));

        search_dialog(&mut runtime, "yuki");
        assert!(runtime.find(&format!("person-{dev}")).is_none(), "the search hides the row");
        assert!(runtime.find(&format!("chosen-person-{dev}")).is_some(), "the chip stays");
        assert!(runtime.find(&format!("chosen-person-{luca}")).is_some(), "the chip stays");
    }
}

/// The button on a chip takes that person out, and the field has the focus for the next name.
#[test]
fn a_chip_removes_its_person() {
    let mut runtime = window("new-message", DEFAULT_SIZE);
    let (dev, luca) = (person(&runtime, "Dev"), person(&runtime, "Luca"));

    press(&mut runtime, &format!("chosen-remove-{dev}"));
    assert_eq!(runtime.state.browser.chosen(), [luca]);
    assert!(runtime.find(&format!("chosen-person-{dev}")).is_none());
    assert!(has_focus(&runtime, DIALOG_FIELD));

    press(&mut runtime, &format!("chosen-remove-{luca}"));
    assert!(runtime.find("chosen-people").is_none(), "nobody is chosen, so there is no list of them");
}

/// A choice empties the search, and taking someone out of the list leaves the search alone.
#[test]
fn choosing_someone_empties_the_search() {
    let mut runtime = window("new-message", DEFAULT_SIZE);
    let yuki = person(&runtime, "Yuki");

    search_dialog(&mut runtime, "yuki");
    press(&mut runtime, &format!("person-{yuki}"));
    assert!(runtime.state.browser.chosen().contains(&yuki));
    assert_eq!(runtime.state.browser.query_mut().text, "");
    assert!(has_focus(&runtime, DIALOG_FIELD));

    search_dialog(&mut runtime, "yuki");
    press(&mut runtime, &format!("person-{yuki}"));
    assert!(!runtime.state.browser.chosen().contains(&yuki));
    assert_eq!(runtime.state.browser.query_mut().text, "yuki");
}

/// Return chooses the first match of a search, and opens the conversation once nothing is typed.
#[test]
fn return_chooses_the_first_match_and_then_writes() {
    let mut runtime = window("new-message", DEFAULT_SIZE);
    let (dev, luca, yuki) = (person(&runtime, "Dev"), person(&runtime, "Luca"), person(&runtime, "Yuki"));

    // A name that nobody has does nothing, and above all doesn't write to the others.
    search_dialog(&mut runtime, "nobody has this name");
    enter(&mut runtime);
    assert_eq!(runtime.state.browser.chosen(), [dev, luca]);
    assert_eq!(runtime.state.backend.pending_count(OpenDirect::NAME), 0);

    // Someone who is already chosen stays chosen.
    search_dialog(&mut runtime, "dev");
    enter(&mut runtime);
    assert_eq!(runtime.state.browser.chosen(), [dev, luca]);

    search_dialog(&mut runtime, "yuk");
    enter(&mut runtime);
    assert_eq!(runtime.state.browser.chosen(), [dev, luca, yuki]);
    assert_eq!(runtime.state.backend.pending_count(OpenDirect::NAME), 0);
    assert!(runtime.state.browser.query_mut().focused, "the next name can be typed at once");

    enter(&mut runtime);
    let call = runtime.state.backend.take_call(OpenDirect::NAME).expect("the conversation opens");
    assert_eq!(call.request["members"].as_array().expect("a list of members").len(), 3);
}

/// The step after a channel is made shows its choice, and Return works the same there.
#[test]
fn adding_people_to_a_new_channel_shows_who_is_chosen() {
    let mut runtime = window("create-add-people", DEFAULT_SIZE);
    let (dev, ingrid, yuki) = (person(&runtime, "Dev"), person(&runtime, "Ingrid"), person(&runtime, "Yuki"));
    assert!(runtime.find(&format!("chosen-person-{dev}")).is_some());

    press(&mut runtime, &format!("chosen-remove-{ingrid}"));
    search_dialog(&mut runtime, "yuki");
    enter(&mut runtime);
    assert_eq!(runtime.state.browser.chosen(), [dev, yuki]);
    assert_eq!(runtime.state.backend.pending_count(Invite::NAME), 0);

    enter(&mut runtime);
    assert!(runtime.state.backend.take_call(Invite::NAME).is_some(), "nothing is typed, so Return adds them");
}

/// "Add people" in a channel's details shows its choice, and Return works the same there.
#[test]
fn adding_people_in_channel_details_shows_who_is_chosen() {
    let mut runtime = window("details-add-members", DEFAULT_SIZE);
    let (dev, yuki, sam) = (person(&runtime, "Dev"), person(&runtime, "Yuki"), person(&runtime, "Sam"));
    assert!(runtime.find(&format!("chosen-person-{dev}")).is_some());

    press(&mut runtime, &format!("chosen-remove-{dev}"));
    assert!(has_focus(&runtime, DETAILS_FIELD));

    runtime.update(|s, tx| {
        s.details.adding_members.as_mut().expect("the picker is open").query = TextEdit::new("sam");
        tx.focus(DETAILS_FIELD, false);
    });
    settle(&mut runtime);
    enter(&mut runtime);
    let adding = runtime.state.details.adding_members.as_ref().expect("the picker stays open");
    assert_eq!(adding.chosen, [yuki, sam]);
    assert_eq!(adding.query.text, "");

    enter(&mut runtime);
    assert!(runtime.state.backend.take_call(Invite::NAME).is_some(), "nothing is typed, so Return adds them");
}
