//! Rivet's icons: 24-unit, stroked, after Lucide (ISC license, see THIRD_PARTY_NOTICES.md).

use rune::Icon;

/// Defines one `pub static` [`Icon`] per entry wrapped in Lucide stroke attributes, plus [`ALL`].
macro_rules! icons {
    ($($name:ident = $id:literal, $body:literal;)*) => {
        $(
            #[doc = concat!("The `", $id, "` icon.")]
            pub static $name: Icon = Icon {
                name: $id,
                view: 24.0,
                body: concat!(
                    r#"<g stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" fill="none">"#,
                    $body,
                    "</g>"
                ),
            };
        )*
        /// Every icon, for a test that their names differ.
        pub static ALL: &[&Icon] = &[$(&$name),*];
    };
}

icons! {
    SEARCH = "i-search", r#"<circle cx="11" cy="11" r="7"/><path d="m20.5 20.5-4.5-4.5"/>"#;
    PLUS = "i-plus", r#"<path d="M12 5v14"/><path d="M5 12h14"/>"#;
    MINUS = "i-minus", r#"<path d="M5 12h14"/>"#;
    PALETTE = "i-palette", r#"<circle cx="13.5" cy="6.5" r="0.8" fill="currentColor"/><circle cx="17.5" cy="10.5" r="0.8" fill="currentColor"/><circle cx="8.5" cy="7.5" r="0.8" fill="currentColor"/><circle cx="6.5" cy="12.5" r="0.8" fill="currentColor"/><path d="M12 2.5a9.5 9.5 0 0 0 0 19c1.3 0 2.3-1 2.3-2.3 0-.6-.2-1.1-.6-1.5-.4-.4-.6-.9-.6-1.5a2 2 0 0 1 2-2h2.2a4.2 4.2 0 0 0 4.2-4.2C21.5 5.8 17.2 2.5 12 2.5Z"/>"#;
    KEYBOARD = "i-keyboard", r#"<rect x="2.5" y="5.5" width="19" height="13" rx="2"/><path d="M6.5 9.5h.01"/><path d="M10 9.5h.01"/><path d="M14 9.5h.01"/><path d="M17.5 9.5h.01"/><path d="M8 14.5h8"/>"#;
    MORE = "i-more", r#"<circle cx="5.5" cy="12" r="0.9" fill="currentColor"/><circle cx="12" cy="12" r="0.9" fill="currentColor"/><circle cx="18.5" cy="12" r="0.9" fill="currentColor"/>"#;
    COPY = "i-copy", r#"<rect x="8.5" y="8.5" width="12" height="12" rx="2"/><path d="M5 15.5a1.5 1.5 0 0 1-1.5-1.5V5A1.5 1.5 0 0 1 5 3.5h9A1.5 1.5 0 0 1 15.5 5"/>"#;
    CHECK = "i-check", r#"<path d="m5 12.5 4.5 4.5L19 7.5"/>"#;
    CLOSE = "i-close", r#"<path d="m6 6 12 12"/><path d="M18 6 6 18"/>"#;
    CHEVRON_RIGHT = "i-chevron-right", r#"<path d="m9 6 6 6-6 6"/>"#;
    CHEVRON_DOWN = "i-chevron-down", r#"<path d="m6 9 6 6 6-6"/>"#;
    CHEVRONS = "i-chevrons", r#"<path d="m8 9.5 4-4 4 4"/><path d="m8 14.5 4 4 4-4"/>"#;
    ALERT = "i-alert", r#"<path d="M10.3 4 2.6 17.5A2 2 0 0 0 4.3 20.5h15.4a2 2 0 0 0 1.7-3L13.7 4a2 2 0 0 0-3.4 0Z"/><path d="M12 9v4.5"/><path d="M12 17h.01"/>"#;
    INFO = "i-info", r#"<circle cx="12" cy="12" r="9"/><path d="M12 11v5.5"/><path d="M12 7.5h.01"/>"#;
    CLOCK = "i-clock", r#"<circle cx="12" cy="12" r="9"/><path d="M12 7v5l3.5 2"/>"#;
    LINK = "i-link", r#"<path d="M10 13.5a4.5 4.5 0 0 0 6.8.5l2.7-2.7a4.5 4.5 0 0 0-6.4-6.4l-1.5 1.5"/><path d="M14 10.5a4.5 4.5 0 0 0-6.8-.5l-2.7 2.7a4.5 4.5 0 0 0 6.4 6.4l1.5-1.5"/>"#;
    PIN = "i-pin", r#"<path d="M12 16.5V22"/><path d="M8 3h8l-1 7 3 3.5v2H6v-2L9 10Z"/>"#;
    PENCIL = "i-pencil", r#"<path d="m4 20 1-4.5L16.5 4a2.1 2.1 0 0 1 3 0l.5.5a2.1 2.1 0 0 1 0 3L8.5 19Z"/><path d="m14.5 6 3.5 3.5"/>"#;
    TRASH = "i-trash", r#"<path d="M4 6.5h16"/><path d="M18.5 6.5 17.7 19a2 2 0 0 1-2 1.9H8.3a2 2 0 0 1-2-1.9L5.5 6.5"/><path d="M9 6V4.5A1.5 1.5 0 0 1 10.5 3h3A1.5 1.5 0 0 1 15 4.5V6"/>"#;
    DOWNLOAD = "i-download", r#"<path d="M12 3.5v12"/><path d="m7 11 5 5 5-5"/><path d="M4 20.5h16"/>"#;
    EXTERNAL = "i-external", r#"<path d="M14 4h6v6"/><path d="M20 4 11 13"/><path d="M18 14v4a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h4"/>"#;
    ARROW_LEFT = "i-arrow-left", r#"<path d="M19.5 12h-15"/><path d="m11 5.5-6.5 6.5 6.5 6.5"/>"#;
    ARROW_RIGHT = "i-arrow-right", r#"<path d="M4.5 12h15"/><path d="m13 5.5 6.5 6.5-6.5 6.5"/>"#;
    ARROW_UP = "i-arrow-up", r#"<path d="M12 19.5v-15"/><path d="m5.5 11 6.5-6.5 6.5 6.5"/>"#;
    ARROW_DOWN = "i-arrow-down", r#"<path d="M12 4.5v15"/><path d="m5.5 13 6.5 6.5 6.5-6.5"/>"#;
    LOCK = "i-lock", r#"<rect x="4.5" y="11" width="15" height="10" rx="2"/><path d="M8 11V7.5a4 4 0 0 1 8 0V11"/>"#;
    SETTINGS = "i-settings", r#"<path d="M4 7h10"/><path d="M18 7h2"/><circle cx="16" cy="7" r="2"/><path d="M4 17h2"/><path d="M10 17h10"/><circle cx="8" cy="17" r="2"/>"#;
    UNPLUG = "i-unplug", r#"<path d="m3 21 3.5-3.5"/><path d="m21 3-3.5 3.5"/><path d="m6.2 11.2 6.6 6.6-1.5 1.5a4.2 4.2 0 0 1-6-.3l-.3-.3a4.2 4.2 0 0 1-.3-6Z"/><path d="m17.8 12.8-6.6-6.6 1.5-1.5a4.2 4.2 0 0 1 6 .3l.3.3a4.2 4.2 0 0 1 .3 6Z"/>"#;
    EYE = "i-eye", r#"<path d="M2 12s3.5-7 10-7 10 7 10 7-3.5 7-10 7S2 12 2 12Z"/><circle cx="12" cy="12" r="3"/>"#;
    EYE_OFF = "i-eye-off", r#"<path d="M10.7 5.1A10.9 10.9 0 0 1 12 5c6.5 0 10 7 10 7a13.2 13.2 0 0 1-1.7 2.7"/><path d="M6.6 6.6A13.5 13.5 0 0 0 2 12s3.5 7 10 7a9.7 9.7 0 0 0 5.4-1.6"/><path d="M14.1 14.1a3 3 0 0 1-4.2-4.2"/><path d="m2 2 20 20"/>"#;
    RESTART = "i-restart", r#"<path d="M20.5 12a8.5 8.5 0 1 1-2.5-6l2.5 2.5"/><path d="M20.5 3.5v5h-5"/>"#;
    FILTER = "i-filter", r#"<path d="M4 6h16"/><path d="M7 12h10"/><path d="M10 18h4"/>"#;
    HASH = "i-hash", r#"<path d="M4.5 9h15.5"/><path d="M4 15h15.5"/><path d="M10 3.5 8 20.5"/><path d="M16 3.5l-2 17"/>"#;
    HOME = "i-home", r#"<path d="M3.5 10.5 12 3.5l8.5 7"/><path d="M5.5 9v10a1.5 1.5 0 0 0 1.5 1.5h10a1.5 1.5 0 0 0 1.5-1.5V9"/><path d="M9.8 20.5v-5.8h4.4v5.8"/>"#;
    MESSAGES = "i-messages", r#"<path d="M14.5 14.5 11 18v3l-3.5-3H5a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h11a2 2 0 0 1 2 2v2"/><path d="M14 11.5h5.5A1.5 1.5 0 0 1 21 13v5.5a1.5 1.5 0 0 1-1.5 1.5H19v2l-2.5-2H14"/>"#;
    BELL = "i-bell", r#"<path d="M6 9a6 6 0 0 1 12 0c0 6 2.5 7.5 2.5 7.5h-17S6 15 6 9Z"/><path d="M10 20a2.2 2.2 0 0 0 4 0"/>"#;
    BELL_OFF = "i-bell-off", r#"<path d="M8.7 3.8A6 6 0 0 1 18 9c0 1.8.3 3.3.7 4.4"/><path d="M17 17H3.5S6 15.5 6 9a6 6 0 0 1 .4-2.1"/><path d="M10 20a2.2 2.2 0 0 0 4 0"/><path d="m3 3 18 18"/>"#;
    BOOKMARK = "i-bookmark", r#"<path d="M6.5 3.5h11A1.5 1.5 0 0 1 19 5v15.5l-7-4.5-7 4.5V5a1.5 1.5 0 0 1 1.5-1.5Z"/>"#;
    SMILE = "i-smile", r#"<circle cx="12" cy="12" r="9"/><path d="M8 14.2c1 1.5 2.4 2.3 4 2.3s3-.8 4-2.3"/><path d="M9 9.5h.01"/><path d="M15 9.5h.01"/>"#;
    REPLY = "i-reply", r#"<path d="M20.5 11.5a7.5 7.5 0 0 1-7.5 7.5H5l-1.5 1.5V11.5A7.5 7.5 0 0 1 11 4h2a7.5 7.5 0 0 1 7.5 7.5Z"/><path d="M8.5 10h7"/><path d="M8.5 13.5h4.5"/>"#;
    SEND = "i-send", r#"<path d="M4 12 3.5 4.5 21 12 3.5 19.5Z"/><path d="M4 12h8"/>"#;
    AT = "i-at", r#"<circle cx="12" cy="12" r="3.8"/><path d="M15.8 8.2v5a2.6 2.6 0 0 0 5.2 0V12a9 9 0 1 0-3.6 7.2"/>"#;
    USERS = "i-users", r#"<circle cx="9" cy="8" r="3.5"/><path d="M2.5 20a6.5 6.5 0 0 1 13 0"/><path d="M15.5 4.8a3.5 3.5 0 0 1 0 6.4"/><path d="M18 14.5a6.5 6.5 0 0 1 3.5 5.5"/>"#;
    USER = "i-user", r#"<circle cx="12" cy="8" r="4"/><path d="M4.5 20.5a7.5 7.5 0 0 1 15 0"/>"#;
    STAR = "i-star", r#"<path d="m12 3.5 2.6 5.4 5.9.8-4.3 4.1 1 5.9-5.2-2.8-5.2 2.8 1-5.9-4.3-4.1 5.9-.8Z"/>"#;
    COMPOSE = "i-compose", r#"<path d="M12 4H6a2 2 0 0 0-2 2v12a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-6"/><path d="M18.4 3.6a1.8 1.8 0 0 1 2.5 2.5L13 14l-3.4.9.9-3.4Z"/>"#;
    LOGOUT = "i-logout", r#"<path d="M10 20.5H6a2 2 0 0 1-2-2v-13a2 2 0 0 1 2-2h4"/><path d="m15.5 16.5 4.5-4.5-4.5-4.5"/><path d="M20 12H9.5"/>"#;
    SPARKLES = "i-sparkles", r#"<path d="M9.9 15.5a2 2 0 0 0-1.4-1.4l-6.1-1.6a.5.5 0 0 1 0-1l6.1-1.6a2 2 0 0 0 1.4-1.4l1.6-6.1a.5.5 0 0 1 1 0l1.6 6.1a2 2 0 0 0 1.4 1.4l6.1 1.6a.5.5 0 0 1 0 1l-6.1 1.6a2 2 0 0 0-1.4 1.4l-1.6 6.1a.5.5 0 0 1-1 0Z"/><path d="M20 3v4"/><path d="M22 5h-4"/><path d="M4 17v2"/><path d="M5 18H3"/>"#;
    BOLD = "i-bold", r#"<path d="M7 5h6a3.5 3.5 0 0 1 0 7H7Z"/><path d="M7 12h7a3.5 3.5 0 0 1 0 7H7Z"/>"#;
    ITALIC = "i-italic", r#"<path d="M19 4.5h-8.5"/><path d="M13.5 19.5H5"/><path d="m14.8 4.5-5.6 15"/>"#;
    STRIKETHROUGH = "i-strikethrough", r#"<path d="M16 4.5H9.5a3.5 3.5 0 0 0-2.5 6"/><path d="M14 12.5a3.5 3.5 0 0 1 0 7H6"/><path d="M4 12h16"/>"#;
    LIST_ORDERED = "i-list-ordered", r#"<path d="M10 6h10"/><path d="M10 12h10"/><path d="M10 18h10"/><path d="M4 6h1v4"/><path d="M4 10h2"/><path d="M6 18H4c0-1 2-2 2-3s-1-1.5-2-1"/>"#;
    LIST_BULLETED = "i-list-bulleted", r#"<path d="M9.5 6h10.5"/><path d="M9.5 12h10.5"/><path d="M9.5 18h10.5"/><circle cx="4.8" cy="6" r="1" fill="currentColor"/><circle cx="4.8" cy="12" r="1" fill="currentColor"/><circle cx="4.8" cy="18" r="1" fill="currentColor"/>"#;
    QUOTE = "i-quote", r#"<path d="M4.5 6v12"/><path d="M9.5 7.5h10"/><path d="M9.5 12h10"/><path d="M9.5 16.5h6.5"/>"#;
    CODE = "i-code", r#"<path d="m8 16-4-4 4-4"/><path d="m16 8 4 4-4 4"/><path d="m14 4.5-4 15"/>"#;
    CODE_BLOCK = "i-code-block", r#"<rect x="3.5" y="4.5" width="17" height="15" rx="2"/><path d="m9.5 9.5-2.5 2.5 2.5 2.5"/><path d="m14.5 9.5 2.5 2.5-2.5 2.5"/>"#;
    MARK_UNREAD = "i-mark-unread", r#"<path d="M12.5 4.5H6a2 2 0 0 0-2 2v11.5a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V11.5"/><circle cx="18" cy="6" r="2.5"/>"#;
    PAPERCLIP = "i-paperclip", r#"<path d="m16 6-8.4 8.4a2.1 2.1 0 0 0 3 3l8.4-8.4a4.2 4.2 0 0 0-6-6l-8.4 8.4a6.4 6.4 0 0 0 9 9L19.5 14"/>"#;
    FILE = "i-file", r#"<path d="M15 3H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8Z"/><path d="M14 3v5h5"/>"#;
    FILE_TEXT = "i-file-text", r#"<path d="M15 3H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8Z"/><path d="M14 3v5h5"/><path d="M8 13h8"/><path d="M8 17h5"/>"#;
    SHEET = "i-sheet", r#"<rect x="3.5" y="4" width="17" height="16" rx="2"/><path d="M3.5 9.5h17"/><path d="M3.5 14.8h17"/><path d="M9.5 9.5V20"/>"#;
    SLIDES = "i-slides", r#"<path d="M2.5 4h19"/><path d="M4 4v10.5a1.5 1.5 0 0 0 1.5 1.5h13a1.5 1.5 0 0 0 1.5-1.5V4"/><path d="m8 20.5 4-4.5 4 4.5"/>"#;
    GRID = "i-grid", r#"<rect x="4" y="4" width="6.5" height="6.5" rx="1.2"/><rect x="13.5" y="4" width="6.5" height="6.5" rx="1.2"/><rect x="4" y="13.5" width="6.5" height="6.5" rx="1.2"/><rect x="13.5" y="13.5" width="6.5" height="6.5" rx="1.2"/>"#;
    IMAGE = "i-image", r#"<rect x="3" y="4" width="18" height="16" rx="2"/><circle cx="9" cy="9.5" r="1.5"/><path d="m21 15-4.5-4.5a2 2 0 0 0-2.8 0L6 18.2"/>"#;
    FILM = "i-film", r#"<rect x="3" y="4" width="18" height="16" rx="2"/><path d="M7 4v16"/><path d="M17 4v16"/><path d="M3 9h4"/><path d="M3 15h4"/><path d="M17 9h4"/><path d="M17 15h4"/>"#;
    MUSIC = "i-music", r#"<path d="M9 18V6l11-2v12"/><circle cx="6.5" cy="18" r="2.5"/><circle cx="17.5" cy="16" r="2.5"/>"#;
    ARCHIVE = "i-archive", r#"<rect x="3" y="4" width="18" height="4.5" rx="1"/><path d="M5 8.5v9.5a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8.5"/><path d="M10 13h4"/>"#;
    PHONE = "i-phone", r#"<path d="M6.5 4h3l1.5 4-2 1.5a11 11 0 0 0 5.5 5.5l1.5-2 4 1.5v3a2 2 0 0 1-2 2A15.5 15.5 0 0 1 4.5 6a2 2 0 0 1 2-2Z"/>"#;
    USER_PLUS = "i-user-plus", r#"<circle cx="9.5" cy="8" r="3.5"/><path d="M3 20a6.5 6.5 0 0 1 13 0"/><path d="M19 8v6"/><path d="M16 11h6"/>"#;
    USER_MINUS = "i-user-minus", r#"<circle cx="9.5" cy="8" r="3.5"/><path d="M3 20a6.5 6.5 0 0 1 13 0"/><path d="M16 11h6"/>"#;
    LEAF = "i-leaf", r#"<path d="M11 20A7 7 0 0 1 9.8 6.1C15.5 5 17 4.5 19 2c1 2 2 4.2 2 8 0 5.5-4.8 10-10 10Z"/><path d="M2 21c0-3 1.9-5.4 5.1-6"/>"#;
    COFFEE = "i-coffee", r#"<path d="M10 2v2"/><path d="M14 2v2"/><path d="M16 8a1 1 0 0 1 1 1v8a4 4 0 0 1-4 4H7a4 4 0 0 1-4-4V9a1 1 0 0 1 1-1h14a4 4 0 1 1 0 8h-1"/>"#;
    PLANE = "i-plane", r#"<path d="M17.8 19.2 16 11l3.5-3.5C21 6 21.5 4 21 3c-1-.5-3 0-4.5 1.5L13 8 4.8 6.2c-.5-.1-.9.1-1.1.5l-.3.5c-.2.5-.1 1 .3 1.3L9 12l-2 3H4l-1 1 3 2 2 3 1-1v-3l3-2 3.5 5.3c.3.4.8.5 1.3.3l.5-.2c.4-.3.6-.7.5-1.2Z"/>"#;
    TROPHY = "i-trophy", r#"<path d="M6 9H4.5a2.5 2.5 0 0 1 0-5H6"/><path d="M18 9h1.5a2.5 2.5 0 0 0 0-5H18"/><path d="M4 22h16"/><path d="M10 14.7V17c0 .5-.5 1-1 1.2C7.9 18.6 7 20 7 22"/><path d="M14 14.7V17c0 .5.5 1 1 1.2 1.1.4 2 1.8 2 3.8"/><path d="M18 2H6v7a6 6 0 0 0 12 0V2Z"/>"#;
    LIGHTBULB = "i-lightbulb", r#"<path d="M15 14c.2-1 .7-1.7 1.5-2.5 1-.9 1.5-2.2 1.5-3.5A6 6 0 0 0 6 8c0 1 .2 2.2 1.5 3.5.7.7 1.3 1.5 1.5 2.5"/><path d="M9 18h6"/><path d="M10 22h4"/>"#;
    HEART = "i-heart", r#"<path d="M19 14c1.5-1.5 3-3.2 3-5.5A5.5 5.5 0 0 0 16.5 3c-1.8 0-3 .5-4.5 2-1.5-1.5-2.7-2-4.5-2A5.5 5.5 0 0 0 2 8.5c0 2.3 1.5 4 3 5.5l7 7Z"/>"#;
    FLAG = "i-flag", r#"<path d="M4 15s1-1 4-1 5 2 8 2 4-1 4-1V3s-1 1-4 1-5-2-8-2-4 1-4 1Z"/><path d="M4 22v-7"/>"#;
    UPLOAD = "i-upload", r#"<path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><path d="m17 8-5-5-5 5"/><path d="M12 3v12"/>"#;
    TAG = "i-tag", r#"<path d="M12.6 2.6A2 2 0 0 0 11.2 2H4a2 2 0 0 0-2 2v7.2a2 2 0 0 0 .6 1.4l8.7 8.7a2.4 2.4 0 0 0 3.4 0l6.6-6.6a2.4 2.4 0 0 0 0-3.4Z"/><circle cx="7.5" cy="7.5" r="1" fill="currentColor"/>"#;
    FORWARD = "i-forward", r#"<path d="m15 5 5 5-5 5"/><path d="M4 19v-5a4 4 0 0 1 4-4h12"/>"#;
    CALENDAR = "i-calendar", r#"<rect x="3" y="5" width="18" height="16" rx="2"/><path d="M16 3v4"/><path d="M8 3v4"/><path d="M3 10h18"/>"#;
    BOT = "i-bot", r#"<path d="M12 8V4H8"/><rect x="4" y="8" width="16" height="12" rx="2"/><path d="M2 14h2"/><path d="M20 14h2"/><path d="M15 13v2"/><path d="M9 13v2"/>"#;
    KEY = "i-key", r#"<circle cx="8" cy="15" r="4.5"/><path d="m11.5 11.5 8.5-8.5"/><path d="m17 6 3 3"/><path d="m14.5 8.5 2 2"/>"#;
    WEBHOOK = "i-webhook", r#"<path d="M18 16.98h-5.99c-1.1 0-1.95.94-2.48 1.9A4 4 0 0 1 2 17c.01-.7.2-1.4.57-2"/><path d="m6 17 3.13-5.78c.53-.97.1-2.18-.5-3.1a4 4 0 1 1 6.89-4.06"/><path d="m12 6 3.13 5.73C15.66 12.7 16.9 13 18 13a4 4 0 0 1 0 8"/>"#;
}

#[cfg(test)]
mod tests {
    //! Unit tests for the bundled icon registry.

    use super::*;

    /// Checks that no two icons in [`ALL`] share a cache key name.
    #[test]
    fn names_are_unique_since_rune_caches_by_name() {
        let mut names: Vec<_> = ALL.iter().map(|icon| icon.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), ALL.len());
    }
}
