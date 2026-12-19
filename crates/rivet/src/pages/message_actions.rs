//! Actions a person can take on a message: the action table, hover bar, context menu, reaction
//! picker, reaction tooltips, and optimistic API mutations.
//!
//! [`MESSAGE_ACTIONS`] is the single source of truth for every message action so hover bars,
//! context menus, keyboard shortcuts, and other views (such as issue #59) share the same labels,
//! icons, shortcuts, availability rules, and behaviour.

use jiff::SignedDuration;
use rivet_core::channel::{ChannelEntry, MarkUnread, Permissions};
use rivet_core::message::{Anchor, Delete, Message, MessageKind, React, Reaction};
use rivet_core::pins::{self, Pin};
use rivet_core::saved;
use rivet_core::workspace::Role;
use rivet_core::{EventSeq, MemberId, MessageId};
use rune::{El, Icon, Key, KeyEvent, TextEdit, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{Kit, Menu, MenuItem, Placement, TextInput, popover, scrim};

use crate::app::{App, Home, Place};
use crate::link::MessageLink;
use crate::pages::{remind, transcript};
use crate::shortcuts::{self, ShortcutId};
use crate::ui::dialogs::Confirm;
use crate::ui::{Ui, emoji, widgets};
use crate::{icons, theme};

/// Three quick reactions offered directly on every message's hover toolbar.
pub const QUICK_REACTIONS: [&str; 3] = ["+1", "heart", "tada"];

/// Default grid of frequently used reactions shown before the user filters by shortcode.
const DEFAULT_PICKER_EMOJIS: [&str; 24] = [
    "+1",
    "-1",
    "heart",
    "tada",
    "fire",
    "eyes",
    "rocket",
    "100",
    "white_check_mark",
    "sparkles",
    "clap",
    "raised_hands",
    "pray",
    "thinking",
    "joy",
    "smile",
    "wave",
    "ship",
    "bulb",
    "wrench",
    "warning",
    "x",
    "stopwatch",
    "speech_balloon",
];

/// Maximum emoji tiles displayed in the reaction picker grid at once.
const MAX_PICKER_RESULTS: usize = 24;

/// How long a jumped-to message stays highlighted after scrolling into view.
pub const JUMP_HIGHLIGHT_DURATION: SignedDuration = SignedDuration::from_secs(3);

/// Identifies one action in [`MESSAGE_ACTIONS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ActionId {
    /// Open the emoji reaction picker on this message.
    React,
    /// Open this message's thread in the right-hand pane.
    ReplyInThread,
    /// Save this message for later, or remove it from saved items.
    ToggleSave,
    /// Pin this message to its channel, or unpin it.
    TogglePin,
    /// Forward this message to another channel, direct message, or person.
    Forward,
    /// Set a personal reminder linked to this message.
    RemindMe,
    /// Copy a `rivet://` link to this message.
    CopyLink,
    /// Copy the message's plain text to the clipboard.
    CopyText,
    /// Mark the channel unread starting from this message.
    MarkUnread,
    /// Edit this message in place.
    Edit,
    /// Ask to confirm deleting this message.
    Delete,
}

/// Menu section grouping so context menus separate related actions with dividers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionGroup {
    /// React, reply, save, and pin.
    Engage,
    /// Copy link, copy text, and mark unread.
    Utility,
    /// Edit and delete.
    Manage,
}

/// Read-only context supplied to each action's label and availability rules.
///
/// Lifetime `'a` ties this context to the open [`Home`] and target [`Message`] for the current
/// frame or key press.
pub struct ActionContext<'a> {
    /// Open workspace state.
    pub home: &'a Home,
    /// Conversation showing the message (channel or thread).
    pub place: Place,
    /// Message being inspected.
    pub message: &'a Message,
}

impl ActionContext<'_> {
    /// Returns the open channel entry and membership for this message, if the reader is in it.
    #[must_use]
    pub fn channel_entry(&self) -> Option<&ChannelEntry> {
        self.home.store.channel(self.place.channel)
    }

    /// Computes what the reader may do in this message's channel.
    #[must_use]
    pub fn permissions(&self) -> Permissions {
        let me = self.home.store.me();
        self.channel_entry().map(|entry| Permissions::for_channel(me.role, me.id, &entry.channel, true)).unwrap_or_default()
    }

    /// Whether the signed-in reader wrote this message.
    #[must_use]
    pub fn is_mine(&self) -> bool {
        self.message.author == self.home.store.me().id
    }

    /// Whether this message is currently pinned in its channel.
    #[must_use]
    pub fn pin(&self) -> Option<&Pin> {
        self.home.store.pin_for(self.message.channel, self.message.id)
    }

    /// Whether this message is currently saved for later by the signed-in reader.
    #[must_use]
    pub fn is_saved(&self) -> bool {
        self.home.store.is_saved(self.message.id)
    }

    /// Whether this message can receive any message action at all.
    #[must_use]
    pub fn is_actionable(&self) -> bool {
        !self.message.deleted && self.message.kind == MessageKind::Text
    }
}

/// One entry in [`MESSAGE_ACTIONS`], describing a message action's UI, shortcut, and behaviour.
///
/// The keyboard binding itself lives in [`crate::shortcuts::SHORTCUTS`] under
/// [`ShortcutId::MessageAction`] so the context menu, tooltips, message list key handler, and
/// Preferences Keyboard shortcuts page all share one definition.
pub struct ActionSpec {
    /// Stable enum identifier.
    pub id: ActionId,
    /// Stable suffix used for element keys (such as `menu-{key_id}`).
    pub key_id: &'static str,
    /// Menu section group; group changes insert a separator.
    pub group: ActionGroup,
    /// Renders label and icon in danger ink when `true`.
    pub danger: bool,
    /// Dynamic label in sentence case (for example "Pin to channel" vs "Unpin from channel").
    pub label: fn(&ActionContext<'_>) -> &'static str,
    /// Icon drawn beside the action.
    pub icon: &'static Icon,
    /// Predicate matching server authorization rules for whether this action is offered.
    pub available: fn(&ActionContext<'_>) -> bool,
    /// Runs the action against `App` and the current Rune transaction `Tx`.
    pub run: fn(&mut App, Place, &Message, &mut Tx),
}

impl ActionSpec {
    /// Shortcut identifier in [`crate::shortcuts::SHORTCUTS`] for this action.
    #[must_use]
    pub const fn shortcut_id(&self) -> ShortcutId {
        ShortcutId::MessageAction(self.id)
    }

    /// Compact keycap hint derived from [`crate::shortcuts::SHORTCUTS`] for menus and tooltips.
    #[must_use]
    pub fn shortcut_hint(&self) -> String {
        shortcuts::hint(self.shortcut_id())
    }
}

/// Canonical table of every action a person can take on a message, in display order.
///
/// To add a new action (such as Forward or Remind me later), add a variant to [`ActionId`], one
/// [`ActionSpec`] entry here, and its matching [`ShortcutId::MessageAction`] entry in
/// [`crate::shortcuts::SHORTCUTS`]. Hover toolbars, context menus, keyboard shortcuts, and the
/// Preferences reference read from these tables automatically.
pub const MESSAGE_ACTIONS: &[ActionSpec] = &[
    ActionSpec {
        id: ActionId::React,
        key_id: "react",
        group: ActionGroup::Engage,
        danger: false,
        label: |_| "Add reaction",
        icon: &icons::SMILE,
        available: |ctx| ctx.is_actionable() && ctx.permissions().post,
        run: |app, place, message, tx| {
            app.open_reaction_picker(place, message.id, "message-react".to_owned(), tx);
        },
    },
    ActionSpec {
        id: ActionId::ReplyInThread,
        key_id: "reply",
        group: ActionGroup::Engage,
        danger: false,
        label: |_| "Reply in thread",
        icon: &icons::REPLY,
        available: |ctx| ctx.is_actionable() && ctx.place.thread.is_none() && ctx.permissions().post,
        run: |app, _, message, _| {
            // A broadcast reply shown in the main channel opens the thread it belongs to.
            app.open_thread(message.thread.unwrap_or(message.id));
        },
    },
    ActionSpec {
        id: ActionId::ToggleSave,
        key_id: "save",
        group: ActionGroup::Engage,
        danger: false,
        label: |ctx| if ctx.is_saved() { "Remove from saved" } else { "Save for later" },
        icon: &icons::BOOKMARK,
        available: |ctx| ctx.is_actionable(),
        run: |app, _, message, _| app.toggle_save(message),
    },
    ActionSpec {
        id: ActionId::TogglePin,
        key_id: "pin",
        group: ActionGroup::Engage,
        danger: false,
        label: |ctx| if ctx.pin().is_some() { "Unpin from channel" } else { "Pin to channel" },
        icon: &icons::PIN,
        available: can_toggle_pin,
        run: |app, _, message, _| app.toggle_pin(message),
    },
    ActionSpec {
        id: ActionId::Forward,
        key_id: "forward",
        group: ActionGroup::Engage,
        danger: false,
        label: |_| "Forward message",
        icon: &icons::FORWARD,
        available: |ctx| ctx.is_actionable(),
        run: |app, _, message, tx| app.open_forward_dialog(message, tx),
    },
    ActionSpec {
        id: ActionId::RemindMe,
        key_id: "remind",
        group: ActionGroup::Engage,
        danger: false,
        label: |_| "Remind me about this",
        icon: &icons::BELL,
        available: |ctx| ctx.is_actionable(),
        run: |app, _, message, tx| app.open_remind_message_dialog(message, tx),
    },
    ActionSpec {
        id: ActionId::CopyLink,
        key_id: "copy-link",
        group: ActionGroup::Utility,
        danger: false,
        label: |_| "Copy link",
        icon: &icons::LINK,
        available: |ctx| ctx.is_actionable(),
        run: |app, _, message, tx| app.copy_message_link(message, tx),
    },
    ActionSpec {
        id: ActionId::CopyText,
        key_id: "copy-text",
        group: ActionGroup::Utility,
        danger: false,
        label: |_| "Copy text",
        icon: &icons::COPY,
        available: |ctx| ctx.is_actionable(),
        run: |app, _, message, tx| app.copy_message_text(message, tx),
    },
    ActionSpec {
        id: ActionId::MarkUnread,
        key_id: "mark-unread",
        group: ActionGroup::Utility,
        danger: false,
        label: |_| "Mark unread",
        icon: &icons::MARK_UNREAD,
        available: |ctx| ctx.is_actionable() && ctx.channel_entry().is_some() && (ctx.message.thread.is_none() || ctx.message.broadcast),
        run: |app, _, message, _| app.mark_unread_from(message),
    },
    ActionSpec {
        id: ActionId::Edit,
        key_id: "edit",
        group: ActionGroup::Manage,
        danger: false,
        label: |_| "Edit message",
        icon: &icons::PENCIL,
        available: |ctx| ctx.is_actionable() && ctx.is_mine() && ctx.permissions().post,
        run: |app, place, message, tx| {
            app.start_editing(place, message);
            tx.focus_when_shown("edit-field", false);
        },
    },
    ActionSpec {
        id: ActionId::Delete,
        key_id: "delete",
        group: ActionGroup::Manage,
        danger: true,
        label: |_| "Delete message",
        icon: &icons::TRASH,
        available: can_delete,
        run: |app, _, message, _| app.ask_to_delete(message.id),
    },
];

/// Checks whether the signed-in reader may pin or unpin `ctx.message`, matching `rivet-server`'s
/// `pins::add` and `pins::remove` authorization rules.
fn can_toggle_pin(ctx: &ActionContext<'_>) -> bool {
    if !ctx.is_actionable() {
        return false;
    }
    let Some(entry) = ctx.channel_entry() else {
        return false;
    };
    if entry.channel.archived {
        return false;
    }
    let perms = ctx.permissions();
    match ctx.pin() {
        None => perms.post,
        Some(pin) => perms.edit_details || pin.pinned_by == ctx.home.store.me().id,
    }
}

/// Checks whether the signed-in reader may delete `ctx.message`, matching `rivet-server`'s
/// `messages::delete` authorization rules (own message or admin/owner, in an unarchived channel).
fn can_delete(ctx: &ActionContext<'_>) -> bool {
    if !ctx.is_actionable() {
        return false;
    }
    let Some(entry) = ctx.channel_entry() else {
        return false;
    };
    if entry.channel.archived {
        return false;
    }
    ctx.is_mine() || ctx.home.store.me().role >= Role::Admin
}

/// Looks up the [`ActionSpec`] in [`MESSAGE_ACTIONS`] for `id`.
///
/// # Panics
///
/// Panics if `id` is missing from [`MESSAGE_ACTIONS`], which is a compile-time programming error.
#[must_use]
pub fn spec(id: ActionId) -> &'static ActionSpec {
    MESSAGE_ACTIONS.iter().find(|entry| entry.id == id).expect("every ActionId exists in MESSAGE_ACTIONS")
}

/// Iterates lazily over the [`ActionSpec`] entries available for `ctx`.
pub fn available_actions<'a>(ctx: &'a ActionContext<'a>) -> impl Iterator<Item = &'static ActionSpec> + 'a {
    MESSAGE_ACTIONS.iter().filter(move |entry| (entry.available)(ctx))
}

/// Returns the first [`ActionSpec`] whose shortcut in [`crate::shortcuts::SHORTCUTS`] matches
/// `event`, if any.
#[must_use]
pub fn action_for_key(event: &KeyEvent) -> Option<&'static ActionSpec> {
    shortcuts::match_message_action(event).map(spec)
}

/// Where an open message context menu should anchor on screen.
#[derive(Clone, Debug, PartialEq)]
pub enum MenuAnchor {
    /// Opened by a secondary pointer press (right-click) at `(x, y)` in window points.
    Point(f32, f32),
    /// Opened from the hover toolbar's More button or keyboard context-menu shortcut.
    Toolbar,
}

/// State of an open message context menu.
#[derive(Clone, Debug, PartialEq)]
pub struct MessageMenu {
    /// Conversation holding the target message.
    pub place: Place,
    /// Target message ID.
    pub message: MessageId,
    /// Screen position or toolbar anchor for the menu surface.
    pub anchor: MenuAnchor,
}

/// State of an open emoji reaction picker popover.
#[derive(Clone, Debug)]
pub struct ReactionPicker {
    /// Conversation holding the target message.
    pub place: Place,
    /// Target message ID.
    pub message: MessageId,
    /// Key of the element the popover anchors to (such as `"message-react"` or `"msg-{id}"`).
    pub anchor_key: String,
    /// Live search input filtering emoji shortcodes.
    pub query: TextEdit,
}

/// Deferred jump to a message whose surrounding history page is still loading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JumpTarget {
    /// Conversation (channel or thread) that should display the target message.
    pub place: Place,
    /// Target message ID to scroll to and highlight once loaded.
    pub message: MessageId,
    /// History anchor to request (`Anchor::Around(seq)` or `Anchor::Latest`).
    pub anchor: Anchor,
    /// `true` once the jump's own history request has been sent; `false` while waiting for an
    /// earlier in-flight load for `place` to finish.
    pub requested: bool,
}

/// Formats the tooltip for a reaction pill, listing `"You"` first and collapsing large lists into
/// `"and N others"`.
#[must_use]
pub fn format_reaction_tooltip(home: &Home, reaction: &Reaction) -> String {
    format_reactor_names(&reaction.members, home.store.me().id, &reaction.emoji, |id| home.member_name(id))
}

/// Pure formatter behind [`format_reaction_tooltip`] so unit tests can verify every count case
/// directly.
fn format_reactor_names<'a>(members: &[MemberId], me: MemberId, emoji_name: &str, name_of: impl Fn(MemberId) -> &'a str) -> String {
    let mut ordered: Vec<&str> = Vec::with_capacity(members.len());
    if members.contains(&me) {
        ordered.push("You");
    }
    for &member in members {
        if member != me {
            ordered.push(name_of(member));
        }
    }
    let who = match ordered.as_slice() {
        [] => return format!(":{emoji_name}:"),
        [one] => (*one).to_owned(),
        [first, second] => format!("{first} and {second}"),
        [rest @ .., last] if ordered.len() <= 5 => {
            format!("{}, and {last}", rest.join(", "))
        }
        many => {
            // Show 4 names so the remainder is always at least 2 ("and 2 others", never "and 1 others").
            let remainder = many.len() - 4;
            format!("{}, and {remainder} others", many[..4].join(", "))
        }
    };
    format!("{who} reacted with :{emoji_name}:")
}

/// Draws the floating hover/focus toolbar pinned to the top-right corner of an actionable message.
#[must_use]
pub fn hover_bar(home: &Home, k: &Kit, place: Place, message: &Message) -> El {
    let ctx = ActionContext { home, place, message };
    if !ctx.is_actionable() {
        return el();
    }
    let mut bar = row()
        .key("actions")
        .role("toolbar")
        .label("Message actions")
        .padding(2.0)
        .gap(1.0)
        .center_y()
        .radius(k.radius.md)
        .fill(theme::tokens(k).raised)
        .border(1.0, k.c.border_base)
        .shadow(2.0, 8.0, k.c.black.alpha(0.10));

    let btn_size = k.text_size(28.0).min(36.0);
    let icon_size = k.text_size(15.0).min(20.0);
    if ctx.permissions().post {
        for name in QUICK_REACTIONS {
            let target = message.clone();
            bar = bar.child(
                row()
                    .key(name)
                    .size(btn_size, btn_size)
                    .radius(k.radius.sm)
                    .center()
                    .hover_fill(k.c.hover)
                    .role("button")
                    .label(format!("React with {name}"))
                    .help(format!("React with :{name}:"))
                    .focusable(true)
                    .on_press(move |s: &mut App| s.toggle_reaction(&target, name))
                    .child(text(emoji::glyph(name).unwrap_or(name)).font(k.text(TextStyle::new(15.0, 400.0))).a11y_hidden()),
            );
        }
        bar = bar.child(el().w(1.0).h(k.text_size(16.0).min(22.0)).mx(2.0).fill(k.c.border_weak));
    }

    let add_action = |mut bar: El, id: ActionId, button_key: &'static str, accent: bool| -> El {
        let entry = spec(id);
        if !(entry.available)(&ctx) {
            return bar;
        }
        let label = (entry.label)(&ctx);
        let hint = entry.shortcut_hint();
        let help = if hint.is_empty() { label.to_owned() } else { format!("{label} ({hint})") };
        let target = message.clone();
        let run = entry.run;
        let btn = if accent {
            row()
                .key(button_key)
                .size(btn_size, btn_size)
                .radius(k.radius.sm)
                .center()
                .fill(k.c.text_accent.alpha(0.14))
                .hover_fill(k.c.hover)
                .role("button")
                .label(label)
                .help(help)
                .focusable(true)
                .on_press(move |s: &mut App, tx: &mut Tx| run(s, place, &target, tx))
                .child(icon(entry.icon, icon_size).color(k.c.text_accent).a11y_hidden())
        } else {
            widgets::icon_button(k, entry.icon, &help, move |s: &mut App, tx: &mut Tx| run(s, place, &target, tx))
                .label(label)
                .key(button_key)
        };
        bar = bar.child(btn);
        bar
    };

    bar = add_action(bar, ActionId::React, "message-react", false);
    bar = add_action(bar, ActionId::ReplyInThread, "message-reply", false);
    bar = add_action(bar, ActionId::ToggleSave, "message-save", ctx.is_saved());
    bar = add_action(bar, ActionId::Edit, "message-edit", false);
    bar = add_action(bar, ActionId::Delete, "message-delete", false);

    // Always offer "More actions" when at least one action is available, using the key that
    // `Menu::new("message-menu")` anchors to automatically.
    let id = message.id;
    let more_hint = shortcuts::hint(ShortcutId::MessageMenu);
    let more_help = if more_hint.is_empty() { "More actions".to_owned() } else { format!("More actions ({more_hint})") };
    let more = widgets::icon_button(k, &icons::MORE, &more_help, move |s: &mut App| {
        s.open_message_menu(place, id, MenuAnchor::Toolbar);
    })
    .label("More actions")
    .key("message-menu-trigger");
    bar = bar.child(more);

    bar.pin(None, Some(-(btn_size * 0.5)), Some(20.0), None)
}

/// Mounts the open message context menu or reaction picker into `ui.layer`.
pub fn overlay(app: &App, home: &Home, ui: &mut Ui<'_>) {
    mount_context_menu(app, home, ui);
    mount_reaction_picker(home, ui);
}

/// Builds and mounts [`Home::message_menu`] in `ui.layer` when open.
fn mount_context_menu(app: &App, home: &Home, ui: &mut Ui<'_>) {
    let Some(open) = &home.message_menu else { return };
    let Some(message) = home.store.find_message(open.place.channel, open.place.thread, open.message) else { return };
    let ctx = ActionContext { home, place: open.place, message };
    let actions: Vec<&'static ActionSpec> = available_actions(&ctx).collect();
    if actions.is_empty() {
        return;
    }
    let place = open.place;
    let min_w = ui.k.text_size(224.0).min((ui.width - 32.0).max(200.0));
    let max_w = (ui.width - 32.0).max(240.0);
    let mut menu = Menu::new("message-menu")
        .label("Message actions")
        .open(true)
        .min_width(min_w)
        .max_width(max_w)
        .placement(Placement::BottomEnd)
        .focus_return(transcript::focus_key(place))
        .modal_secondary_repost(true)
        .on_close(|s: &mut App| s.close_message_menu());
    if let MenuAnchor::Point(x, y) = open.anchor {
        menu = menu.at(x, y);
    }

    let mut previous_group = None;
    let preview_count = message.previews.len() + home.store.expansions(message.id).len();
    let show_remove_preview = preview_count > 0 && crate::link_previews::can_remove_preview(home, message);
    let mut remove_preview_added = false;
    for entry in actions {
        if previous_group.is_some_and(|prev| prev != entry.group) {
            menu = menu.separator();
        }
        if show_remove_preview && !remove_preview_added && entry.group == ActionGroup::Manage && entry.id == ActionId::Delete {
            let channel = message.channel;
            let msg_id = message.id;
            let remove_label = if preview_count == 1 { "Remove preview" } else { "Remove previews" };
            menu = menu.item(MenuItem::new(remove_label).key("menu-remove-preview").icon(&icons::CLOSE).on_select_tx(
                move |s: &mut App, _: &mut Tx| {
                    s.close_message_menu();
                    s.remove_link_preview(channel, msg_id, None);
                },
            ));
            remove_preview_added = true;
        }
        previous_group = Some(entry.group);
        let label = (entry.label)(&ctx);
        let item = if entry.id == ActionId::RemindMe {
            let sub = remind::submenu_entries(app, message);
            let sub_open = home.later.remind_submenu_open;
            MenuItem::new(label).key(format!("menu-{}", entry.key_id)).icon(entry.icon).submenu(sub, sub_open).on_submenu(
                |s: &mut App, is_open| {
                    if let Some(home) = &mut s.home {
                        home.later.remind_submenu_open = is_open;
                    }
                },
            )
        } else {
            let target = message.clone();
            let run = entry.run;
            MenuItem::new(label)
                .key(format!("menu-{}", entry.key_id))
                .icon(entry.icon)
                .shortcut(entry.shortcut_hint())
                .danger(entry.danger)
                .on_select_tx(move |s: &mut App, tx: &mut Tx| {
                    s.close_message_menu();
                    run(s, place, &target, tx);
                })
        };
        menu = menu.item(item);
    }
    if show_remove_preview && !remove_preview_added {
        if previous_group.is_some_and(|prev| prev != ActionGroup::Manage) {
            menu = menu.separator();
        }
        let channel = message.channel;
        let msg_id = message.id;
        let remove_label = if preview_count == 1 { "Remove preview" } else { "Remove previews" };
        menu = menu.item(MenuItem::new(remove_label).key("menu-remove-preview").icon(&icons::CLOSE).on_select_tx(
            move |s: &mut App, _: &mut Tx| {
                s.close_message_menu();
                s.remove_link_preview(channel, msg_id, None);
            },
        ));
    }

    menu.build_overlay(ui.k, &mut ui.layer);
}

/// Builds and mounts [`Home::reaction_picker`] in `ui.layer` when open.
fn mount_reaction_picker(home: &Home, ui: &mut Ui<'_>) {
    let Some(picker) = &home.reaction_picker else { return };
    let Some(message) = home.store.find_message(picker.place.channel, picker.place.thread, picker.message) else { return };
    let k = ui.k;
    let me = home.store.me().id;
    let choices = matching_emojis(&picker.query.text);

    let search = TextInput::new(&picker.query)
        .label("Search emoji")
        .placeholder("Search emoji…")
        .width(None)
        .on_edit(App::reaction_picker_query_mut)
        .on_submit(|s: &mut App, _| s.reaction_picker_submit())
        .on_key_preview(|s: &mut App, event, tx| {
            if event.key == Key::Escape {
                return s.close_top(tx);
            }
            false
        })
        .build(k)
        .key("reaction-search");

    let tile_size = k.text_size(32.0).min(40.0);
    let tile_gap = 4.0;
    let grid = if choices.is_empty() {
        row().key("reaction-empty").w_full().py(18.0).center().child(text("No matching emoji").font(k.ty.ui).color(k.c.text_muted))
    } else {
        choices.into_iter().fold(row().w_full().gap(tile_gap).flex_wrap(), |grid, (shortcode, glyph)| {
            let mine = message.reactions.iter().any(|r| r.emoji == shortcode && r.members.contains(&me));
            let target = message.clone();
            let code_for_press = shortcode.clone();
            let mut tile = row()
                .key(format!("pick-emoji-{shortcode}"))
                .size(tile_size, tile_size)
                .radius(k.radius.sm)
                .center()
                .hover_fill(k.c.hover)
                .role("button")
                .label(format!("React with {shortcode}"))
                .help(format!(":{shortcode}:"))
                .focusable(true)
                .on_press(move |s: &mut App| {
                    s.toggle_reaction(&target, &code_for_press);
                    s.close_reaction_picker();
                })
                .child(text(glyph).font(k.text(TextStyle::new(18.0, 400.0))).a11y_hidden());
            if mine {
                tile = tile.fill(k.c.text_accent.alpha(0.14)).border(1.0, k.c.text_accent.alpha(0.55));
            }
            grid.child(tile)
        })
    };

    // 8 columns of `tile_size` + 7 gaps + 20pt horizontal padding gives a balanced 8×3 grid while
    // clamping cleanly inside narrow 860px windows at 150% text scale.
    let ideal_w = 8.0 * tile_size + 7.0 * tile_gap + 20.0;
    let picker_w = ideal_w.min((ui.width - 24.0).max(260.0));
    let content =
        col().key("reaction-picker").w(picker_w).padding(10.0).gap(8.0).role("dialog").label("Add reaction").child(search).child(grid);

    ui.layer.push(scrim("reaction-picker-scrim", |s: &mut App| s.close_reaction_picker()));
    let surface = popover::raised(k, content, k.radius.md);
    ui.layer.push(popover::anchored(k, surface, &picker.anchor_key, Placement::BottomEnd, 6.0));
}

/// Returns up to [`MAX_PICKER_RESULTS`] `(shortcode, glyph)` emoji pairs matching `query`.
fn matching_emojis(query: &str) -> Vec<(String, &'static str)> {
    let needle = query.trim().trim_matches(':').to_lowercase();
    if needle.is_empty() {
        return DEFAULT_PICKER_EMOJIS.iter().filter_map(|&code| emoji::glyph(code).map(|glyph| (code.to_owned(), glyph))).collect();
    }
    let mut ranked: Vec<(u8, usize, String, &'static str)> = Vec::new();
    for item in emojis::iter() {
        let best = item
            .shortcodes()
            .filter_map(|code| {
                let rank = if code == needle {
                    0
                } else if code.starts_with(&needle) {
                    1
                } else if code.contains(&needle) {
                    2
                } else {
                    return None;
                };
                Some((rank, code.len(), code))
            })
            .min();
        if let Some((rank, len, code)) = best {
            ranked.push((rank, len, code.to_owned(), item.as_str()));
        }
    }
    ranked.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    ranked.into_iter().take(MAX_PICKER_RESULTS).map(|(_, _, code, glyph)| (code, glyph)).collect()
}

impl App {
    /// Opens the message context menu for `(place, message)` at `anchor`.
    pub fn open_message_menu(&mut self, place: Place, message: MessageId, anchor: MenuAnchor) {
        self.profile.close_hover_card();
        self.close_group_card();
        let Some(home) = &mut self.home else { return };
        home.reaction_picker = None;
        home.later.remind_submenu_open = false;
        home.later.schedule_menu = None;
        home.message_menu = Some(MessageMenu { place, message, anchor });
    }

    /// Closes the open message context menu, if any.
    pub fn close_message_menu(&mut self) {
        if let Some(home) = &mut self.home {
            home.message_menu = None;
            home.later.remind_submenu_open = false;
        }
    }

    /// Opens the emoji reaction picker for `(place, message)` anchored to `anchor_key`.
    pub fn open_reaction_picker(&mut self, place: Place, message: MessageId, anchor_key: String, tx: &mut Tx) {
        self.profile.close_hover_card();
        self.close_group_card();
        let Some(home) = &mut self.home else { return };
        home.message_menu = None;
        let mut query = TextEdit::default();
        query.focused = true;
        home.reaction_picker = Some(ReactionPicker { place, message, anchor_key, query });
        tx.focus_when_shown("reaction-search", false);
    }

    /// Closes the open emoji reaction picker, if any.
    pub fn close_reaction_picker(&mut self) {
        if let Some(home) = &mut self.home {
            home.reaction_picker = None;
        }
    }

    /// Mutable access to the open reaction picker's search field.
    pub fn reaction_picker_query_mut(&mut self) -> &mut TextEdit {
        self.home.as_mut().and_then(|home| home.reaction_picker.as_mut()).map_or(&mut self.stray, |picker| &mut picker.query)
    }

    /// Applies the first matching emoji when pressing Return in the reaction picker search input.
    pub fn reaction_picker_submit(&mut self) {
        let pick = self.home.as_ref().and_then(|home| {
            let picker = home.reaction_picker.as_ref()?;
            let message = home.store.find_message(picker.place.channel, picker.place.thread, picker.message)?.clone();
            let (shortcode, _) = matching_emojis(&picker.query.text).into_iter().next()?;
            Some((message, shortcode))
        });
        if let Some((message, shortcode)) = pick {
            self.toggle_reaction(&message, &shortcode);
            self.close_reaction_picker();
        }
    }

    /// Toggles the "Also send to #channel" checkbox for a thread reply composer.
    pub fn toggle_broadcast(&mut self, place: Place) {
        if place.thread.is_none() {
            return;
        }
        let Some(home) = &mut self.home else { return };
        if !home.broadcast_places.remove(&place) {
            home.broadcast_places.insert(place);
        }
    }

    /// Optimistically adds or removes the reader's reaction on `message`, settling on success or
    /// removing only this pending change with a notice if the server refuses.
    pub fn toggle_reaction(&mut self, message: &Message, emoji_name: &str) {
        let Some(home) = &mut self.home else { return };
        let me = home.store.me().id;
        let current = home
            .store
            .find_message(message.channel, message.thread, message.id)
            .or_else(|| home.store.find_message(message.channel, None, message.id))
            .unwrap_or(message);
        let on = !current.reactions.iter().any(|reaction| reaction.emoji == emoji_name && reaction.members.contains(&me));
        let pending_id = home.store.begin_reaction(message.channel, message.id, emoji_name, on);
        self.backend.call(React { message: message.id, emoji: emoji_name.to_owned(), on }, move |app, answer| match answer {
            Ok(_) => {
                if let Some(home) = &mut app.home {
                    home.store.finish_reaction(pending_id);
                }
            }
            Err(error) => {
                if let Some(home) = &mut app.home {
                    home.store.fail_pending(pending_id);
                }
                app.toast_error(error.message);
            }
        });
        self.changed();
    }

    /// Optimistically saves `message` for later or removes it from saved items, settling on
    /// success or removing only this pending change with a notice if the server refuses.
    pub fn toggle_save(&mut self, message: &Message) {
        let now = self.now;
        let Some(home) = &mut self.home else { return };
        if home.store.is_saved(message.id) {
            let pending_id = home.store.begin_unsave(message.id);
            self.backend.call(saved::Remove { message: message.id }, move |app, answer| match answer {
                Ok(_) => {
                    if let Some(home) = &mut app.home {
                        home.store.finish_unsave(pending_id);
                    }
                }
                Err(error) => {
                    if let Some(home) = &mut app.home {
                        home.store.fail_pending(pending_id);
                    }
                    app.toast_error(error.message);
                }
            });
        } else {
            let pending_id = home.store.begin_save(message.clone(), now);
            self.backend.call(saved::Save { message: message.id, due_at: None }, move |app, answer| match answer {
                Ok(item) => {
                    if let Some(home) = &mut app.home {
                        home.store.finish_save(pending_id, item);
                    }
                }
                Err(error) => {
                    if let Some(home) = &mut app.home {
                        home.store.fail_pending(pending_id);
                    }
                    app.toast_error(error.message);
                }
            });
        }
        self.changed();
    }

    /// Optimistically pins or unpins `message` in its channel, settling on success or removing
    /// only this pending change with a notice if the server refuses.
    pub fn toggle_pin(&mut self, message: &Message) {
        let now = self.now;
        let Some(home) = &mut self.home else { return };
        if home.store.pin_for(message.channel, message.id).is_some() {
            let pending_id = home.store.begin_unpin(message.channel, message.id);
            self.backend.call(pins::Remove { message: message.id }, move |app, answer| match answer {
                Ok(_) => {
                    if let Some(home) = &mut app.home {
                        home.store.finish_unpin(pending_id);
                    }
                }
                Err(error) => {
                    if let Some(home) = &mut app.home {
                        home.store.fail_pending(pending_id);
                    }
                    app.toast_error(error.message);
                }
            });
        } else {
            let pending_id = home.store.begin_pin(message.clone(), now);
            self.backend.call(pins::Add { message: message.id }, move |app, answer| match answer {
                Ok(pin) => {
                    if let Some(home) = &mut app.home {
                        home.store.finish_pin(pending_id, pin);
                    }
                }
                Err(error) => {
                    if let Some(home) = &mut app.home {
                        home.store.fail_pending(pending_id);
                    }
                    app.toast_error(error.message);
                }
            });
        }
        self.changed();
    }

    /// Optimistically marks the channel unread starting from `message`, settling on success or
    /// removing only this pending change with a notice if the server refuses.
    pub fn mark_unread_from(&mut self, message: &Message) {
        let Some(home) = &mut self.home else { return };
        let channel = message.channel;
        let target = EventSeq(message.seq.0.saturating_sub(1));
        let Some(pending_id) = home.store.begin_mark_unread(channel, target) else { return };
        home.read_told.remove(&channel);
        home.begin_manual_unread(channel, pending_id, target);
        self.backend.call(MarkUnread { message: message.id }, move |app, answer| match answer {
            Ok(membership) => {
                if let Some(home) = &mut app.home {
                    let accepted = home.store.finish_mark_unread(pending_id, membership);
                    home.finish_manual_unread(channel, pending_id, accepted);
                }
            }
            Err(error) => {
                if let Some(home) = &mut app.home {
                    home.store.fail_pending(pending_id);
                    home.fail_manual_unread(channel, pending_id);
                }
                app.toast_error(error.message);
            }
        });
        self.changed();
    }

    /// Asks for confirmation before optimistically deleting `message`.
    pub fn ask_to_delete(&mut self, message: MessageId) {
        self.confirm =
            Some(Confirm::new("Delete this message?", "It's deleted for everyone, and can't be brought back.", "Delete", move |app| {
                let pending_id = if let Some(home) = &mut app.home {
                    if home.editing.as_ref().is_some_and(|e| e.message == message) {
                        home.editing = None;
                    }
                    // Locate the message's channel across loaded timelines so deletion updates
                    // immediately even when invoked from a thread or another view.
                    let channel = find_channel_for_message(home, message);
                    channel.and_then(|ch| home.store.begin_delete(ch, message))
                } else {
                    None
                };
                app.backend.call(Delete { message }, move |app, answer| match answer {
                    Ok(_) => {
                        if let (Some(home), Some(pending_id)) = (&mut app.home, pending_id) {
                            home.store.finish_delete(pending_id);
                        }
                    }
                    Err(error) => {
                        if let (Some(home), Some(pending_id)) = (&mut app.home, pending_id) {
                            home.store.fail_pending(pending_id);
                        }
                        app.toast_error(error.message);
                    }
                });
            }));
    }

    /// Copies a `rivet://` link to `message` into the clipboard and confirms with a toast.
    pub fn copy_message_link(&mut self, message: &Message, tx: &mut Tx) {
        let Some(home) = &self.home else { return };
        let url = MessageLink::for_message(home.store.workspace().id, message).to_url_string();
        tx.copy(&url);
        self.toast("Link copied.");
    }

    /// Copies the plain-text form of `message` into the clipboard and confirms with a toast.
    pub fn copy_message_text(&mut self, message: &Message, tx: &mut Tx) {
        let Some(home) = &self.home else { return };
        let plain = home.plain(&message.text);
        tx.copy(&plain);
        self.toast("Message text copied.");
    }

    /// Jumps to a `rivet://` message link inside the open workspace: opens the channel (and thread
    /// if the target is a reply), loads history around the message when needed, scrolls to it, and
    /// highlights it momentarily.
    ///
    /// Also works for an unjoined public channel already entered into read-only preview mode via
    /// [`App::preview_channel`].
    pub fn open_message_link(&mut self, link: MessageLink, tx: &mut Tx) {
        self.open_message_link_opt(link, Some(tx));
    }

    /// Shared implementation of [`Self::open_message_link`] that also works without an active Rune
    /// [`Tx`] (for example when finishing a cross-workspace jump after a notification click).
    pub(crate) fn open_message_link_opt(&mut self, link: MessageLink, tx: Option<&mut Tx>) {
        let now = self.now;
        let Some(home) = &self.home else { return };
        if link.workspace != home.store.workspace().id {
            self.toast_error("That link is for another workspace.");
            return;
        }
        let joined = home.store.channel(link.channel).is_some();
        let previewing = home.previewing.as_ref().is_some_and(|ch| ch.id == link.channel);
        if !joined && !previewing {
            self.toast_error("Join that channel first to open the linked message.");
            return;
        }

        let target_place = Place { channel: link.channel, thread: link.thread };
        let anchor = link.seq.map_or(Anchor::Latest, Anchor::Around);
        let already_loaded = home.store.find_message(target_place.channel, target_place.thread, link.message).is_some();
        if !already_loaded && let Some(home) = &mut self.home {
            // Set `pending_jump` before opening the channel/thread so `load_if_empty` does not
            // preempt `Anchor::Around` with an `Anchor::Latest` request.
            home.pending_jump = Some(JumpTarget { place: target_place, message: link.message, anchor, requested: false });
        }

        // Open the channel first (and the thread pane when the linked message is a reply).
        if joined {
            self.open_channel(link.channel);
        }
        if let Some(root) = link.thread {
            self.open_thread(root);
        }

        if already_loaded {
            if let Some(home) = &mut self.home {
                home.pending_jump = None;
                if let Some(tr) = home.transcript_at(target_place) {
                    let until = now.saturating_add(JUMP_HIGHLIGHT_DURATION).unwrap_or(jiff::Timestamp::MAX);
                    tr.highlight_message(link.message, until);
                    tr.request_scroll_to(link.message);
                }
            }
            if let Some(tx) = tx {
                tx.scroll_center_in(transcript::list_key(target_place), transcript::row_dom_key(link.message));
            }
            self.changed();
            return;
        }

        // Load history around the message's sequence number (or Latest if the link omitted `seq`).
        // If `target_place` is already loading another page, `load` returns `false` and
        // `complete_jump_if_ready` will dispatch `anchor` as soon as the running load finishes.
        if self.load(target_place, anchor)
            && let Some(jump) = self.home.as_mut().and_then(|home| home.pending_jump.as_mut())
            && jump.place == target_place
            && jump.message == link.message
        {
            jump.requested = true;
        }
    }

    /// Checks whether a pending message jump can complete after `place` finished loading a page,
    /// or dispatches its queued `Anchor::Around` load if an earlier request just ended.
    pub(crate) fn complete_jump_if_ready(&mut self, place: Place, failed: bool) {
        let now = self.now;
        let target = self.home.as_ref().and_then(|home| home.pending_jump).filter(|jump| jump.place == place);
        let Some(jump) = target else { return };
        let found =
            self.home.as_ref().is_some_and(|home| home.store.find_message(jump.place.channel, jump.place.thread, jump.message).is_some());
        if found {
            if let Some(home) = &mut self.home {
                home.pending_jump = None;
                if let Some(tr) = home.transcript_at(jump.place) {
                    let until = now.saturating_add(JUMP_HIGHLIGHT_DURATION).unwrap_or(jiff::Timestamp::MAX);
                    tr.highlight_message(jump.message, until);
                    tr.request_scroll_to(jump.message);
                }
            }
            return;
        }
        if !jump.requested {
            // An earlier history load for `place` just finished without containing the target;
            // now dispatch the queued jump request around `jump.anchor`.
            if self.load(jump.place, jump.anchor)
                && let Some(pending) = self.home.as_mut().and_then(|home| home.pending_jump.as_mut())
                && pending.place == jump.place
                && pending.message == jump.message
            {
                pending.requested = true;
            }
            return;
        }
        if let Some(home) = &mut self.home {
            home.pending_jump = None;
        }
        if !failed {
            self.toast_error("That message couldn't be found.");
        }
    }
}

/// Finds the channel containing a loaded confirmed `message` across open timelines and threads.
fn find_channel_for_message(home: &Home, message: MessageId) -> Option<rivet_core::ChannelId> {
    for entry in home.store.channels() {
        let channel = entry.channel.id;
        if home.store.find_message(channel, None, message).is_some() {
            return Some(channel);
        }
    }
    if let Some(place) = home.thread.as_ref().and_then(transcript::Transcript::place)
        && home.store.find_message(place.channel, place.thread, message).is_some()
    {
        return Some(place.channel);
    }
    None
}

#[cfg(test)]
mod tests {
    //! Unit tests for reaction tooltip phrasing, shortcut matching, and picker search.

    use rune::Mods;

    use super::*;

    /// Checks that `"You"` always appears first and large lists collapse into `"and N others"`.
    #[test]
    fn reaction_tooltip_puts_you_first_and_collapses_crowds() {
        let ids: Vec<MemberId> = (0..8).map(|_| MemberId::new()).collect();
        let labels = ["Ada", "Bob", "Cleo", "Dev", "Eli", "Fay", "Gus", "Hana"];
        let name = |id: MemberId| ids.iter().position(|x| *x == id).map_or("Someone", |i| labels[i]);
        let me = ids[2]; // Cleo

        assert_eq!(format_reactor_names(&[me], me, "heart", name), "You reacted with :heart:");
        assert_eq!(format_reactor_names(&[ids[0], me], me, "heart", name), "You and Ada reacted with :heart:");
        assert_eq!(format_reactor_names(&[ids[0], ids[1], me], me, "+1", name), "You, Ada, and Bob reacted with :+1:");
        assert_eq!(
            format_reactor_names(&[ids[0], ids[1], ids[3], ids[4], me], me, "tada", name),
            "You, Ada, Bob, Dev, and Eli reacted with :tada:"
        );
        assert_eq!(
            format_reactor_names(&[ids[0], ids[1], ids[3], ids[4], ids[5], me], me, "tada", name),
            "You, Ada, Bob, Dev, and 2 others reacted with :tada:"
        );
        assert_eq!(format_reactor_names(&ids, me, "tada", name), "You, Ada, Bob, Dev, and 4 others reacted with :tada:");
        assert_eq!(format_reactor_names(&[ids[0], ids[1]], me, "fire", name), "Ada and Bob reacted with :fire:");
    }

    /// Checks that single-key shortcuts match plain letters and Delete, but ignore modified chords.
    #[test]
    fn action_keys_match_unmodified_shortcuts_only() {
        let plain = |ch: &str| KeyEvent { key: Key::Text(ch.into()), mods: Mods::NONE };
        assert_eq!(action_for_key(&plain("e")).map(|s| s.id), Some(ActionId::Edit));
        assert_eq!(action_for_key(&plain("R")).map(|s| s.id), Some(ActionId::React));
        assert_eq!(action_for_key(&plain("t")).map(|s| s.id), Some(ActionId::ReplyInThread));
        assert_eq!(action_for_key(&plain("a")).map(|s| s.id), Some(ActionId::ToggleSave));
        assert_eq!(action_for_key(&plain("p")).map(|s| s.id), Some(ActionId::TogglePin));
        assert_eq!(action_for_key(&plain("u")).map(|s| s.id), Some(ActionId::MarkUnread));
        assert_eq!(action_for_key(&plain("l")).map(|s| s.id), Some(ActionId::CopyLink));
        assert_eq!(action_for_key(&plain("c")).map(|s| s.id), Some(ActionId::CopyText));
        assert_eq!(action_for_key(&KeyEvent { key: Key::Delete, mods: Mods::NONE }).map(|s| s.id), Some(ActionId::Delete));
        assert_eq!(action_for_key(&KeyEvent { key: Key::Backspace, mods: Mods::NONE }).map(|s| s.id), Some(ActionId::Delete));

        // Modified chords (such as Cmd/Ctrl+C for copying selected text) must never trigger.
        let cmd_c = KeyEvent { key: Key::Text("c".into()), mods: Mods { cmd: true, ..Mods::NONE } };
        assert!(action_for_key(&cmd_c).is_none());
        let ctrl_r = KeyEvent { key: Key::Text("r".into()), mods: Mods { ctrl: true, ..Mods::NONE } };
        assert!(action_for_key(&ctrl_r).is_none());
    }

    /// Checks that the reaction picker returns defaults when empty and filters by shortcode.
    #[test]
    fn reaction_picker_lists_defaults_and_filters_shortcodes() {
        let defaults = matching_emojis("");
        assert_eq!(defaults.len(), DEFAULT_PICKER_EMOJIS.len());
        let filtered = matching_emojis("tada");
        assert!(filtered.first().is_some_and(|(code, _)| code == "tada"));
        assert!(matching_emojis("not_a_real_emoji_xyz").is_empty());
    }
}
