//! Every keyboard shortcut in Rivet, defined in one table that drives both key handling and the
//! Keyboard shortcuts reference in Preferences.

use rune::{Chord, ChordKey, ChordMod, Key, KeyEvent};

use crate::compose::Format;
use crate::pages::message_actions::ActionId;

/// Section heading grouping related shortcuts in the Preferences reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Group {
    /// Moving across channels, panes, and dialogs.
    Navigation,
    /// Writing and navigating conversations.
    Conversation,
    /// Acting on a selected message when the message list has focus.
    Messages,
    /// Formatting messages in the composer.
    Formatting,
    /// Preferences, sidebar, and text scale.
    View,
}

impl Group {
    /// Every group in display order.
    pub const ALL: [Self; 5] = [Self::Navigation, Self::Conversation, Self::Messages, Self::Formatting, Self::View];

    /// Plain heading shown above this group in Preferences.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Navigation => "Navigation",
            Self::Conversation => "Conversation",
            Self::Messages => "Messages",
            Self::Formatting => "Formatting",
            Self::View => "View",
        }
    }
}

/// Identifies each shortcut in [`SHORTCUTS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShortcutId {
    /// Opens the quick switcher (`Ctrl+K` / `Cmd+K`).
    QuickSwitcher,
    /// Searches messages in the current conversation (`Ctrl+F` / `Cmd+F`).
    SearchConversation,
    /// Opens the channel browser (`Ctrl+Shift+L` / `Cmd+Shift+L`).
    ChannelBrowser,
    /// Opens the people directory (`Ctrl+Shift+E` / `Cmd+Shift+E`).
    PeopleDirectory,
    /// Opens the workspace file browser (`Ctrl+Shift+F` / `Cmd+Shift+F`).
    FileBrowser,
    /// Opens the Activity feed (`Ctrl+Shift+M` / `Cmd+Shift+M`).
    Activity,
    /// Opens followed Threads (`Ctrl+Shift+T` / `Cmd+Shift+T`).
    Threads,
    /// Moves to the previous channel in sidebar order.
    PreviousChannel,
    /// Moves to the next channel in sidebar order.
    NextChannel,
    /// Moves to the previous unread channel in sidebar order.
    PreviousUnread,
    /// Moves to the next unread channel in sidebar order.
    NextUnread,
    /// Cycles focus forward between sidebar, conversation, and thread.
    NextPane,
    /// Cycles focus backward between sidebar, conversation, and thread.
    PreviousPane,
    /// Moves keyboard focus to the next interactive control.
    FocusNext,
    /// Moves keyboard focus to the previous interactive control.
    FocusPrevious,
    /// Moves between items inside a focused list, menu, or message list.
    ListNavigate,
    /// Moves the focused conversation or custom section up in the sidebar.
    MoveSidebarItemUp,
    /// Moves the focused conversation or custom section down in the sidebar.
    MoveSidebarItemDown,
    /// Opens channel details for the active channel.
    ChannelDetails,
    /// Closes the topmost open menu, dialog, editor, or pane.
    CloseTop,
    /// Opens the status dialog to set or clear the current member's status.
    SetStatus,
    /// Sends the current draft in a focused composer.
    SendMessage,
    /// Inserts a newline in a focused composer without sending.
    NewLine,
    /// Opens inline editing for the reader's last message when the composer is empty.
    EditLastMessage,
    /// Runs one action from [`crate::pages::message_actions::MESSAGE_ACTIONS`] on the selected
    /// message when the message list has focus.
    MessageAction(ActionId),
    /// Opens the context menu on the selected message when the message list has focus.
    MessageMenu,
    /// Opens the system file dialog to attach files to the active composer.
    AttachFiles,
    /// Applies or toggles a composer formatting action.
    Format(Format),
    /// Opens the Preferences dialog.
    OpenPreferences,
    /// Shows or hides the channel sidebar.
    ToggleSidebar,
    /// Increases text size by one step.
    TextLarger,
    /// Decreases text size by one step.
    TextSmaller,
    /// Resets text size to 100%.
    TextReset,
}

/// Who handles the key event for a [`Shortcut`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handler {
    /// Handled by Rivet's key dispatcher anywhere in the app.
    Global,
    /// Handled by Rivet's key dispatcher while a workspace is open.
    Workspace,
    /// Handled by the focused message composer (`ui/composer.rs` and `compose.rs`).
    Composer,
    /// Handled by a focused conversation row or custom section header in the sidebar.
    Sidebar,
    /// Handled by the focused message list (`pages/transcript.rs` and `pages/message_actions.rs`).
    MessageList,
    /// Handled natively by Rune's focus engine or the focused text field.
    BuiltIn,
}

/// Primary key component of a [`ChordSpec`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeySpec {
    /// Command character such as `'k'`, `','`, `'-'`, or `'0'`.
    Char(char),
    /// Plus or equals key, matching both `Command('+')` and `Command('=')`.
    Plus,
    /// Up arrow key.
    Up,
    /// Down arrow key.
    Down,
    /// Up or Down arrow keys (documentation entry for list navigation).
    UpDown,
    /// Function key (`F1`–`F24`).
    Function(u8),
    /// Escape key.
    Escape,
    /// Tab key.
    Tab,
    /// Enter / Return key.
    Enter,
    /// Delete or Backspace key.
    Delete,
    /// Context menu (Application) key or Shift+F10.
    ContextMenu,
}

/// Platform-aware modifier and key combination for one shortcut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChordSpec {
    /// Uses Command (`⌘`) on macOS and Control (`Ctrl`) on Linux and Windows.
    pub command: bool,
    /// Requires the Shift modifier.
    pub shift: bool,
    /// Requires Alt (Option on macOS).
    pub alt: bool,
    /// The primary key.
    pub key: KeySpec,
}

impl ChordSpec {
    /// Checks whether `event` matches this chord.
    ///
    /// For [`KeySpec::Plus`], Shift is ignored because US layouts require Shift to type `+`
    /// while unshifted `=` sits on the same key.
    #[must_use]
    pub fn matches(self, event: &KeyEvent) -> bool {
        let m = event.mods;
        if self.command {
            if m.alt != self.alt {
                return false;
            }
            // On macOS, reject an extra Control key unless this chord is not a plain command.
            if cfg!(target_os = "macos") && m.ctrl {
                return false;
            }
            let primary = if cfg!(target_os = "macos") { m.cmd && !m.ctrl } else { (m.cmd || m.ctrl) && !m.logo };
            return match self.key {
                KeySpec::Plus => event.is_command('+') || event.is_command('='),
                KeySpec::Char(c) => m.shift == self.shift && event.is_command(c),
                KeySpec::Up => primary && m.shift == self.shift && event.key == Key::Up,
                KeySpec::Down => primary && m.shift == self.shift && event.key == Key::Down,
                _ => false,
            };
        }
        // Reject primary modifiers on non-command chords so Ctrl/Cmd chords do not collide.
        if m.cmd || m.ctrl || m.logo {
            return false;
        }
        if m.alt != self.alt {
            return false;
        }
        match self.key {
            KeySpec::Char(expected) => match &event.key {
                Key::Text(typed) => {
                    // Match a single unmodified ASCII letter regardless of Caps Lock or Shift.
                    let mut chars = typed.chars();
                    chars.next().is_some_and(|ch| ch.eq_ignore_ascii_case(&expected)) && chars.next().is_none()
                }
                _ => false,
            },
            KeySpec::Delete => m.shift == self.shift && matches!(event.key, Key::Delete | Key::Backspace),
            KeySpec::ContextMenu => (!m.shift && event.key == Key::ContextMenu) || (m.shift && event.key == Key::Function(10)),
            KeySpec::Up => m.shift == self.shift && event.key == Key::Up,
            KeySpec::Down => m.shift == self.shift && event.key == Key::Down,
            KeySpec::UpDown => m.shift == self.shift && matches!(event.key, Key::Up | Key::Down),
            KeySpec::Function(n) => m.shift == self.shift && event.key == Key::Function(n),
            KeySpec::Escape => m.shift == self.shift && event.key == Key::Escape,
            KeySpec::Tab => m.shift == self.shift && event.key == Key::Tab,
            KeySpec::Enter => m.shift == self.shift && event.key == Key::Enter,
            KeySpec::Plus => false,
        }
    }

    /// Formats this chord into ordered keycap labels for `macos` or Linux/Windows.
    #[must_use]
    pub fn keycaps(self, macos: bool) -> Vec<&'static str> {
        let mut caps = Vec::with_capacity(4);
        if self.command {
            caps.push(if macos { "⌘" } else { "Ctrl" });
        }
        if self.alt {
            caps.push(if macos { "⌥" } else { "Alt" });
        }
        if self.shift {
            caps.push(if macos { "⇧" } else { "Shift" });
        }
        caps.push(match self.key {
            KeySpec::Char('a') => "A",
            KeySpec::Char('b') => "B",
            KeySpec::Char('c') => "C",
            KeySpec::Char('e') => "E",
            KeySpec::Char('f') => "F",
            KeySpec::Char('i') => "I",
            KeySpec::Char('k') => "K",
            KeySpec::Char('l') => "L",
            KeySpec::Char('m') => "M",
            KeySpec::Char('p') => "P",
            KeySpec::Char('r') => "R",
            KeySpec::Char('t') => "T",
            KeySpec::Char('u') => "U",
            KeySpec::Char('x') => "X",
            KeySpec::Char('y') => "Y",
            KeySpec::Char('7') => "7",
            KeySpec::Char('8') => "8",
            KeySpec::Char('9') => "9",
            KeySpec::Char(',') => ",",
            KeySpec::Char('-') => "-",
            KeySpec::Char('0') => "0",
            KeySpec::Char(_) => "?",
            KeySpec::Plus => "+",
            KeySpec::Up => "↑",
            KeySpec::Down => "↓",
            KeySpec::UpDown => "↑ / ↓",
            KeySpec::Function(6) => "F6",
            KeySpec::Function(_) => "F",
            KeySpec::Escape => "Esc",
            KeySpec::Tab => "Tab",
            KeySpec::Enter => {
                if macos {
                    "Return"
                } else {
                    "Enter"
                }
            }
            KeySpec::Delete => "Del",
            KeySpec::ContextMenu => "Menu",
        });
        caps
    }

    /// Converts this chord into a Rune [`Chord`] for layout-aware matching and labels.
    #[must_use]
    pub const fn to_rune_chord(self) -> Option<Chord> {
        let key = match self.key {
            KeySpec::Char(c) => ChordKey::Char(c),
            KeySpec::Plus => ChordKey::Char('+'),
            KeySpec::Up => ChordKey::Up,
            KeySpec::Down => ChordKey::Down,
            KeySpec::Function(n) => ChordKey::Function(n),
            KeySpec::Escape => ChordKey::Escape,
            KeySpec::Tab => ChordKey::Tab,
            KeySpec::Enter => ChordKey::Enter,
            KeySpec::UpDown | KeySpec::Delete | KeySpec::ContextMenu => return None,
        };
        let mut chord = Chord::new(key);
        if self.command {
            chord = chord.with(ChordMod::Primary);
        }
        if self.alt {
            chord = chord.with(ChordMod::Alt);
        }
        if self.shift {
            chord = chord.with(ChordMod::Shift);
        }
        Some(chord)
    }

    /// Formats this chord as a compact inline hint for menus and tooltips.
    #[must_use]
    pub fn hint(self, macos: bool) -> String {
        let caps = self.keycaps(macos);
        if macos { caps.concat() } else { caps.join("+") }
    }
}

/// One entry in [`SHORTCUTS`], driving both keyboard dispatch and the Preferences list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shortcut {
    /// Unique identifier for matching and dispatch.
    pub id: ShortcutId,
    /// Group heading in the Keyboard shortcuts section.
    pub group: Group,
    /// Plain sentence-case description shown to the user.
    pub label: &'static str,
    /// The chord that triggers this shortcut.
    pub chord: ChordSpec,
    /// Whether Rivet dispatches this shortcut directly or Rune handles it natively.
    pub handler: Handler,
}

/// Single canonical table of every keyboard shortcut in Rivet.
pub const SHORTCUTS: &[Shortcut] = &[
    Shortcut {
        id: ShortcutId::QuickSwitcher,
        group: Group::Navigation,
        label: "Quick switcher",
        chord: ChordSpec { command: true, shift: false, alt: false, key: KeySpec::Char('k') },
        handler: Handler::Workspace,
    },
    Shortcut {
        id: ShortcutId::SearchConversation,
        group: Group::Navigation,
        label: "Search in conversation",
        chord: ChordSpec { command: true, shift: false, alt: false, key: KeySpec::Char('f') },
        handler: Handler::Workspace,
    },
    Shortcut {
        id: ShortcutId::ChannelBrowser,
        group: Group::Navigation,
        label: "Browse channels",
        chord: ChordSpec { command: true, shift: true, alt: false, key: KeySpec::Char('l') },
        handler: Handler::Workspace,
    },
    Shortcut {
        id: ShortcutId::PeopleDirectory,
        group: Group::Navigation,
        label: "People directory",
        chord: ChordSpec { command: true, shift: true, alt: false, key: KeySpec::Char('e') },
        handler: Handler::Workspace,
    },
    Shortcut {
        id: ShortcutId::FileBrowser,
        group: Group::Navigation,
        label: "Browse files",
        chord: ChordSpec { command: true, shift: true, alt: false, key: KeySpec::Char('f') },
        handler: Handler::Workspace,
    },
    Shortcut {
        id: ShortcutId::Activity,
        group: Group::Navigation,
        label: "Activity",
        chord: ChordSpec { command: true, shift: true, alt: false, key: KeySpec::Char('m') },
        handler: Handler::Workspace,
    },
    Shortcut {
        id: ShortcutId::Threads,
        group: Group::Navigation,
        label: "Threads",
        chord: ChordSpec { command: true, shift: true, alt: false, key: KeySpec::Char('t') },
        handler: Handler::Workspace,
    },
    Shortcut {
        id: ShortcutId::PreviousChannel,
        group: Group::Navigation,
        label: "Previous channel",
        chord: ChordSpec { command: false, shift: false, alt: true, key: KeySpec::Up },
        handler: Handler::Workspace,
    },
    Shortcut {
        id: ShortcutId::NextChannel,
        group: Group::Navigation,
        label: "Next channel",
        chord: ChordSpec { command: false, shift: false, alt: true, key: KeySpec::Down },
        handler: Handler::Workspace,
    },
    Shortcut {
        id: ShortcutId::PreviousUnread,
        group: Group::Navigation,
        label: "Previous unread channel",
        chord: ChordSpec { command: false, shift: true, alt: true, key: KeySpec::Up },
        handler: Handler::Workspace,
    },
    Shortcut {
        id: ShortcutId::NextUnread,
        group: Group::Navigation,
        label: "Next unread channel",
        chord: ChordSpec { command: false, shift: true, alt: true, key: KeySpec::Down },
        handler: Handler::Workspace,
    },
    Shortcut {
        id: ShortcutId::NextPane,
        group: Group::Navigation,
        label: "Move to next pane",
        chord: ChordSpec { command: false, shift: false, alt: false, key: KeySpec::Function(6) },
        handler: Handler::BuiltIn,
    },
    Shortcut {
        id: ShortcutId::PreviousPane,
        group: Group::Navigation,
        label: "Move to previous pane",
        chord: ChordSpec { command: false, shift: true, alt: false, key: KeySpec::Function(6) },
        handler: Handler::BuiltIn,
    },
    Shortcut {
        id: ShortcutId::FocusNext,
        group: Group::Navigation,
        label: "Move focus forward",
        chord: ChordSpec { command: false, shift: false, alt: false, key: KeySpec::Tab },
        handler: Handler::BuiltIn,
    },
    Shortcut {
        id: ShortcutId::FocusPrevious,
        group: Group::Navigation,
        label: "Move focus backward",
        chord: ChordSpec { command: false, shift: true, alt: false, key: KeySpec::Tab },
        handler: Handler::BuiltIn,
    },
    Shortcut {
        id: ShortcutId::ListNavigate,
        group: Group::Navigation,
        label: "Move through lists",
        chord: ChordSpec { command: false, shift: false, alt: false, key: KeySpec::UpDown },
        handler: Handler::BuiltIn,
    },
    Shortcut {
        id: ShortcutId::MoveSidebarItemUp,
        group: Group::Navigation,
        label: "Move conversation or section up",
        chord: ChordSpec { command: true, shift: true, alt: false, key: KeySpec::Up },
        handler: Handler::Sidebar,
    },
    Shortcut {
        id: ShortcutId::MoveSidebarItemDown,
        group: Group::Navigation,
        label: "Move conversation or section down",
        chord: ChordSpec { command: true, shift: true, alt: false, key: KeySpec::Down },
        handler: Handler::Sidebar,
    },
    Shortcut {
        id: ShortcutId::ChannelDetails,
        group: Group::Navigation,
        label: "Open channel details",
        chord: ChordSpec { command: true, shift: true, alt: false, key: KeySpec::Char('i') },
        handler: Handler::Workspace,
    },
    Shortcut {
        id: ShortcutId::CloseTop,
        group: Group::Conversation,
        label: "Close top menu, dialog, thread or profile",
        chord: ChordSpec { command: false, shift: false, alt: false, key: KeySpec::Escape },
        handler: Handler::Workspace,
    },
    Shortcut {
        id: ShortcutId::SetStatus,
        group: Group::Conversation,
        label: "Set a status",
        chord: ChordSpec { command: true, shift: true, alt: false, key: KeySpec::Char('y') },
        handler: Handler::Workspace,
    },
    Shortcut {
        id: ShortcutId::SendMessage,
        group: Group::Conversation,
        label: "Send message",
        chord: ChordSpec { command: false, shift: false, alt: false, key: KeySpec::Enter },
        handler: Handler::BuiltIn,
    },
    Shortcut {
        id: ShortcutId::NewLine,
        group: Group::Conversation,
        label: "Insert a new line",
        chord: ChordSpec { command: false, shift: true, alt: false, key: KeySpec::Enter },
        handler: Handler::BuiltIn,
    },
    Shortcut {
        id: ShortcutId::EditLastMessage,
        group: Group::Conversation,
        label: "Edit your last message (empty field)",
        chord: ChordSpec { command: false, shift: false, alt: false, key: KeySpec::Up },
        handler: Handler::Composer,
    },
    Shortcut {
        id: ShortcutId::AttachFiles,
        group: Group::Conversation,
        label: "Attach files",
        chord: ChordSpec { command: true, shift: false, alt: false, key: KeySpec::Char('u') },
        handler: Handler::Workspace,
    },
    Shortcut {
        id: ShortcutId::MessageAction(ActionId::React),
        group: Group::Messages,
        label: "Add reaction",
        chord: ChordSpec { command: false, shift: false, alt: false, key: KeySpec::Char('r') },
        handler: Handler::MessageList,
    },
    Shortcut {
        id: ShortcutId::MessageAction(ActionId::ReplyInThread),
        group: Group::Messages,
        label: "Reply in thread",
        chord: ChordSpec { command: false, shift: false, alt: false, key: KeySpec::Char('t') },
        handler: Handler::MessageList,
    },
    Shortcut {
        id: ShortcutId::MessageAction(ActionId::ToggleSave),
        group: Group::Messages,
        label: "Save for later",
        chord: ChordSpec { command: false, shift: false, alt: false, key: KeySpec::Char('a') },
        handler: Handler::MessageList,
    },
    Shortcut {
        id: ShortcutId::MessageAction(ActionId::TogglePin),
        group: Group::Messages,
        label: "Pin or unpin message",
        chord: ChordSpec { command: false, shift: false, alt: false, key: KeySpec::Char('p') },
        handler: Handler::MessageList,
    },
    Shortcut {
        id: ShortcutId::MessageAction(ActionId::Forward),
        group: Group::Messages,
        label: "Forward message",
        chord: ChordSpec { command: false, shift: false, alt: false, key: KeySpec::Char('f') },
        handler: Handler::MessageList,
    },
    Shortcut {
        id: ShortcutId::MessageAction(ActionId::RemindMe),
        group: Group::Messages,
        label: "Remind me about this",
        chord: ChordSpec { command: false, shift: false, alt: false, key: KeySpec::Char('m') },
        handler: Handler::MessageList,
    },
    Shortcut {
        id: ShortcutId::MessageAction(ActionId::CopyLink),
        group: Group::Messages,
        label: "Copy link",
        chord: ChordSpec { command: false, shift: false, alt: false, key: KeySpec::Char('l') },
        handler: Handler::MessageList,
    },
    Shortcut {
        id: ShortcutId::MessageAction(ActionId::CopyText),
        group: Group::Messages,
        label: "Copy text",
        chord: ChordSpec { command: false, shift: false, alt: false, key: KeySpec::Char('c') },
        handler: Handler::MessageList,
    },
    Shortcut {
        id: ShortcutId::MessageAction(ActionId::MarkUnread),
        group: Group::Messages,
        label: "Mark unread",
        chord: ChordSpec { command: false, shift: false, alt: false, key: KeySpec::Char('u') },
        handler: Handler::MessageList,
    },
    Shortcut {
        id: ShortcutId::MessageAction(ActionId::Edit),
        group: Group::Messages,
        label: "Edit message",
        chord: ChordSpec { command: false, shift: false, alt: false, key: KeySpec::Char('e') },
        handler: Handler::MessageList,
    },
    Shortcut {
        id: ShortcutId::MessageAction(ActionId::Delete),
        group: Group::Messages,
        label: "Delete message",
        chord: ChordSpec { command: false, shift: false, alt: false, key: KeySpec::Delete },
        handler: Handler::MessageList,
    },
    Shortcut {
        id: ShortcutId::MessageMenu,
        group: Group::Messages,
        label: "Open message actions menu",
        chord: ChordSpec { command: false, shift: false, alt: false, key: KeySpec::ContextMenu },
        handler: Handler::MessageList,
    },
    Shortcut {
        id: ShortcutId::Format(Format::Bold),
        group: Group::Formatting,
        label: "Bold",
        chord: ChordSpec { command: true, shift: false, alt: false, key: KeySpec::Char('b') },
        handler: Handler::Composer,
    },
    Shortcut {
        id: ShortcutId::Format(Format::Italic),
        group: Group::Formatting,
        label: "Italic",
        chord: ChordSpec { command: true, shift: false, alt: false, key: KeySpec::Char('i') },
        handler: Handler::Composer,
    },
    Shortcut {
        id: ShortcutId::Format(Format::Strike),
        group: Group::Formatting,
        label: "Strikethrough",
        chord: ChordSpec { command: true, shift: true, alt: false, key: KeySpec::Char('x') },
        handler: Handler::Composer,
    },
    Shortcut {
        id: ShortcutId::Format(Format::Link),
        group: Group::Formatting,
        label: "Add or remove link",
        chord: ChordSpec { command: true, shift: true, alt: false, key: KeySpec::Char('u') },
        handler: Handler::Composer,
    },
    Shortcut {
        id: ShortcutId::Format(Format::OrderedList),
        group: Group::Formatting,
        label: "Ordered list",
        chord: ChordSpec { command: true, shift: true, alt: false, key: KeySpec::Char('7') },
        handler: Handler::Composer,
    },
    Shortcut {
        id: ShortcutId::Format(Format::BulletedList),
        group: Group::Formatting,
        label: "Bulleted list",
        chord: ChordSpec { command: true, shift: true, alt: false, key: KeySpec::Char('8') },
        handler: Handler::Composer,
    },
    Shortcut {
        id: ShortcutId::Format(Format::Quote),
        group: Group::Formatting,
        label: "Blockquote",
        chord: ChordSpec { command: true, shift: true, alt: false, key: KeySpec::Char('9') },
        handler: Handler::Composer,
    },
    Shortcut {
        id: ShortcutId::Format(Format::Code),
        group: Group::Formatting,
        label: "Code",
        chord: ChordSpec { command: true, shift: true, alt: false, key: KeySpec::Char('c') },
        handler: Handler::Composer,
    },
    Shortcut {
        id: ShortcutId::Format(Format::CodeBlock),
        group: Group::Formatting,
        label: "Code block",
        chord: ChordSpec { command: true, shift: true, alt: true, key: KeySpec::Char('c') },
        handler: Handler::Composer,
    },
    Shortcut {
        id: ShortcutId::OpenPreferences,
        group: Group::View,
        label: "Open preferences",
        chord: ChordSpec { command: true, shift: false, alt: false, key: KeySpec::Char(',') },
        handler: Handler::Global,
    },
    Shortcut {
        id: ShortcutId::ToggleSidebar,
        group: Group::View,
        label: "Show or hide sidebar",
        chord: ChordSpec { command: true, shift: true, alt: false, key: KeySpec::Char('b') },
        handler: Handler::Workspace,
    },
    Shortcut {
        id: ShortcutId::TextLarger,
        group: Group::View,
        label: "Increase text size",
        chord: ChordSpec { command: true, shift: false, alt: false, key: KeySpec::Plus },
        handler: Handler::Global,
    },
    Shortcut {
        id: ShortcutId::TextSmaller,
        group: Group::View,
        label: "Decrease text size",
        chord: ChordSpec { command: true, shift: false, alt: false, key: KeySpec::Char('-') },
        handler: Handler::Global,
    },
    Shortcut {
        id: ShortcutId::TextReset,
        group: Group::View,
        label: "Reset text size",
        chord: ChordSpec { command: true, shift: false, alt: false, key: KeySpec::Char('0') },
        handler: Handler::Global,
    },
];

/// Returns the first app-handled shortcut in [`SHORTCUTS`] matching `event`.
///
/// Built-in Rune shortcuts and composer-local chords are skipped here so Rune's focus engine and
/// the focused composer handle them directly.
#[must_use]
pub fn match_app_shortcut(event: &KeyEvent) -> Option<Shortcut> {
    SHORTCUTS.iter().copied().find(|entry| matches!(entry.handler, Handler::Global | Handler::Workspace) && entry.chord.matches(event))
}

/// Returns the first app-handled shortcut safe to intercept in `SplitView`'s `on_key_preview`.
///
/// Excludes [`ShortcutId::CloseTop`] (`Escape`), plain arrows, `Tab`, `Enter`, and composer
/// formatting chords so open suggestion popups, inline link editors, and inline message editors
/// always get first refusal on those keys.
#[must_use]
pub fn match_workspace_preview_shortcut(event: &KeyEvent) -> Option<Shortcut> {
    match_app_shortcut(event).filter(|entry| entry.id != ShortcutId::CloseTop)
}

/// Returns the Rune [`Chord`] defined in [`SHORTCUTS`] for composer formatting action `format`.
///
/// Driving [`Format::shortcut`](crate::compose::Format::shortcut) from [`SHORTCUTS`] keeps key
/// handling, toolbar tooltips, and the Preferences reference in lockstep.
#[must_use]
pub const fn format_chord(format: Format) -> Chord {
    let mut i = 0;
    while i < SHORTCUTS.len() {
        if let ShortcutId::Format(candidate) = SHORTCUTS[i].id
            && candidate as u8 == format as u8
            && let Some(chord) = SHORTCUTS[i].chord.to_rune_chord()
        {
            return chord;
        }
        i += 1;
    }
    // Every `Format` variant has a `ShortcutId::Format` entry in `SHORTCUTS`; unit tests enforce it.
    Chord::new(ChordKey::Char('b')).with(ChordMod::Primary)
}

/// Returns the first message-list action in [`SHORTCUTS`] matching `event`.
#[must_use]
pub fn match_message_action(event: &KeyEvent) -> Option<ActionId> {
    SHORTCUTS.iter().find_map(|entry| {
        if entry.handler == Handler::MessageList
            && let ShortcutId::MessageAction(id) = entry.id
            && entry.chord.matches(event)
        {
            Some(id)
        } else {
            None
        }
    })
}

/// Returns `true` when `event` matches [`ShortcutId::MessageMenu`] (`Menu` or `Shift+F10`).
#[must_use]
pub fn is_message_menu_key(event: &KeyEvent) -> bool {
    get(ShortcutId::MessageMenu).is_some_and(|entry| entry.chord.matches(event))
}

/// Looks up one entry in [`SHORTCUTS`] by [`ShortcutId`].
#[must_use]
pub fn get(id: ShortcutId) -> Option<&'static Shortcut> {
    SHORTCUTS.iter().find(|entry| entry.id == id)
}

/// Returns the compact inline shortcut hint for `id` on the current platform.
#[must_use]
pub fn hint(id: ShortcutId) -> String {
    get(id).map_or_else(String::new, |entry| entry.chord.hint(cfg!(target_os = "macos")))
}

/// Returns the keycap labels for `id` on the current platform.
#[must_use]
pub fn keycaps(id: ShortcutId) -> Vec<&'static str> {
    get(id).map_or_else(Vec::new, |entry| entry.chord.keycaps(cfg!(target_os = "macos")))
}

/// Builds a canonical [`KeyEvent`] for testing a [`ChordSpec`].
#[cfg(test)]
fn sample_event(chord: ChordSpec) -> KeyEvent {
    let mut mods = rune::Mods::default();
    if chord.command {
        mods.cmd = true;
        if !cfg!(target_os = "macos") {
            mods.ctrl = true;
        }
    }
    mods.shift = chord.shift;
    mods.alt = chord.alt;
    let key = match chord.key {
        KeySpec::Char(c) if chord.command => Key::Command(c),
        KeySpec::Char(c) => Key::Text(c.to_string()),
        KeySpec::Plus => Key::Command('+'),
        KeySpec::Up | KeySpec::UpDown => Key::Up,
        KeySpec::Down => Key::Down,
        KeySpec::Function(n) => Key::Function(n),
        KeySpec::Escape => Key::Escape,
        KeySpec::Tab => Key::Tab,
        KeySpec::Enter => Key::Enter,
        KeySpec::Delete => Key::Delete,
        KeySpec::ContextMenu => Key::ContextMenu,
    };
    KeyEvent { key, mods }
}

#[cfg(test)]
mod tests {
    //! Unit tests verifying the shortcut table has no conflicts, dead entries, or bad keycaps.

    use std::collections::HashSet;

    use super::*;

    /// Checks every shortcut has a unique ID, non-empty label, and valid keycaps on both platforms.
    #[test]
    fn every_shortcut_is_unique_and_formatted_for_all_platforms() {
        let mut ids = HashSet::new();
        for entry in SHORTCUTS {
            assert!(ids.insert(entry.id), "duplicate shortcut id {:?}", entry.id);
            assert!(!entry.label.trim().is_empty(), "blank label on {:?}", entry.id);
            for macos in [true, false] {
                let caps = entry.chord.keycaps(macos);
                assert!(!caps.is_empty(), "no keycaps for {:?}", entry.id);
                assert!(!caps.contains(&"?"), "unformatted keycap on {:?}", entry.id);
                assert!(!entry.chord.hint(macos).is_empty(), "empty hint on {:?}", entry.id);
            }
        }
    }

    /// Checks every app-handled shortcut matches its canonical key event with no collisions.
    #[test]
    fn every_app_shortcut_matches_without_conflict() {
        for entry in SHORTCUTS.iter().filter(|entry| matches!(entry.handler, Handler::Global | Handler::Workspace)) {
            let event = sample_event(entry.chord);
            let matched = match_app_shortcut(&event);
            assert_eq!(matched.map(|s| s.id), Some(entry.id), "shortcut {:?} did not match cleanly", entry.id);
        }
    }

    /// Checks every composer formatting action is listed in `SHORTCUTS`, resolves to its exact
    /// Rune chord, and never collides with workspace preview shortcuts.
    #[test]
    fn every_composer_format_is_in_shortcuts_and_never_stolen_by_preview() {
        let mut chords = HashSet::new();
        for format in Format::ALL {
            let entry = get(ShortcutId::Format(format)).expect("format listed in SHORTCUTS");
            assert_eq!(entry.handler, Handler::Composer);
            assert_eq!(entry.chord.to_rune_chord(), Some(format.shortcut()));
            assert!(chords.insert(format.shortcut()), "duplicate format chord for {format:?}");
            let event = sample_event(entry.chord);
            assert_eq!(match_workspace_preview_shortcut(&event), None, "workspace key preview must not steal {format:?} from the composer");
        }
        // Escape and plain Up/Down must never be stolen by workspace key preview either.
        for key in [Key::Escape, Key::Up, Key::Down, Key::Enter, Key::Tab] {
            let event = KeyEvent { key, mods: rune::Mods::default() };
            assert_eq!(match_workspace_preview_shortcut(&event), None, "workspace key preview must not steal {:?}", event.key);
        }
    }

    /// Checks both `Ctrl/Cmd++` and unshifted `Ctrl/Cmd+=` increase text size.
    #[test]
    fn plus_and_equals_both_increase_text_size() {
        let base = rune::Mods { cmd: true, ctrl: !cfg!(target_os = "macos"), ..rune::Mods::default() };
        let plus = KeyEvent { key: Key::Command('+'), mods: rune::Mods { shift: true, ..base } };
        let equals = KeyEvent { key: Key::Command('='), mods: base };
        assert_eq!(match_app_shortcut(&plus).map(|s| s.id), Some(ShortcutId::TextLarger));
        assert_eq!(match_app_shortcut(&equals).map(|s| s.id), Some(ShortcutId::TextLarger));
    }

    /// Checks every message action in `MESSAGE_ACTIONS` is registered in `SHORTCUTS` under
    /// `Group::Messages`, matches its shortcut key, and is never intercepted by global dispatch.
    #[test]
    fn every_message_action_is_in_shortcuts_under_messages_group() {
        for spec in crate::pages::message_actions::MESSAGE_ACTIONS {
            let entry = get(ShortcutId::MessageAction(spec.id)).expect("message action listed in SHORTCUTS");
            assert_eq!(entry.group, Group::Messages);
            assert_eq!(entry.handler, Handler::MessageList);
            let event = sample_event(entry.chord);
            assert_eq!(match_message_action(&event), Some(spec.id));
            assert_eq!(match_app_shortcut(&event), None, "global dispatcher must not steal {:?}", spec.id);
        }
        let menu = get(ShortcutId::MessageMenu).expect("message menu key listed in SHORTCUTS");
        assert_eq!(menu.group, Group::Messages);
        assert!(is_message_menu_key(&KeyEvent { key: Key::ContextMenu, mods: rune::Mods::default() }));
        assert!(is_message_menu_key(&KeyEvent { key: Key::Function(10), mods: rune::Mods { shift: true, ..rune::Mods::default() } }));
    }

    /// Checks macOS and Linux/Windows shortcut hints use each platform's modifier names.
    #[test]
    fn hints_match_platform_conventions() {
        let prefs = get(ShortcutId::OpenPreferences).unwrap();
        assert_eq!(prefs.chord.hint(true), "⌘,");
        assert_eq!(prefs.chord.hint(false), "Ctrl+,");

        let next_unread = get(ShortcutId::NextUnread).unwrap();
        assert_eq!(next_unread.chord.hint(true), "⌥⇧↓");
        assert_eq!(next_unread.chord.hint(false), "Alt+Shift+↓");

        let move_up = get(ShortcutId::MoveSidebarItemUp).unwrap();
        assert_eq!(move_up.chord.hint(true), "⌘⇧↑");
        assert_eq!(move_up.chord.hint(false), "Ctrl+Shift+↑");
        assert_eq!(match_workspace_preview_shortcut(&sample_event(move_up.chord)), None);
        assert!(move_up.chord.matches(&sample_event(move_up.chord)));
        assert!(!move_up.chord.matches(&sample_event(get(ShortcutId::PreviousChannel).unwrap().chord)));
    }
}
