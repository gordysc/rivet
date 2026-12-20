//! Interactive message and modal blocks modelled on Slack's Block Kit.
//!
//! Apps attach [`Block`] arrays to channel messages, ephemeral messages, and modals alongside
//! plain [`mrkdwn`](crate::markup) fallback text that search, notifications, and older clients use.
//!
//! # Forward compatibility with unknown types
//!
//! Every tagged enum in this module ([`Block`], [`SectionAccessory`], [`ActionElement`],
//! [`ContextElement`], [`InputElement`], and [`ButtonStyle`]) defines an `#[serde(other)] Unknown`
//! variant. When a client reads a message or event written by a newer server that adds a new block
//! or element kind, deserialisation succeeds with `Unknown` instead of failing the whole message or
//! gateway stream; clients simply skip unknown blocks and show the message's fallback text.
//!
//! On input at the server edge, [`validate_message_blocks`] and [`validate_modal_blocks`] refuse any
//! `Unknown` block, element, or style with an error naming the offending block index so apps catch
//! typos immediately.

use std::collections::{BTreeMap, HashSet};

use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{ApiError, ChannelId, FileId, MemberId};

/// Maximum blocks allowed in one channel or ephemeral message.
pub const MAX_BLOCKS_PER_MESSAGE: usize = 50;

/// Maximum blocks allowed in one modal view.
pub const MAX_BLOCKS_PER_MODAL: usize = 100;

/// Maximum total serialized JSON bytes allowed for one block array (64 KiB).
pub const MAX_BLOCKS_JSON_BYTES: usize = 64 * 1024;

/// Maximum JSON nesting depth allowed for a block array.
pub const MAX_BLOCK_DEPTH: usize = 8;

/// Maximum character length of a `block_id`.
pub const MAX_BLOCK_ID_LEN: usize = 255;

/// Maximum character length of an `action_id`.
pub const MAX_ACTION_ID_LEN: usize = 255;

/// Maximum character length of a section block's primary text.
pub const MAX_SECTION_TEXT_LEN: usize = 3_000;

/// Maximum fields in one section block.
pub const MAX_SECTION_FIELDS: usize = 10;

/// Maximum character length of one section field's text.
pub const MAX_FIELD_TEXT_LEN: usize = 2_000;

/// Maximum character length of a header block's plain text.
pub const MAX_HEADER_TEXT_LEN: usize = 150;

/// Maximum elements in one context block.
pub const MAX_CONTEXT_ELEMENTS: usize = 10;

/// Maximum character length of one text element in a context block.
pub const MAX_CONTEXT_TEXT_LEN: usize = 2_000;

/// Maximum interactive elements in one actions block.
pub const MAX_ACTIONS_ELEMENTS: usize = 25;

/// Maximum total images (image blocks, section image accessories, and context images) in one block array.
pub const MAX_IMAGES_PER_BLOCK_LIST: usize = 10;

/// Maximum character length of an image's `alt_text`.
pub const MAX_IMAGE_ALT_TEXT_LEN: usize = 2_000;

/// Maximum character length of an image block's optional `title`.
pub const MAX_IMAGE_TITLE_LEN: usize = 2_000;

/// Maximum character length of a button label.
pub const MAX_BUTTON_TEXT_LEN: usize = 75;

/// Maximum character length of a button's `value`.
pub const MAX_BUTTON_VALUE_LEN: usize = 2_000;

/// Maximum character length of a button, overflow, or image URL.
pub const MAX_BLOCK_URL_LEN: usize = 2_048;

/// Maximum character length of an input or select placeholder.
pub const MAX_PLACEHOLDER_LEN: usize = 150;

/// Maximum options in a static select menu.
pub const MAX_SELECT_OPTIONS: usize = 100;

/// Maximum options in a checkboxes or radio buttons element.
pub const MAX_CHOICE_OPTIONS: usize = 10;

/// Minimum options in an overflow menu.
pub const MIN_OVERFLOW_OPTIONS: usize = 2;

/// Maximum options in an overflow menu.
pub const MAX_OVERFLOW_OPTIONS: usize = 5;

/// Maximum character length of an option's label text.
pub const MAX_OPTION_TEXT_LEN: usize = 75;

/// Maximum character length of an option's optional description.
pub const MAX_OPTION_DESC_LEN: usize = 75;

/// Maximum character length of an option's `value`.
pub const MAX_OPTION_VALUE_LEN: usize = 150;

/// Maximum character length of an input block's `label`.
pub const MAX_INPUT_LABEL_LEN: usize = 2_000;

/// Maximum character length of an input block's optional `hint`.
pub const MAX_INPUT_HINT_LEN: usize = 2_000;

/// Maximum character length of a plain-text input value.
pub const MAX_INPUT_VALUE_LEN: usize = 3_000;

/// Maximum character length of a confirmation dialog's `title`.
pub const MAX_CONFIRM_TITLE_LEN: usize = 100;

/// Maximum character length of a confirmation dialog's `text`.
pub const MAX_CONFIRM_TEXT_LEN: usize = 300;

/// Maximum character length of a confirmation dialog's `confirm` or `deny` button label.
pub const MAX_CONFIRM_BUTTON_LEN: usize = 30;

/// A text leaf inside a block: either unformatted plain text or Rivet `mrkdwn`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TextObject {
    /// Unformatted single- or multi-line text.
    PlainText {
        /// Text content to display.
        text: String,
        /// Whether `:emoji:` shortcodes should render as emoji.
        #[serde(default, skip_serializing_if = "is_false")]
        emoji: bool,
    },
    /// Formatted Rivet `mrkdwn` text.
    Mrkdwn {
        /// Text content in Rivet `mrkdwn`.
        text: String,
        /// When `true`, disables automatic link and mention detection.
        #[serde(default, skip_serializing_if = "is_false")]
        verbatim: bool,
    },
    /// A text object type added by a newer server.
    #[serde(other)]
    Unknown,
}

impl TextObject {
    /// Builds a [`TextObject::PlainText`] value.
    #[must_use]
    pub fn plain(text: impl Into<String>) -> Self {
        Self::PlainText { text: text.into(), emoji: false }
    }

    /// Builds a [`TextObject::Mrkdwn`] value.
    #[must_use]
    pub fn mrkdwn(text: impl Into<String>) -> Self {
        Self::Mrkdwn { text: text.into(), verbatim: false }
    }

    /// Borrows the inner text string, or `None` for [`Self::Unknown`].
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::PlainText { text, .. } | Self::Mrkdwn { text, .. } => Some(text.as_str()),
            Self::Unknown => None,
        }
    }

    /// Returns `true` when this value is [`Self::PlainText`].
    #[must_use]
    pub const fn is_plain_text(&self) -> bool {
        matches!(self, Self::PlainText { .. })
    }
}

/// Visual emphasis for a button or confirmation dialog action.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ButtonStyle {
    /// Standard neutral button styling.
    #[default]
    Default,
    /// Emphasised positive or primary action styling.
    Primary,
    /// Destructive action styling.
    Danger,
    /// A button style added by a newer server.
    #[serde(other)]
    Unknown,
}

/// Confirmation prompt shown by the client before firing an interactive element.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ConfirmDialog {
    /// Short plain-text heading for the confirmation prompt.
    pub title: TextObject,
    /// Explanation of the action being confirmed (`plain_text` or `mrkdwn`).
    pub text: TextObject,
    /// Plain-text label for the accept button.
    pub confirm: TextObject,
    /// Plain-text label for the cancel button.
    pub deny: TextObject,
    /// Optional visual style for the accept button.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<ButtonStyle>,
}

/// One selectable option in a static select, checkboxes, or radio buttons element.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SelectOption {
    /// Plain-text label shown to the user.
    pub text: TextObject,
    /// Opaque option value sent back to the app when chosen.
    pub value: String,
    /// Optional short plain-text description shown below `text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<TextObject>,
}

/// One menu item inside an [`OverflowElement`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct OverflowOption {
    /// Plain-text label shown in the overflow menu.
    pub text: TextObject,
    /// Opaque option value sent back to the app when chosen.
    pub value: String,
    /// Optional `http` or `https` URL opened by the client when chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Image fields shared by [`Block::Image`], [`SectionAccessory::Image`], and [`ContextElement::Image`].
///
/// Apps supply either [`image_url`](Self::image_url) (fetched and re-encoded server-side) or
/// [`file_id`](Self::file_id) (a workspace image file). Before storing or sending blocks to
/// clients, the server clears `image_url` and sets [`image`](Self::image) to an internal Rivet
/// path (`/apps/images/{id}` or `/files/{id}`) so a reader's computer never contacts a foreign host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct BlockImage {
    /// External image URL supplied by an app; fetched server-side and cleared before delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    /// Workspace image file ID supplied by an app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<FileId>,
    /// Internal server path (`/apps/images/{id}` or `/files/{id}`) written by Rivet for clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Accessibility text describing the image.
    pub alt_text: String,
}

/// Clickable button element.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ButtonElement {
    /// Unique identifier for this button within its block.
    pub action_id: String,
    /// Plain-text label shown on the button.
    pub text: TextObject,
    /// Optional opaque payload echoed to the app when pressed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Optional `http` or `https` link opened when pressed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Optional visual style (`default`, `primary`, or `danger`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<ButtonStyle>,
    /// Optional confirmation prompt displayed before firing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<ConfirmDialog>,
}

/// Drop-down menu with app-defined static options.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct StaticSelectElement {
    /// Unique identifier for this control within its block.
    pub action_id: String,
    /// Optional plain-text placeholder shown before a choice is made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<TextObject>,
    /// Allowed choices, each with a unique `value`.
    pub options: Vec<SelectOption>,
    /// Optional initially selected option `value` (must match one entry in `options`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_option: Option<String>,
    /// Optional confirmation prompt displayed before firing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<ConfirmDialog>,
}

/// Drop-down menu that selects one workspace member visible to the caller.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MemberSelectElement {
    /// Unique identifier for this control within its block.
    pub action_id: String,
    /// Optional plain-text placeholder shown before a choice is made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<TextObject>,
    /// Optional initially selected member ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_member: Option<MemberId>,
    /// Optional confirmation prompt displayed before firing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<ConfirmDialog>,
}

/// Drop-down menu that selects one workspace channel readable by the caller.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ChannelSelectElement {
    /// Unique identifier for this control within its block.
    pub action_id: String,
    /// Optional plain-text placeholder shown before a choice is made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<TextObject>,
    /// Optional initially selected channel ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_channel: Option<ChannelId>,
    /// Optional confirmation prompt displayed before firing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<ConfirmDialog>,
}

/// Compact `...` menu holding two to five options.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct OverflowElement {
    /// Unique identifier for this control within its block.
    pub action_id: String,
    /// Between [`MIN_OVERFLOW_OPTIONS`] and [`MAX_OVERFLOW_OPTIONS`] menu items.
    pub options: Vec<OverflowOption>,
    /// Optional confirmation prompt displayed before firing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<ConfirmDialog>,
}

/// Calendar date picker using ISO `YYYY-MM-DD` strings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DatePickerElement {
    /// Unique identifier for this control within its block.
    pub action_id: String,
    /// Optional plain-text placeholder shown when empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<TextObject>,
    /// Optional initial calendar date in `YYYY-MM-DD` format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_date: Option<String>,
    /// Optional confirmation prompt displayed before firing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<ConfirmDialog>,
}

/// 24-hour time-of-day picker using `HH:MM` strings (`00:00` through `23:59`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TimePickerElement {
    /// Unique identifier for this control within its block.
    pub action_id: String,
    /// Optional plain-text placeholder shown when empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<TextObject>,
    /// Optional initial time in 24-hour `HH:MM` format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_time: Option<String>,
    /// Optional confirmation prompt displayed before firing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<ConfirmDialog>,
}

/// Multi-select checkbox group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CheckboxesElement {
    /// Unique identifier for this control within its block.
    pub action_id: String,
    /// Between 1 and [`MAX_CHOICE_OPTIONS`] checkbox choices.
    pub options: Vec<SelectOption>,
    /// Option `value` strings checked initially; each must appear in `options`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub initial_options: Vec<String>,
    /// Optional confirmation prompt displayed before firing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<ConfirmDialog>,
}

/// Single-select radio button group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RadioButtonsElement {
    /// Unique identifier for this control within its block.
    pub action_id: String,
    /// Between 1 and [`MAX_CHOICE_OPTIONS`] radio choices.
    pub options: Vec<SelectOption>,
    /// Optional initially selected option `value`; must appear in `options`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_option: Option<String>,
    /// Optional confirmation prompt displayed before firing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<ConfirmDialog>,
}

/// Single-line or multi-line plain-text input field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PlainTextInputElement {
    /// Unique identifier for this input within its block.
    pub action_id: String,
    /// Optional plain-text placeholder shown when empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<TextObject>,
    /// Optional initial text pre-filled in the input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_value: Option<String>,
    /// Whether newlines are allowed in this input.
    #[serde(default, skip_serializing_if = "is_false")]
    pub multiline: bool,
    /// Optional minimum character count required when submitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_length: Option<u32>,
    /// Optional maximum character count allowed (capped by [`MAX_INPUT_VALUE_LEN`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_length: Option<u32>,
}

/// Trailing accessory element attached to a [`Block::Section`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SectionAccessory {
    /// Clickable button.
    Button(ButtonElement),
    /// Static option menu.
    StaticSelect(StaticSelectElement),
    /// Workspace member picker.
    MemberSelect(MemberSelectElement),
    /// Workspace channel picker.
    ChannelSelect(ChannelSelectElement),
    /// Compact overflow menu.
    Overflow(OverflowElement),
    /// Calendar date picker.
    #[serde(rename = "datepicker")]
    DatePicker(DatePickerElement),
    /// 24-hour time picker.
    #[serde(rename = "timepicker")]
    TimePicker(TimePickerElement),
    /// Multi-select checkboxes.
    Checkboxes(CheckboxesElement),
    /// Single-select radio buttons.
    RadioButtons(RadioButtonsElement),
    /// Inline thumbnail image.
    Image(BlockImage),
    /// An accessory type added by a newer server.
    #[serde(other)]
    Unknown,
}

/// Interactive control placed inside a [`Block::Actions`] row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ActionElement {
    /// Clickable button.
    Button(ButtonElement),
    /// Static option menu.
    StaticSelect(StaticSelectElement),
    /// Workspace member picker.
    MemberSelect(MemberSelectElement),
    /// Workspace channel picker.
    ChannelSelect(ChannelSelectElement),
    /// Compact overflow menu.
    Overflow(OverflowElement),
    /// Calendar date picker.
    #[serde(rename = "datepicker")]
    DatePicker(DatePickerElement),
    /// 24-hour time picker.
    #[serde(rename = "timepicker")]
    TimePicker(TimePickerElement),
    /// Multi-select checkboxes.
    Checkboxes(CheckboxesElement),
    /// Single-select radio buttons.
    RadioButtons(RadioButtonsElement),
    /// An action element type added by a newer server.
    #[serde(other)]
    Unknown,
}

/// Small metadata element placed inside a [`Block::Context`] footer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContextElement {
    /// Plain text item.
    PlainText {
        /// Text content.
        text: String,
        /// Whether `:emoji:` shortcodes should render as emoji.
        #[serde(default, skip_serializing_if = "is_false")]
        emoji: bool,
    },
    /// Rivet `mrkdwn` item.
    Mrkdwn {
        /// Formatted `mrkdwn` text.
        text: String,
        /// When `true`, disables automatic link and mention detection.
        #[serde(default, skip_serializing_if = "is_false")]
        verbatim: bool,
    },
    /// Small inline image.
    Image(BlockImage),
    /// A context element type added by a newer server.
    #[serde(other)]
    Unknown,
}

/// Form control placed inside a [`Block::Input`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputElement {
    /// Single-line or multi-line plain-text input.
    PlainTextInput(PlainTextInputElement),
    /// Static option menu.
    StaticSelect(StaticSelectElement),
    /// Workspace member picker.
    MemberSelect(MemberSelectElement),
    /// Workspace channel picker.
    ChannelSelect(ChannelSelectElement),
    /// Calendar date picker.
    #[serde(rename = "datepicker")]
    DatePicker(DatePickerElement),
    /// 24-hour time picker.
    #[serde(rename = "timepicker")]
    TimePicker(TimePickerElement),
    /// Multi-select checkboxes.
    Checkboxes(CheckboxesElement),
    /// Single-select radio buttons.
    RadioButtons(RadioButtonsElement),
    /// An input element type added by a newer server.
    #[serde(other)]
    Unknown,
}

/// One top-level layout block inside a message or modal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    /// Rich text block with optional two-column fields and an optional right-side accessory.
    Section {
        /// Stable identifier for this block within its message or modal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        block_id: Option<String>,
        /// Optional primary text (`plain_text` or `mrkdwn`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<TextObject>,
        /// Optional short text fields laid out in columns (up to [`MAX_SECTION_FIELDS`]).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        fields: Vec<TextObject>,
        /// Optional interactive control or thumbnail aligned beside the text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        accessory: Option<SectionAccessory>,
    },
    /// Prominent plain-text heading.
    Header {
        /// Stable identifier for this block within its message or modal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        block_id: Option<String>,
        /// Plain-text heading (up to [`MAX_HEADER_TEXT_LEN`] characters).
        text: TextObject,
    },
    /// Horizontal visual separator between sections.
    Divider {
        /// Stable identifier for this block within its message or modal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        block_id: Option<String>,
    },
    /// Compact row of muted text and small images.
    Context {
        /// Stable identifier for this block within its message or modal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        block_id: Option<String>,
        /// Between 1 and [`MAX_CONTEXT_ELEMENTS`] inline text or image items.
        elements: Vec<ContextElement>,
    },
    /// Standalone image block with accessibility text and an optional title.
    Image {
        /// Stable identifier for this block within its message or modal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        block_id: Option<String>,
        /// Image source and accessibility text.
        #[serde(flatten)]
        image: BlockImage,
        /// Optional plain-text title displayed above the image.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<TextObject>,
    },
    /// Horizontal row of interactive controls.
    Actions {
        /// Stable identifier for this block within its message or modal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        block_id: Option<String>,
        /// Between 1 and [`MAX_ACTIONS_ELEMENTS`] interactive controls.
        elements: Vec<ActionElement>,
    },
    /// Labelled form input block used primarily in modals.
    Input {
        /// Stable identifier for this block within its message or modal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        block_id: Option<String>,
        /// Plain-text label shown above the control.
        label: TextObject,
        /// The interactive input control.
        element: InputElement,
        /// Optional plain-text helper text shown below the control.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hint: Option<TextObject>,
        /// When `true`, submitting a modal without a value in this field is allowed.
        #[serde(default, skip_serializing_if = "is_false")]
        optional: bool,
        /// When `true`, changing this input fires an immediate interaction in addition to submit.
        #[serde(default, skip_serializing_if = "is_false")]
        dispatch_action: bool,
    },
    /// A block type added by a newer server; ignored by older clients and rejected on write.
    #[serde(other)]
    Unknown,
}

/// Value produced by a user interacting with one block control or submitting a modal field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ActionValue {
    /// User pressed a button.
    Button {
        /// Button's configured `value`, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
    },
    /// User chose one option from a static select menu.
    StaticSelect {
        /// Selected option's `value`.
        selected: String,
    },
    /// User chose a workspace member from a member select menu.
    MemberSelect {
        /// Selected member ID.
        selected: MemberId,
    },
    /// User chose a workspace channel from a channel select menu.
    ChannelSelect {
        /// Selected channel ID.
        selected: ChannelId,
    },
    /// User chose one option from an overflow menu.
    Overflow {
        /// Selected option's `value`.
        selected: String,
    },
    /// User picked a calendar date (`YYYY-MM-DD`).
    #[serde(rename = "datepicker")]
    DatePicker {
        /// Selected date string in `YYYY-MM-DD` format.
        selected: String,
    },
    /// User picked a 24-hour time (`HH:MM`).
    #[serde(rename = "timepicker")]
    TimePicker {
        /// Selected time string in `HH:MM` format.
        selected: String,
    },
    /// User toggled checkboxes; may be empty when every box is unchecked.
    Checkboxes {
        /// Selected option `value` strings, each unique.
        #[serde(default)]
        selected: Vec<String>,
    },
    /// User chose one radio button option.
    RadioButtons {
        /// Selected option's `value`.
        selected: String,
    },
    /// User entered text into a plain-text input.
    PlainTextInput {
        /// Submitted text value.
        value: String,
    },
}

/// Borrowed view of one interactive control found by [`find_action_element`].
#[derive(Clone, Copy, Debug)]
pub enum FoundElement<'a> {
    /// Clickable button.
    Button(&'a ButtonElement),
    /// Static option menu.
    StaticSelect(&'a StaticSelectElement),
    /// Workspace member picker.
    MemberSelect(&'a MemberSelectElement),
    /// Workspace channel picker.
    ChannelSelect(&'a ChannelSelectElement),
    /// Compact overflow menu.
    Overflow(&'a OverflowElement),
    /// Calendar date picker.
    DatePicker(&'a DatePickerElement),
    /// 24-hour time picker.
    TimePicker(&'a TimePickerElement),
    /// Multi-select checkboxes.
    Checkboxes(&'a CheckboxesElement),
    /// Single-select radio buttons.
    RadioButtons(&'a RadioButtonsElement),
    /// Plain-text input.
    PlainTextInput(&'a PlainTextInputElement),
}

/// Helper for `skip_serializing_if` on boolean fields that default to `false`.
#[expect(clippy::trivially_copy_pass_by_ref, reason = "serde's skip_serializing_if always passes a reference")]
const fn is_false(flag: &bool) -> bool {
    !*flag
}

/// Returns the explicit `block_id` of `block`, if set.
#[must_use]
pub fn block_id(block: &Block) -> Option<&str> {
    match block {
        Block::Section { block_id, .. }
        | Block::Header { block_id, .. }
        | Block::Divider { block_id }
        | Block::Context { block_id, .. }
        | Block::Image { block_id, .. }
        | Block::Actions { block_id, .. }
        | Block::Input { block_id, .. } => block_id.as_deref(),
        Block::Unknown => None,
    }
}

/// Assigns deterministic unique `block_id` values (`"block_0"`, `"block_1"`, ...) to every block
/// whose `block_id` is omitted, without colliding with any caller-supplied `block_id`.
pub fn normalize_block_ids(blocks: &mut [Block]) {
    let mut used: HashSet<String> = blocks.iter().filter_map(|b| block_id(b).map(str::to_owned)).collect();
    let mut next_index = 0usize;
    for block in blocks {
        let slot = match block {
            Block::Section { block_id, .. }
            | Block::Header { block_id, .. }
            | Block::Divider { block_id }
            | Block::Context { block_id, .. }
            | Block::Image { block_id, .. }
            | Block::Actions { block_id, .. }
            | Block::Input { block_id, .. } => block_id,
            Block::Unknown => continue,
        };
        if slot.is_none() {
            loop {
                let candidate = format!("block_{next_index}");
                next_index += 1;
                if used.insert(candidate.clone()) {
                    *slot = Some(candidate);
                    break;
                }
            }
        }
    }
}

/// Validates a block array submitted for a channel or ephemeral message.
///
/// # Errors
///
/// Returns [`ApiError`] with [`ErrorCode::Invalid`](crate::ErrorCode::Invalid) naming the first
/// invalid block when any count, length, depth, byte size, uniqueness, format, or type check fails.
pub fn validate_message_blocks(blocks: &[Block]) -> Result<(), ApiError> {
    validate_blocks_with_limit(blocks, MAX_BLOCKS_PER_MESSAGE, false)
}

/// Validates a block array submitted for a modal view (which may hold up to
/// [`MAX_BLOCKS_PER_MODAL`] blocks).
///
/// # Errors
///
/// Returns [`ApiError`] with [`ErrorCode::Invalid`](crate::ErrorCode::Invalid) naming the first
/// invalid block when any validation rule fails.
pub fn validate_modal_blocks(blocks: &[Block]) -> Result<(), ApiError> {
    if blocks.is_empty() {
        return Err(ApiError::invalid("Add at least one block to the modal view."));
    }
    validate_blocks_with_limit(blocks, MAX_BLOCKS_PER_MODAL, true)
}

/// Validates a block array with a custom maximum block count.
///
/// When `allow_input_without_dispatch` is `false` (message context), `input` blocks are still
/// accepted so interactive messages can embed inputs, and every block is checked against all
/// structural, count, length, depth, and serialized byte-size rules.
///
/// # Errors
///
/// Returns [`ApiError`] naming the exact block index when any check fails.
pub fn validate_blocks_with_limit(blocks: &[Block], max_blocks: usize, _is_modal: bool) -> Result<(), ApiError> {
    if blocks.len() > max_blocks {
        return Err(ApiError::invalid(format!("Too many blocks. Use at most {max_blocks} blocks.")));
    }

    // Check serialized byte size and JSON nesting depth once at the edge.
    let value = serde_json::to_value(blocks).map_err(|_| ApiError::invalid("Those blocks could not be encoded as JSON."))?;
    let bytes = serde_json::to_vec(&value).map_err(|_| ApiError::invalid("Those blocks could not be encoded as JSON."))?;
    if bytes.len() > MAX_BLOCKS_JSON_BYTES {
        return Err(ApiError::invalid(format!("Blocks exceed the {MAX_BLOCKS_JSON_BYTES}-byte limit. Shorten the block payload.")));
    }
    let depth = json_depth(&value);
    if depth > MAX_BLOCK_DEPTH {
        return Err(ApiError::invalid(format!("Blocks exceed the maximum nesting depth of {MAX_BLOCK_DEPTH}.")));
    }

    let mut seen_block_ids: HashSet<&str> = HashSet::new();
    let mut image_count: usize = 0;

    for (idx, block) in blocks.iter().enumerate() {
        let mut seen_action_ids: HashSet<&str> = HashSet::new();

        if let Some(bid) = block_id(block) {
            validate_identifier(bid, MAX_BLOCK_ID_LEN, &format!("Block {idx} block_id"))?;
            if !seen_block_ids.insert(bid) {
                return Err(ApiError::invalid(format!("Block {idx} reuses a block_id that is already used in another block.")));
            }
        }

        match block {
            Block::Section { text, fields, accessory, .. } => {
                if text.is_none() && fields.is_empty() {
                    return Err(ApiError::invalid(format!("Block {idx} section must include text or at least one field.")));
                }
                if let Some(text) = text {
                    validate_text_object(text, MAX_SECTION_TEXT_LEN, false, &format!("Block {idx} section text"))?;
                }
                if fields.len() > MAX_SECTION_FIELDS {
                    return Err(ApiError::invalid(format!("Block {idx} section has too many fields. Use at most {MAX_SECTION_FIELDS}.")));
                }
                for (fidx, field) in fields.iter().enumerate() {
                    validate_text_object(field, MAX_FIELD_TEXT_LEN, false, &format!("Block {idx} field {fidx}"))?;
                }
                if let Some(acc) = accessory {
                    validate_section_accessory(acc, idx, &mut seen_action_ids, &mut image_count)?;
                }
            }
            Block::Header { text, .. } => {
                validate_text_object(text, MAX_HEADER_TEXT_LEN, true, &format!("Block {idx} header text"))?;
            }
            Block::Divider { .. } => {}
            Block::Context { elements, .. } => {
                if elements.is_empty() || elements.len() > MAX_CONTEXT_ELEMENTS {
                    return Err(ApiError::invalid(format!("Block {idx} context must have 1 to {MAX_CONTEXT_ELEMENTS} elements.")));
                }
                for (eidx, elem) in elements.iter().enumerate() {
                    let loc = format!("Block {idx} context element {eidx}");
                    match elem {
                        ContextElement::PlainText { text, .. } | ContextElement::Mrkdwn { text, .. } => {
                            validate_non_empty_text(text, MAX_CONTEXT_TEXT_LEN, &loc)?;
                        }
                        ContextElement::Image(img) => {
                            image_count += 1;
                            validate_image(img, &loc)?;
                        }
                        ContextElement::Unknown => {
                            return Err(ApiError::invalid(format!("{loc} has an unsupported element type.")));
                        }
                    }
                }
            }
            Block::Image { image, title, .. } => {
                image_count += 1;
                validate_image(image, &format!("Block {idx} image"))?;
                if let Some(title) = title {
                    validate_text_object(title, MAX_IMAGE_TITLE_LEN, true, &format!("Block {idx} image title"))?;
                }
            }
            Block::Actions { elements, .. } => {
                if elements.is_empty() || elements.len() > MAX_ACTIONS_ELEMENTS {
                    return Err(ApiError::invalid(format!("Block {idx} actions must have 1 to {MAX_ACTIONS_ELEMENTS} elements.")));
                }
                for (eidx, elem) in elements.iter().enumerate() {
                    validate_action_element(elem, idx, eidx, &mut seen_action_ids)?;
                }
            }
            Block::Input { label, element, hint, .. } => {
                validate_text_object(label, MAX_INPUT_LABEL_LEN, true, &format!("Block {idx} input label"))?;
                if let Some(hint) = hint {
                    validate_text_object(hint, MAX_INPUT_HINT_LEN, true, &format!("Block {idx} input hint"))?;
                }
                validate_input_element(element, idx, &mut seen_action_ids)?;
            }
            Block::Unknown => {
                return Err(ApiError::invalid(format!("Block {idx} has an unsupported block type.")));
            }
        }

        if image_count > MAX_IMAGES_PER_BLOCK_LIST {
            return Err(ApiError::invalid(format!("Block {idx} exceeds the limit of {MAX_IMAGES_PER_BLOCK_LIST} images per block list.")));
        }
    }

    Ok(())
}

/// Measures the maximum nesting depth of a [`serde_json::Value`].
fn json_depth(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Array(items) => 1 + items.iter().map(json_depth).max().unwrap_or(0),
        serde_json::Value::Object(map) => 1 + map.values().map(json_depth).max().unwrap_or(0),
        _ => 1,
    }
}

/// Validates a non-empty single-line identifier such as `block_id` or `action_id`.
fn validate_identifier(raw: &str, max_len: usize, loc: &str) -> Result<(), ApiError> {
    if raw.is_empty() || raw.chars().count() > max_len {
        return Err(ApiError::invalid(format!("{loc} must be 1 to {max_len} characters.")));
    }
    if raw.chars().any(char::is_control) {
        return Err(ApiError::invalid(format!("{loc} must stay on one line.")));
    }
    Ok(())
}

/// Validates a non-empty text string up to `max_len` characters.
fn validate_non_empty_text(text: &str, max_len: usize, loc: &str) -> Result<(), ApiError> {
    if text.trim().is_empty() {
        return Err(ApiError::invalid(format!("{loc} cannot be empty.")));
    }
    if text.chars().count() > max_len {
        return Err(ApiError::invalid(format!("{loc} is too long. Use up to {max_len} characters.")));
    }
    Ok(())
}

/// Validates a [`TextObject`], optionally requiring `plain_text`.
fn validate_text_object(obj: &TextObject, max_len: usize, plain_only: bool, loc: &str) -> Result<(), ApiError> {
    match obj {
        TextObject::PlainText { text, .. } => validate_non_empty_text(text, max_len, loc),
        TextObject::Mrkdwn { text, .. } => {
            if plain_only {
                return Err(ApiError::invalid(format!("{loc} must use type plain_text.")));
            }
            validate_non_empty_text(text, max_len, loc)
        }
        TextObject::Unknown => Err(ApiError::invalid(format!("{loc} has an unsupported text type."))),
    }
}

/// Validates an optional [`ButtonStyle`], rejecting [`ButtonStyle::Unknown`].
fn validate_button_style(style: Option<ButtonStyle>, loc: &str) -> Result<(), ApiError> {
    if matches!(style, Some(ButtonStyle::Unknown)) {
        return Err(ApiError::invalid(format!("{loc} has an unsupported button style.")));
    }
    Ok(())
}

/// Validates a [`ConfirmDialog`].
fn validate_confirm(confirm: &ConfirmDialog, loc: &str) -> Result<(), ApiError> {
    validate_text_object(&confirm.title, MAX_CONFIRM_TITLE_LEN, true, &format!("{loc} confirm title"))?;
    validate_text_object(&confirm.text, MAX_CONFIRM_TEXT_LEN, false, &format!("{loc} confirm text"))?;
    validate_text_object(&confirm.confirm, MAX_CONFIRM_BUTTON_LEN, true, &format!("{loc} confirm button"))?;
    validate_text_object(&confirm.deny, MAX_CONFIRM_BUTTON_LEN, true, &format!("{loc} confirm deny button"))?;
    validate_button_style(confirm.style, &format!("{loc} confirm"))?;
    Ok(())
}

/// Validates a clickable `http` or `https` URL on a button or overflow option.
///
/// # Errors
///
/// Returns [`ApiError`] when the URL is empty, too long, contains control characters, or uses a
/// scheme other than `http` or `https`.
pub fn validate_action_url(raw: &str, loc: &str) -> Result<(), ApiError> {
    if raw.is_empty() || raw.chars().count() > MAX_BLOCK_URL_LEN || raw.chars().any(char::is_control) {
        return Err(ApiError::invalid(format!("{loc} URL must be a valid web link up to {MAX_BLOCK_URL_LEN} characters.")));
    }
    let parsed = Url::parse(raw).map_err(|_| ApiError::invalid(format!("{loc} URL must be a valid http or https link.")))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host().is_none() {
        return Err(ApiError::invalid(format!("{loc} URL must start with http:// or https://.")));
    }
    Ok(())
}

/// Validates a [`BlockImage`]: requires `alt_text` and either an `image_url`, a `file_id`, or an
/// existing internal server path (never both `image_url` and `file_id`).
fn validate_image(img: &BlockImage, loc: &str) -> Result<(), ApiError> {
    validate_non_empty_text(&img.alt_text, MAX_IMAGE_ALT_TEXT_LEN, &format!("{loc} alt_text"))?;
    match (&img.image_url, img.file_id, &img.image) {
        (Some(url), None, None) => validate_action_url(url, loc),
        (None, Some(_), None) => Ok(()),
        // A client can send a resolved file back unchanged. The server checks access again.
        (None, Some(id), Some(path)) if *path == format!("/files/{id}") => Ok(()),
        (None, Some(_), Some(_)) => Err(ApiError::invalid(format!("{loc} must use the path for its file ID."))),
        (None, None, Some(path)) if path.starts_with("/apps/images/") || path.starts_with("/files/") => {
            if path.chars().any(char::is_control) || path.len() > 256 {
                return Err(ApiError::invalid(format!("{loc} has an invalid internal image path.")));
            }
            Ok(())
        }
        (Some(_), Some(_), _) => Err(ApiError::invalid(format!("{loc} must set either image_url or file_id, not both."))),
        (_, _, Some(_)) => Err(ApiError::invalid(format!("{loc} cannot set image alongside image_url or file_id."))),
        (None, None, None) => Err(ApiError::invalid(format!("{loc} must include image_url or file_id."))),
    }
}

/// Validates an ISO calendar date string `YYYY-MM-DD`.
///
/// # Errors
///
/// Returns [`ApiError`] when `raw` is not a valid calendar date in `YYYY-MM-DD` format.
pub fn validate_date(raw: &str, loc: &str) -> Result<(), ApiError> {
    let bytes = raw.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return Err(ApiError::invalid(format!("{loc} must use YYYY-MM-DD format.")));
    }
    raw.parse::<Date>().map_err(|_| ApiError::invalid(format!("{loc} is not a valid calendar date.")))?;
    Ok(())
}

/// Validates a 24-hour time string `HH:MM` (`00:00` through `23:59`).
///
/// # Errors
///
/// Returns [`ApiError`] when `raw` is not a valid 24-hour `HH:MM` time.
pub fn validate_time(raw: &str, loc: &str) -> Result<(), ApiError> {
    let bytes = raw.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' {
        return Err(ApiError::invalid(format!("{loc} must use 24-hour HH:MM format.")));
    }
    let hour: u8 = raw[0..2].parse().map_err(|_| ApiError::invalid(format!("{loc} must use 24-hour HH:MM format.")))?;
    let minute: u8 = raw[3..5].parse().map_err(|_| ApiError::invalid(format!("{loc} must use 24-hour HH:MM format.")))?;
    if hour > 23 || minute > 59 {
        return Err(ApiError::invalid(format!("{loc} must be between 00:00 and 23:59.")));
    }
    Ok(())
}

/// Registers an `action_id` in `seen` for the current block, rejecting duplicates.
fn register_action_id<'a>(action_id: &'a str, seen: &mut HashSet<&'a str>, loc: &str) -> Result<(), ApiError> {
    validate_identifier(action_id, MAX_ACTION_ID_LEN, &format!("{loc} action_id"))?;
    if !seen.insert(action_id) {
        return Err(ApiError::invalid(format!("{loc} reuses an action_id already used in this block.")));
    }
    Ok(())
}

/// Validates a [`ButtonElement`].
fn validate_button<'a>(btn: &'a ButtonElement, seen: &mut HashSet<&'a str>, loc: &str) -> Result<(), ApiError> {
    register_action_id(&btn.action_id, seen, loc)?;
    validate_text_object(&btn.text, MAX_BUTTON_TEXT_LEN, true, &format!("{loc} button text"))?;
    if let Some(value) = &btn.value
        && value.chars().count() > MAX_BUTTON_VALUE_LEN
    {
        return Err(ApiError::invalid(format!("{loc} button value is too long. Use up to {MAX_BUTTON_VALUE_LEN} characters.")));
    }
    if let Some(url) = &btn.url {
        validate_action_url(url, &format!("{loc} button"))?;
    }
    validate_button_style(btn.style, loc)?;
    if let Some(confirm) = &btn.confirm {
        validate_confirm(confirm, loc)?;
    }
    Ok(())
}

/// Validates a list of [`SelectOption`] values and returns the set of valid option values.
fn validate_select_options<'a>(options: &'a [SelectOption], max_options: usize, loc: &str) -> Result<HashSet<&'a str>, ApiError> {
    if options.is_empty() || options.len() > max_options {
        return Err(ApiError::invalid(format!("{loc} must have 1 to {max_options} options.")));
    }
    let mut values = HashSet::with_capacity(options.len());
    for (oidx, opt) in options.iter().enumerate() {
        let oloc = format!("{loc} option {oidx}");
        validate_text_object(&opt.text, MAX_OPTION_TEXT_LEN, true, &format!("{oloc} text"))?;
        validate_identifier(&opt.value, MAX_OPTION_VALUE_LEN, &format!("{oloc} value"))?;
        if let Some(desc) = &opt.description {
            validate_text_object(desc, MAX_OPTION_DESC_LEN, true, &format!("{oloc} description"))?;
        }
        if !values.insert(opt.value.as_str()) {
            return Err(ApiError::invalid(format!("{oloc} reuses a value that is already in this list.")));
        }
    }
    Ok(values)
}

/// Validates a [`StaticSelectElement`].
fn validate_static_select<'a>(el: &'a StaticSelectElement, seen: &mut HashSet<&'a str>, loc: &str) -> Result<(), ApiError> {
    register_action_id(&el.action_id, seen, loc)?;
    if let Some(placeholder) = &el.placeholder {
        validate_text_object(placeholder, MAX_PLACEHOLDER_LEN, true, &format!("{loc} placeholder"))?;
    }
    let values = validate_select_options(&el.options, MAX_SELECT_OPTIONS, loc)?;
    if let Some(initial) = &el.initial_option
        && !values.contains(initial.as_str())
    {
        return Err(ApiError::invalid(format!("{loc} initial_option must match one of its options.")));
    }
    if let Some(confirm) = &el.confirm {
        validate_confirm(confirm, loc)?;
    }
    Ok(())
}

/// Validates a [`MemberSelectElement`].
fn validate_member_select<'a>(el: &'a MemberSelectElement, seen: &mut HashSet<&'a str>, loc: &str) -> Result<(), ApiError> {
    register_action_id(&el.action_id, seen, loc)?;
    if let Some(placeholder) = &el.placeholder {
        validate_text_object(placeholder, MAX_PLACEHOLDER_LEN, true, &format!("{loc} placeholder"))?;
    }
    if let Some(confirm) = &el.confirm {
        validate_confirm(confirm, loc)?;
    }
    Ok(())
}

/// Validates a [`ChannelSelectElement`].
fn validate_channel_select<'a>(el: &'a ChannelSelectElement, seen: &mut HashSet<&'a str>, loc: &str) -> Result<(), ApiError> {
    register_action_id(&el.action_id, seen, loc)?;
    if let Some(placeholder) = &el.placeholder {
        validate_text_object(placeholder, MAX_PLACEHOLDER_LEN, true, &format!("{loc} placeholder"))?;
    }
    if let Some(confirm) = &el.confirm {
        validate_confirm(confirm, loc)?;
    }
    Ok(())
}

/// Validates an [`OverflowElement`].
fn validate_overflow<'a>(el: &'a OverflowElement, seen: &mut HashSet<&'a str>, loc: &str) -> Result<(), ApiError> {
    register_action_id(&el.action_id, seen, loc)?;
    if el.options.len() < MIN_OVERFLOW_OPTIONS || el.options.len() > MAX_OVERFLOW_OPTIONS {
        return Err(ApiError::invalid(format!("{loc} must have {MIN_OVERFLOW_OPTIONS} to {MAX_OVERFLOW_OPTIONS} options.")));
    }
    let mut values = HashSet::with_capacity(el.options.len());
    for (oidx, opt) in el.options.iter().enumerate() {
        let oloc = format!("{loc} option {oidx}");
        validate_text_object(&opt.text, MAX_OPTION_TEXT_LEN, true, &format!("{oloc} text"))?;
        validate_identifier(&opt.value, MAX_OPTION_VALUE_LEN, &format!("{oloc} value"))?;
        if let Some(url) = &opt.url {
            validate_action_url(url, &oloc)?;
        }
        if !values.insert(opt.value.as_str()) {
            return Err(ApiError::invalid(format!("{oloc} reuses a value that is already in this overflow menu.")));
        }
    }
    if let Some(confirm) = &el.confirm {
        validate_confirm(confirm, loc)?;
    }
    Ok(())
}

/// Validates a [`DatePickerElement`].
fn validate_datepicker<'a>(el: &'a DatePickerElement, seen: &mut HashSet<&'a str>, loc: &str) -> Result<(), ApiError> {
    register_action_id(&el.action_id, seen, loc)?;
    if let Some(placeholder) = &el.placeholder {
        validate_text_object(placeholder, MAX_PLACEHOLDER_LEN, true, &format!("{loc} placeholder"))?;
    }
    if let Some(date) = &el.initial_date {
        validate_date(date, &format!("{loc} initial_date"))?;
    }
    if let Some(confirm) = &el.confirm {
        validate_confirm(confirm, loc)?;
    }
    Ok(())
}

/// Validates a [`TimePickerElement`].
fn validate_timepicker<'a>(el: &'a TimePickerElement, seen: &mut HashSet<&'a str>, loc: &str) -> Result<(), ApiError> {
    register_action_id(&el.action_id, seen, loc)?;
    if let Some(placeholder) = &el.placeholder {
        validate_text_object(placeholder, MAX_PLACEHOLDER_LEN, true, &format!("{loc} placeholder"))?;
    }
    if let Some(time) = &el.initial_time {
        validate_time(time, &format!("{loc} initial_time"))?;
    }
    if let Some(confirm) = &el.confirm {
        validate_confirm(confirm, loc)?;
    }
    Ok(())
}

/// Validates a [`CheckboxesElement`].
fn validate_checkboxes<'a>(el: &'a CheckboxesElement, seen: &mut HashSet<&'a str>, loc: &str) -> Result<(), ApiError> {
    register_action_id(&el.action_id, seen, loc)?;
    let values = validate_select_options(&el.options, MAX_CHOICE_OPTIONS, loc)?;
    let mut seen_initial = HashSet::with_capacity(el.initial_options.len());
    for initial in &el.initial_options {
        if !values.contains(initial.as_str()) {
            return Err(ApiError::invalid(format!("{loc} initial_options must match its options.")));
        }
        if !seen_initial.insert(initial.as_str()) {
            return Err(ApiError::invalid(format!("{loc} initial_options cannot repeat an option.")));
        }
    }
    if let Some(confirm) = &el.confirm {
        validate_confirm(confirm, loc)?;
    }
    Ok(())
}

/// Validates a [`RadioButtonsElement`].
fn validate_radio_buttons<'a>(el: &'a RadioButtonsElement, seen: &mut HashSet<&'a str>, loc: &str) -> Result<(), ApiError> {
    register_action_id(&el.action_id, seen, loc)?;
    let values = validate_select_options(&el.options, MAX_CHOICE_OPTIONS, loc)?;
    if let Some(initial) = &el.initial_option
        && !values.contains(initial.as_str())
    {
        return Err(ApiError::invalid(format!("{loc} initial_option must match one of its options.")));
    }
    if let Some(confirm) = &el.confirm {
        validate_confirm(confirm, loc)?;
    }
    Ok(())
}

/// Validates a [`PlainTextInputElement`].
fn validate_plain_text_input<'a>(el: &'a PlainTextInputElement, seen: &mut HashSet<&'a str>, loc: &str) -> Result<(), ApiError> {
    register_action_id(&el.action_id, seen, loc)?;
    if let Some(placeholder) = &el.placeholder {
        validate_text_object(placeholder, MAX_PLACEHOLDER_LEN, true, &format!("{loc} placeholder"))?;
    }
    let max_limit = u32::try_from(MAX_INPUT_VALUE_LEN).unwrap_or(u32::MAX);
    if let Some(min) = el.min_length
        && min > max_limit
    {
        return Err(ApiError::invalid(format!("{loc} min_length cannot exceed {MAX_INPUT_VALUE_LEN}.")));
    }
    if let Some(max) = el.max_length
        && (max == 0 || max > max_limit)
    {
        return Err(ApiError::invalid(format!("{loc} max_length must be between 1 and {MAX_INPUT_VALUE_LEN}.")));
    }
    if let (Some(min), Some(max)) = (el.min_length, el.max_length)
        && min > max
    {
        return Err(ApiError::invalid(format!("{loc} min_length cannot be greater than max_length.")));
    }
    if let Some(initial) = &el.initial_value {
        let len = initial.chars().count();
        if len > MAX_INPUT_VALUE_LEN {
            return Err(ApiError::invalid(format!("{loc} initial_value is too long. Use up to {MAX_INPUT_VALUE_LEN} characters.")));
        }
        if !el.multiline && initial.contains(['\n', '\r']) {
            return Err(ApiError::invalid(format!("{loc} initial_value must stay on one line unless multiline is true.")));
        }
    }
    Ok(())
}

/// Validates a [`SectionAccessory`].
fn validate_section_accessory<'a>(
    acc: &'a SectionAccessory,
    block_idx: usize,
    seen: &mut HashSet<&'a str>,
    image_count: &mut usize,
) -> Result<(), ApiError> {
    let loc = format!("Block {block_idx} accessory");
    match acc {
        SectionAccessory::Button(el) => validate_button(el, seen, &loc),
        SectionAccessory::StaticSelect(el) => validate_static_select(el, seen, &loc),
        SectionAccessory::MemberSelect(el) => validate_member_select(el, seen, &loc),
        SectionAccessory::ChannelSelect(el) => validate_channel_select(el, seen, &loc),
        SectionAccessory::Overflow(el) => validate_overflow(el, seen, &loc),
        SectionAccessory::DatePicker(el) => validate_datepicker(el, seen, &loc),
        SectionAccessory::TimePicker(el) => validate_timepicker(el, seen, &loc),
        SectionAccessory::Checkboxes(el) => validate_checkboxes(el, seen, &loc),
        SectionAccessory::RadioButtons(el) => validate_radio_buttons(el, seen, &loc),
        SectionAccessory::Image(img) => {
            *image_count += 1;
            validate_image(img, &loc)
        }
        SectionAccessory::Unknown => Err(ApiError::invalid(format!("{loc} has an unsupported accessory type."))),
    }
}

/// Validates an [`ActionElement`].
fn validate_action_element<'a>(
    el: &'a ActionElement,
    block_idx: usize,
    elem_idx: usize,
    seen: &mut HashSet<&'a str>,
) -> Result<(), ApiError> {
    let loc = format!("Block {block_idx} element {elem_idx}");
    match el {
        ActionElement::Button(btn) => validate_button(btn, seen, &loc),
        ActionElement::StaticSelect(s) => validate_static_select(s, seen, &loc),
        ActionElement::MemberSelect(s) => validate_member_select(s, seen, &loc),
        ActionElement::ChannelSelect(s) => validate_channel_select(s, seen, &loc),
        ActionElement::Overflow(o) => validate_overflow(o, seen, &loc),
        ActionElement::DatePicker(d) => validate_datepicker(d, seen, &loc),
        ActionElement::TimePicker(t) => validate_timepicker(t, seen, &loc),
        ActionElement::Checkboxes(c) => validate_checkboxes(c, seen, &loc),
        ActionElement::RadioButtons(r) => validate_radio_buttons(r, seen, &loc),
        ActionElement::Unknown => Err(ApiError::invalid(format!("{loc} has an unsupported element type."))),
    }
}

/// Validates an [`InputElement`].
fn validate_input_element<'a>(el: &'a InputElement, block_idx: usize, seen: &mut HashSet<&'a str>) -> Result<(), ApiError> {
    let loc = format!("Block {block_idx} input element");
    match el {
        InputElement::PlainTextInput(t) => validate_plain_text_input(t, seen, &loc),
        InputElement::StaticSelect(s) => validate_static_select(s, seen, &loc),
        InputElement::MemberSelect(s) => validate_member_select(s, seen, &loc),
        InputElement::ChannelSelect(s) => validate_channel_select(s, seen, &loc),
        InputElement::DatePicker(d) => validate_datepicker(d, seen, &loc),
        InputElement::TimePicker(t) => validate_timepicker(t, seen, &loc),
        InputElement::Checkboxes(c) => validate_checkboxes(c, seen, &loc),
        InputElement::RadioButtons(r) => validate_radio_buttons(r, seen, &loc),
        InputElement::Unknown => Err(ApiError::invalid(format!("{loc} has an unsupported element type."))),
    }
}

/// Finds the interactive control identified by `(target_block_id, target_action_id)` inside
/// `blocks`.
#[must_use]
pub fn find_action_element<'a>(blocks: &'a [Block], target_block_id: &str, target_action_id: &str) -> Option<FoundElement<'a>> {
    for block in blocks {
        if block_id(block) != Some(target_block_id) {
            continue;
        }
        match block {
            Block::Section { accessory: Some(acc), .. } => match acc {
                SectionAccessory::Button(el) if el.action_id == target_action_id => return Some(FoundElement::Button(el)),
                SectionAccessory::StaticSelect(el) if el.action_id == target_action_id => return Some(FoundElement::StaticSelect(el)),
                SectionAccessory::MemberSelect(el) if el.action_id == target_action_id => return Some(FoundElement::MemberSelect(el)),
                SectionAccessory::ChannelSelect(el) if el.action_id == target_action_id => return Some(FoundElement::ChannelSelect(el)),
                SectionAccessory::Overflow(el) if el.action_id == target_action_id => return Some(FoundElement::Overflow(el)),
                SectionAccessory::DatePicker(el) if el.action_id == target_action_id => return Some(FoundElement::DatePicker(el)),
                SectionAccessory::TimePicker(el) if el.action_id == target_action_id => return Some(FoundElement::TimePicker(el)),
                SectionAccessory::Checkboxes(el) if el.action_id == target_action_id => return Some(FoundElement::Checkboxes(el)),
                SectionAccessory::RadioButtons(el) if el.action_id == target_action_id => return Some(FoundElement::RadioButtons(el)),
                _ => {}
            },
            Block::Actions { elements, .. } => {
                for elem in elements {
                    match elem {
                        ActionElement::Button(el) if el.action_id == target_action_id => return Some(FoundElement::Button(el)),
                        ActionElement::StaticSelect(el) if el.action_id == target_action_id => return Some(FoundElement::StaticSelect(el)),
                        ActionElement::MemberSelect(el) if el.action_id == target_action_id => return Some(FoundElement::MemberSelect(el)),
                        ActionElement::ChannelSelect(el) if el.action_id == target_action_id => {
                            return Some(FoundElement::ChannelSelect(el));
                        }
                        ActionElement::Overflow(el) if el.action_id == target_action_id => return Some(FoundElement::Overflow(el)),
                        ActionElement::DatePicker(el) if el.action_id == target_action_id => return Some(FoundElement::DatePicker(el)),
                        ActionElement::TimePicker(el) if el.action_id == target_action_id => return Some(FoundElement::TimePicker(el)),
                        ActionElement::Checkboxes(el) if el.action_id == target_action_id => return Some(FoundElement::Checkboxes(el)),
                        ActionElement::RadioButtons(el) if el.action_id == target_action_id => return Some(FoundElement::RadioButtons(el)),
                        _ => {}
                    }
                }
            }
            Block::Input { element, .. } => match element {
                InputElement::PlainTextInput(el) if el.action_id == target_action_id => return Some(FoundElement::PlainTextInput(el)),
                InputElement::StaticSelect(el) if el.action_id == target_action_id => return Some(FoundElement::StaticSelect(el)),
                InputElement::MemberSelect(el) if el.action_id == target_action_id => return Some(FoundElement::MemberSelect(el)),
                InputElement::ChannelSelect(el) if el.action_id == target_action_id => return Some(FoundElement::ChannelSelect(el)),
                InputElement::DatePicker(el) if el.action_id == target_action_id => return Some(FoundElement::DatePicker(el)),
                InputElement::TimePicker(el) if el.action_id == target_action_id => return Some(FoundElement::TimePicker(el)),
                InputElement::Checkboxes(el) if el.action_id == target_action_id => return Some(FoundElement::Checkboxes(el)),
                InputElement::RadioButtons(el) if el.action_id == target_action_id => return Some(FoundElement::RadioButtons(el)),
                _ => {}
            },
            _ => {}
        }
    }
    None
}

/// Validates that `value` matches the control `element` and picks only from its allowed options,
/// lengths, or date/time formats.
///
/// Server callers must additionally check that any [`ActionValue::MemberSelect`] or
/// [`ActionValue::ChannelSelect`] ID refers to a member or channel the acting user may access.
///
/// # Errors
///
/// Returns [`ApiError`] with [`ErrorCode::Invalid`](crate::ErrorCode::Invalid) when the value
/// kind does not match `element` or lies outside its allowed options or bounds.
pub fn validate_action_value(element: FoundElement<'_>, value: &ActionValue) -> Result<(), ApiError> {
    match (element, value) {
        (FoundElement::Button(btn), ActionValue::Button { value: supplied }) => {
            if supplied.as_deref() != btn.value.as_deref() {
                return Err(ApiError::invalid("That button value does not match the message."));
            }
            Ok(())
        }
        (FoundElement::StaticSelect(sel), ActionValue::StaticSelect { selected }) => {
            if !sel.options.iter().any(|opt| opt.value == *selected) {
                return Err(ApiError::invalid("That selection is not one of the available options."));
            }
            Ok(())
        }
        (FoundElement::MemberSelect(_), ActionValue::MemberSelect { .. })
        | (FoundElement::ChannelSelect(_), ActionValue::ChannelSelect { .. }) => Ok(()),
        (FoundElement::Overflow(ov), ActionValue::Overflow { selected }) => {
            if !ov.options.iter().any(|opt| opt.value == *selected) {
                return Err(ApiError::invalid("That menu choice is not one of the available options."));
            }
            Ok(())
        }
        (FoundElement::DatePicker(_), ActionValue::DatePicker { selected }) => validate_date(selected, "Selected date"),
        (FoundElement::TimePicker(_), ActionValue::TimePicker { selected }) => validate_time(selected, "Selected time"),
        (FoundElement::Checkboxes(cb), ActionValue::Checkboxes { selected }) => {
            let mut seen = HashSet::with_capacity(selected.len());
            for item in selected {
                if !cb.options.iter().any(|opt| opt.value == *item) {
                    return Err(ApiError::invalid("One of the selected checkboxes is not a valid option."));
                }
                if !seen.insert(item.as_str()) {
                    return Err(ApiError::invalid("A checkbox option cannot be selected more than once."));
                }
            }
            Ok(())
        }
        (FoundElement::RadioButtons(rb), ActionValue::RadioButtons { selected }) => {
            if !rb.options.iter().any(|opt| opt.value == *selected) {
                return Err(ApiError::invalid("That radio choice is not one of the available options."));
            }
            Ok(())
        }
        (FoundElement::PlainTextInput(input), ActionValue::PlainTextInput { value: text }) => {
            let len = text.chars().count();
            if len > MAX_INPUT_VALUE_LEN {
                return Err(ApiError::invalid(format!("Input text is too long. Use up to {MAX_INPUT_VALUE_LEN} characters.")));
            }
            if !input.multiline && text.contains(['\n', '\r']) {
                return Err(ApiError::invalid("This input must stay on one line."));
            }
            if let Some(min) = input.min_length
                && len < min as usize
            {
                return Err(ApiError::invalid(format!("Enter at least {min} characters.")));
            }
            if let Some(max) = input.max_length
                && len > max as usize
            {
                return Err(ApiError::invalid(format!("Enter at most {max} characters.")));
            }
            Ok(())
        }
        _ => Err(ApiError::invalid("That value does not match the interactive control.")),
    }
}

/// Validates submitted modal form `values` against all [`Block::Input`] blocks in `blocks`.
///
/// Checks that every submitted `(block_id, action_id)` belongs to an input block in `blocks`, that
/// every required (`optional == false`) input has a non-empty value, and that every value passes
/// [`validate_action_value`]. Returns all member and channel IDs selected so the server can verify
/// visibility permissions.
///
/// # Errors
///
/// Returns [`ApiError`] with [`ErrorCode::Invalid`](crate::ErrorCode::Invalid) when a required
/// field is missing, an unknown field is submitted, or any value fails validation.
pub fn validate_modal_values(
    blocks: &[Block],
    values: &BTreeMap<String, BTreeMap<String, ActionValue>>,
) -> Result<(Vec<MemberId>, Vec<ChannelId>), ApiError> {
    let mut expected_inputs: BTreeMap<&str, (&str, &InputElement, bool)> = BTreeMap::new();
    for block in blocks {
        if let Block::Input { block_id: Some(bid), element, optional, .. } = block {
            let aid = match element {
                InputElement::PlainTextInput(e) => e.action_id.as_str(),
                InputElement::StaticSelect(e) => e.action_id.as_str(),
                InputElement::MemberSelect(e) => e.action_id.as_str(),
                InputElement::ChannelSelect(e) => e.action_id.as_str(),
                InputElement::DatePicker(e) => e.action_id.as_str(),
                InputElement::TimePicker(e) => e.action_id.as_str(),
                InputElement::Checkboxes(e) => e.action_id.as_str(),
                InputElement::RadioButtons(e) => e.action_id.as_str(),
                InputElement::Unknown => continue,
            };
            expected_inputs.insert(bid.as_str(), (aid, element, *optional));
        }
    }

    let mut members = Vec::new();
    let mut channels = Vec::new();

    for (bid, actions) in values {
        let Some(&(expected_aid, element, optional)) = expected_inputs.get(bid.as_str()) else {
            return Err(ApiError::invalid(format!("Block {bid} is not an input in this modal.")));
        };
        for (aid, val) in actions {
            if aid != expected_aid {
                return Err(ApiError::invalid(format!("Block {bid} does not contain action {aid}.")));
            }
            let found = match element {
                InputElement::PlainTextInput(e) => FoundElement::PlainTextInput(e),
                InputElement::StaticSelect(e) => FoundElement::StaticSelect(e),
                InputElement::MemberSelect(e) => FoundElement::MemberSelect(e),
                InputElement::ChannelSelect(e) => FoundElement::ChannelSelect(e),
                InputElement::DatePicker(e) => FoundElement::DatePicker(e),
                InputElement::TimePicker(e) => FoundElement::TimePicker(e),
                InputElement::Checkboxes(e) => FoundElement::Checkboxes(e),
                InputElement::RadioButtons(e) => FoundElement::RadioButtons(e),
                InputElement::Unknown => continue,
            };
            // Allow an empty plain-text string when the field is optional and not subject to min_length.
            if optional && matches!(val, ActionValue::PlainTextInput { value } if value.is_empty()) {
                continue;
            }
            validate_action_value(found, val)?;
            match val {
                ActionValue::MemberSelect { selected } => members.push(*selected),
                ActionValue::ChannelSelect { selected } => channels.push(*selected),
                _ => {}
            }
        }
    }

    for (&bid, &(aid, _, optional)) in &expected_inputs {
        if optional {
            continue;
        }
        let provided = values.get(bid).and_then(|actions| actions.get(aid));
        let missing = match provided {
            None => true,
            Some(ActionValue::PlainTextInput { value }) => value.trim().is_empty(),
            Some(ActionValue::Checkboxes { selected }) => selected.is_empty(),
            Some(_) => false,
        };
        if missing {
            return Err(ApiError::invalid(format!("Fill in required field {bid} before submitting.")));
        }
    }

    Ok((members, channels))
}

/// Extracts readable fallback text from `blocks` for search, notifications, and older clients when
/// an app omits `text`.
#[must_use]
pub fn fallback_text(blocks: &[Block]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for block in blocks {
        match block {
            Block::Header { text, .. } => {
                if let Some(t) = text.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    parts.push(t.to_owned());
                }
            }
            Block::Section { text, fields, .. } => {
                let mut lines = Vec::new();
                if let Some(t) = text.as_ref().and_then(TextObject::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                    lines.push(t.to_owned());
                }
                for field in fields {
                    if let Some(t) = field.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        lines.push(t.to_owned());
                    }
                }
                if !lines.is_empty() {
                    parts.push(lines.join("\n"));
                }
            }
            Block::Context { elements, .. } => {
                let items: Vec<&str> = elements
                    .iter()
                    .filter_map(|e| match e {
                        ContextElement::PlainText { text, .. } | ContextElement::Mrkdwn { text, .. } => {
                            let trimmed = text.trim();
                            (!trimmed.is_empty()).then_some(trimmed)
                        }
                        ContextElement::Image(img) => {
                            let trimmed = img.alt_text.trim();
                            (!trimmed.is_empty()).then_some(trimmed)
                        }
                        ContextElement::Unknown => None,
                    })
                    .collect();
                if !items.is_empty() {
                    parts.push(items.join(" · "));
                }
            }
            Block::Image { image, title, .. } => {
                let label = title
                    .as_ref()
                    .and_then(TextObject::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| image.alt_text.trim());
                if !label.is_empty() {
                    parts.push(label.to_owned());
                }
            }
            Block::Input { label, .. } => {
                if let Some(t) = label.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    parts.push(t.to_owned());
                }
            }
            Block::Divider { .. } | Block::Actions { .. } | Block::Unknown => {}
        }
    }
    let joined = parts.join("\n\n");
    if joined.chars().count() <= crate::message::MAX_TEXT { joined } else { joined.chars().take(crate::message::MAX_TEXT).collect() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_option(label: &str, value: &str) -> SelectOption {
        SelectOption { text: TextObject::plain(label), value: value.into(), description: None }
    }

    #[test]
    fn valid_blocks_round_trip_and_normalize_ids() {
        let mut blocks = vec![
            Block::Header { block_id: None, text: TextObject::plain("Release v2.4") },
            Block::Section {
                block_id: Some("summary".into()),
                text: Some(TextObject::mrkdwn("Ready to ship *v2.4*")),
                fields: vec![TextObject::mrkdwn("*Env:* prod"), TextObject::plain("Owner: Ada")],
                accessory: Some(SectionAccessory::Button(ButtonElement {
                    action_id: "approve".into(),
                    text: TextObject::plain("Approve"),
                    value: Some("v2.4".into()),
                    url: None,
                    style: Some(ButtonStyle::Primary),
                    confirm: Some(ConfirmDialog {
                        title: TextObject::plain("Ship release?"),
                        text: TextObject::mrkdwn("This deploys *v2.4* to prod."),
                        confirm: TextObject::plain("Ship"),
                        deny: TextObject::plain("Cancel"),
                        style: Some(ButtonStyle::Danger),
                    }),
                })),
            },
            Block::Divider { block_id: None },
            Block::Image {
                block_id: None,
                image: BlockImage { image_url: None, file_id: Some(FileId::new()), image: None, alt_text: "Build graph".into() },
                title: Some(TextObject::plain("Metrics")),
            },
            Block::Actions {
                block_id: None,
                elements: vec![
                    ActionElement::StaticSelect(StaticSelectElement {
                        action_id: "region".into(),
                        placeholder: Some(TextObject::plain("Region")),
                        options: vec![sample_option("US", "us"), sample_option("EU", "eu")],
                        initial_option: Some("us".into()),
                        confirm: None,
                    }),
                    ActionElement::MemberSelect(MemberSelectElement {
                        action_id: "reviewer".into(),
                        placeholder: None,
                        initial_member: None,
                        confirm: None,
                    }),
                    ActionElement::ChannelSelect(ChannelSelectElement {
                        action_id: "target_chan".into(),
                        placeholder: None,
                        initial_channel: None,
                        confirm: None,
                    }),
                    ActionElement::Overflow(OverflowElement {
                        action_id: "more".into(),
                        options: vec![
                            OverflowOption {
                                text: TextObject::plain("Logs"),
                                value: "logs".into(),
                                url: Some("https://ci.example/1".into()),
                            },
                            OverflowOption { text: TextObject::plain("Abort"), value: "abort".into(), url: None },
                        ],
                        confirm: None,
                    }),
                    ActionElement::DatePicker(DatePickerElement {
                        action_id: "ship_date".into(),
                        placeholder: None,
                        initial_date: Some("2026-12-19".into()),
                        confirm: None,
                    }),
                    ActionElement::TimePicker(TimePickerElement {
                        action_id: "ship_time".into(),
                        placeholder: None,
                        initial_time: Some("14:30".into()),
                        confirm: None,
                    }),
                    ActionElement::Checkboxes(CheckboxesElement {
                        action_id: "checks".into(),
                        options: vec![sample_option("Notify", "notify"), sample_option("Tag", "tag")],
                        initial_options: vec!["notify".into()],
                        confirm: None,
                    }),
                    ActionElement::RadioButtons(RadioButtonsElement {
                        action_id: "mode".into(),
                        options: vec![sample_option("Canary", "canary"), sample_option("Full", "full")],
                        initial_option: Some("canary".into()),
                        confirm: None,
                    }),
                ],
            },
            Block::Context { block_id: None, elements: vec![ContextElement::Mrkdwn { text: "Triggered by CI".into(), verbatim: false }] },
        ];

        validate_message_blocks(&blocks).unwrap();
        normalize_block_ids(&mut blocks);
        assert_eq!(block_id(&blocks[0]), Some("block_0"));
        assert_eq!(block_id(&blocks[1]), Some("summary"));
        assert_eq!(block_id(&blocks[2]), Some("block_1"));

        let json = serde_json::to_string(&blocks).unwrap();
        let decoded: Vec<Block> = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, blocks);

        assert!(fallback_text(&blocks).contains("Release v2.4"));
        assert!(fallback_text(&blocks).contains("Triggered by CI"));
    }

    #[test]
    fn unknown_types_decode_for_clients_but_fail_edge_validation() {
        let raw = r#"[{"type":"future_chart","data":[1,2,3]}]"#;
        let blocks: Vec<Block> = serde_json::from_str(raw).unwrap();
        assert_eq!(blocks, vec![Block::Unknown]);
        let err = validate_message_blocks(&blocks).unwrap_err();
        assert!(err.message.contains("Block 0"), "got: {}", err.message);

        let raw_el = r#"[{"type":"actions","elements":[{"type":"future_slider","action_id":"x"}]}]"#;
        let blocks: Vec<Block> = serde_json::from_str(raw_el).unwrap();
        let err = validate_message_blocks(&blocks).unwrap_err();
        assert!(err.message.contains("Block 0 element 0"), "got: {}", err.message);
    }

    #[test]
    fn validation_rejects_limits_and_names_the_offending_block() {
        // Too many blocks.
        let many: Vec<Block> = (0..=MAX_BLOCKS_PER_MESSAGE).map(|_| Block::Divider { block_id: None }).collect();
        assert!(validate_message_blocks(&many).is_err());

        // Empty section.
        let err = validate_message_blocks(&[Block::Section { block_id: None, text: None, fields: vec![], accessory: None }]).unwrap_err();
        assert!(err.message.contains("Block 0"));

        // Mrkdwn header.
        let err = validate_message_blocks(&[Block::Header { block_id: None, text: TextObject::mrkdwn("*bold*") }]).unwrap_err();
        assert!(err.message.contains("Block 0"));

        // Overlong header.
        let err = validate_message_blocks(&[
            Block::Divider { block_id: None },
            Block::Header { block_id: None, text: TextObject::plain("x".repeat(MAX_HEADER_TEXT_LEN + 1)) },
        ])
        .unwrap_err();
        assert!(err.message.contains("Block 1"));

        // Duplicate block_id.
        let err =
            validate_message_blocks(&[Block::Divider { block_id: Some("dup".into()) }, Block::Divider { block_id: Some("dup".into()) }])
                .unwrap_err();
        assert!(err.message.contains("Block 1"));

        // Bad date & time.
        assert!(validate_date("2026-02-29", "Date").is_err());
        assert!(validate_date("2028-02-29", "Date").is_ok());
        assert!(validate_time("24:00", "Time").is_err());
        assert!(validate_time("23:59", "Time").is_ok());

        // Overflow needs >= 2 options.
        let err = validate_message_blocks(&[Block::Actions {
            block_id: None,
            elements: vec![ActionElement::Overflow(OverflowElement {
                action_id: "o".into(),
                options: vec![OverflowOption { text: TextObject::plain("One"), value: "1".into(), url: None }],
                confirm: None,
            })],
        }])
        .unwrap_err();
        assert!(err.message.contains("Block 0 element 0"));

        // Button URL scheme check.
        assert!(validate_action_url("javascript:alert(1)", "Button").is_err());
        assert!(validate_action_url("https://example.com/ok", "Button").is_ok());

        // Image with both image_url and file_id.
        let err = validate_message_blocks(&[Block::Image {
            block_id: None,
            image: BlockImage {
                image_url: Some("https://example.com/a.png".into()),
                file_id: Some(FileId::new()),
                image: None,
                alt_text: "pic".into(),
            },
            title: None,
        }])
        .unwrap_err();
        assert!(err.message.contains("Block 0"));
    }

    #[test]
    fn action_lookup_and_value_validation_enforce_options_and_types() {
        let blocks = vec![Block::Actions {
            block_id: Some("b1".into()),
            elements: vec![
                ActionElement::StaticSelect(StaticSelectElement {
                    action_id: "pick".into(),
                    placeholder: None,
                    options: vec![sample_option("A", "a"), sample_option("B", "b")],
                    initial_option: None,
                    confirm: None,
                }),
                ActionElement::Button(ButtonElement {
                    action_id: "go".into(),
                    text: TextObject::plain("Go"),
                    value: Some("expected".into()),
                    url: None,
                    style: None,
                    confirm: None,
                }),
            ],
        }];

        let sel = find_action_element(&blocks, "b1", "pick").unwrap();
        assert!(validate_action_value(sel, &ActionValue::StaticSelect { selected: "a".into() }).is_ok());
        assert!(validate_action_value(sel, &ActionValue::StaticSelect { selected: "c".into() }).is_err());
        assert!(validate_action_value(sel, &ActionValue::Button { value: None }).is_err());

        let btn = find_action_element(&blocks, "b1", "go").unwrap();
        assert!(validate_action_value(btn, &ActionValue::Button { value: Some("expected".into()) }).is_ok());
        assert!(validate_action_value(btn, &ActionValue::Button { value: Some("tampered".into()) }).is_err());

        assert!(find_action_element(&blocks, "b1", "missing").is_none());
    }

    #[test]
    fn modal_values_check_required_fields_and_lengths() {
        let blocks = vec![
            Block::Input {
                block_id: Some("title_block".into()),
                label: TextObject::plain("Title"),
                element: InputElement::PlainTextInput(PlainTextInputElement {
                    action_id: "title_in".into(),
                    placeholder: None,
                    initial_value: None,
                    multiline: false,
                    min_length: Some(3),
                    max_length: Some(20),
                }),
                hint: None,
                optional: false,
                dispatch_action: false,
            },
            Block::Input {
                block_id: Some("notes_block".into()),
                label: TextObject::plain("Notes"),
                element: InputElement::PlainTextInput(PlainTextInputElement {
                    action_id: "notes_in".into(),
                    placeholder: None,
                    initial_value: None,
                    multiline: true,
                    min_length: None,
                    max_length: None,
                }),
                hint: None,
                optional: true,
                dispatch_action: false,
            },
        ];

        validate_modal_blocks(&blocks).unwrap();

        // Missing required field.
        assert!(validate_modal_values(&blocks, &BTreeMap::new()).is_err());

        // Too short.
        let mut vals = BTreeMap::new();
        vals.insert("title_block".into(), BTreeMap::from([("title_in".into(), ActionValue::PlainTextInput { value: "hi".into() })]));
        assert!(validate_modal_values(&blocks, &vals).is_err());

        // Valid required field with omitted optional field.
        vals.insert(
            "title_block".into(),
            BTreeMap::from([("title_in".into(), ActionValue::PlainTextInput { value: "Valid title".into() })]),
        );
        assert!(validate_modal_values(&blocks, &vals).is_ok());
    }
}
