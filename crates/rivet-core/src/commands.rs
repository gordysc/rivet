//! Slash commands (built-in and app-registered), interactive message actions, modals, and
//! ephemeral messages.
//!
//! Built-in commands such as `/me`, `/topic`, and `/remind` run locally in the client through
//! existing API methods, while app commands send signed HTTPS callbacks to workspace apps. Both
//! share [`BUILT_IN_COMMANDS`] and [`parse_command`] here so clients and the server always agree
//! on command names and syntax.

use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::account::Secret;
use crate::blocks::{ActionValue, Block, validate_modal_blocks};
use crate::message::{MAX_TEXT, Message};
use crate::{ApiError, AppCommandId, BotAppId, ChannelId, Empty, EphemeralMessageId, MemberId, MessageId, ModalId, WorkspaceId, method};

/// Maximum character length of a slash command name (without the leading `/`).
pub const MAX_COMMAND_NAME: usize = 32;

/// Maximum character length of a slash command's short help description.
pub const MAX_COMMAND_DESCRIPTION: usize = 100;

/// Maximum character length of a slash command's argument usage hint.
pub const MAX_COMMAND_USAGE_HINT: usize = 100;

/// Maximum slash commands one app can register.
pub const MAX_COMMANDS_PER_APP: usize = 25;

/// Maximum slash commands across all apps in one workspace.
pub const MAX_COMMANDS_PER_WORKSPACE: usize = 200;

/// Maximum character length of the argument text passed when invoking a slash command.
pub const MAX_COMMAND_TEXT: usize = 4_000;

/// Maximum character length of a modal's `callback_id`.
pub const MAX_MODAL_CALLBACK_ID: usize = 255;

/// Maximum character length of a modal's `title`.
pub const MAX_MODAL_TITLE: usize = 48;

/// Maximum character length of a modal's `submit` or `close` button label.
pub const MAX_MODAL_BUTTON_LABEL: usize = 24;

/// Maximum character length of a modal's `private_metadata`.
pub const MAX_MODAL_PRIVATE_METADATA: usize = 3_000;

/// Maximum character length of one per-field error message returned on modal submission.
pub const MAX_MODAL_ERROR_LEN: usize = 300;

/// Maximum number of per-field errors returned in one modal submission response.
pub const MAX_MODAL_ERRORS: usize = 50;

/// Definition of one client-handled built-in slash command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltInCommand {
    /// Lowercase command name without the leading `/`.
    pub name: &'static str,
    /// Short help text shown in composer autocompletion.
    pub description: &'static str,
    /// Optional hint describing the expected arguments.
    pub usage_hint: &'static str,
}

/// Every built-in slash command handled by Rivet clients.
///
/// Apps cannot register any of these names in a workspace.
pub const BUILT_IN_COMMANDS: &[BuiltInCommand] = &[
    BuiltInCommand { name: "archive", description: "Archive this channel", usage_hint: "" },
    BuiltInCommand { name: "away", description: "Toggle your away status", usage_hint: "" },
    BuiltInCommand { name: "clear", description: "Clear your status", usage_hint: "" },
    BuiltInCommand { name: "dm", description: "Open a direct message", usage_hint: "@member [message]" },
    BuiltInCommand { name: "dnd", description: "Pause notifications", usage_hint: "[duration]" },
    BuiltInCommand { name: "help", description: "Show available slash commands", usage_hint: "" },
    BuiltInCommand { name: "invite", description: "Invite a member to this channel", usage_hint: "@member" },
    BuiltInCommand { name: "leave", description: "Leave this channel", usage_hint: "" },
    BuiltInCommand { name: "me", description: "Send an action message", usage_hint: "[action]" },
    BuiltInCommand { name: "mute", description: "Mute or unmute this channel", usage_hint: "" },
    BuiltInCommand { name: "purpose", description: "Set the channel purpose", usage_hint: "[new purpose]" },
    BuiltInCommand { name: "remind", description: "Set a reminder", usage_hint: "[what] [when]" },
    BuiltInCommand { name: "remove", description: "Remove a member from this channel", usage_hint: "@member" },
    BuiltInCommand { name: "rename", description: "Rename this channel", usage_hint: "[new-name]" },
    BuiltInCommand { name: "search", description: "Search messages and files", usage_hint: "[query]" },
    BuiltInCommand { name: "shrug", description: "Append a shrug to your message", usage_hint: "[message]" },
    BuiltInCommand { name: "status", description: "Set or clear your status", usage_hint: "[:emoji:] [status text]" },
    BuiltInCommand { name: "topic", description: "Set the channel topic", usage_hint: "[new topic]" },
    BuiltInCommand { name: "who", description: "List members in this channel", usage_hint: "" },
];

/// Looks up a built-in command by name (case-insensitive, with or without a leading `/`).
#[must_use]
pub fn find_built_in_command(name: &str) -> Option<&'static BuiltInCommand> {
    let clean = name.trim().strip_prefix('/').unwrap_or_else(|| name.trim());
    BUILT_IN_COMMANDS.iter().find(|cmd| cmd.name.eq_ignore_ascii_case(clean))
}

/// Reports whether `name` (with or without a leading `/`) is reserved by a built-in command.
#[must_use]
pub fn is_built_in_command(name: &str) -> bool {
    find_built_in_command(name).is_some()
}

/// Whether a parsed command targets a built-in client command or a workspace app command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandTarget {
    /// Handled locally by the client using existing Rivet API methods.
    BuiltIn(&'static BuiltInCommand),
    /// Handled by the server through `commands.run` for a registered workspace app.
    App,
}

/// Result of parsing a composer input line as a slash command with [`parse_command`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedCommand {
    /// Normalized lowercase command name without the leading `/`.
    pub name: String,
    /// Trimmed argument text following the command name and its separator whitespace.
    pub args: String,
    /// Whether this command is built-in or routed to a workspace app.
    pub target: CommandTarget,
}

/// Parses a composer input line as a slash command.
///
/// Returns `None` when `input` does not begin with `/`, starts with `//`, begins with a path like
/// `/usr/bin/env`, contains invalid command name characters, or exceeds [`MAX_COMMAND_NAME`].
/// Command names are ASCII alphanumeric plus `-` and `_`, starting with an ASCII letter or digit,
/// and normalised to lowercase.
#[must_use]
pub fn parse_command(input: &str) -> Option<ParsedCommand> {
    let rest = input.strip_prefix('/')?;
    if rest.is_empty() {
        return None;
    }

    // Read the command name up to the first ASCII whitespace or end of input.
    let end = rest.find(|c: char| c.is_ascii_whitespace()).unwrap_or(rest.len());
    let raw_name = &rest[..end];
    if raw_name.is_empty() || raw_name.len() > MAX_COMMAND_NAME {
        return None;
    }
    let bytes = raw_name.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return None;
    }
    if !bytes.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return None;
    }

    let name = raw_name.to_ascii_lowercase();
    let args = rest[end..].trim().to_owned();
    let target = match find_built_in_command(&name) {
        Some(builtin) => CommandTarget::BuiltIn(builtin),
        None => CommandTarget::App,
    };
    Some(ParsedCommand { name, args, target })
}

/// Splits a slash command's argument string into tokens, respecting single- and double-quoted
/// phrases and backslash escapes inside double quotes.
#[must_use]
pub fn split_args(args: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = args.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some('"') => match ch {
                '"' => quote = None,
                '\\' => {
                    if let Some(escaped) = chars.next() {
                        current.push(escaped);
                    }
                }
                other => current.push(other),
            },
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some(_) => unreachable!(),
            None => match ch {
                c if c.is_whitespace() => {
                    if in_token {
                        out.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                '"' | '\'' => {
                    quote = Some(ch);
                    in_token = true;
                }
                other => {
                    current.push(other);
                    in_token = true;
                }
            },
        }
    }
    if in_token {
        out.push(current);
    }
    out
}

/// Validates and normalises a slash command name (without leading `/`) for registration or lookup.
///
/// When `forbid_built_in` is `true`, built-in command names such as `me` and `topic` are rejected.
///
/// # Errors
///
/// Returns [`ApiError`] when the name is empty, too long, uses disallowed characters, or collides
/// with a built-in command while `forbid_built_in` is `true`.
pub fn check_command_name(raw: &str, forbid_built_in: bool) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    let without_slash = trimmed.strip_prefix('/').unwrap_or(trimmed);
    if without_slash.is_empty() || without_slash.len() > MAX_COMMAND_NAME {
        return Err(ApiError::invalid(format!("Command names must be 1 to {MAX_COMMAND_NAME} characters.")));
    }
    let bytes = without_slash.as_bytes();
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_uppercase() && !bytes[0].is_ascii_digit() {
        return Err(ApiError::invalid("Command names must start with a letter or number."));
    }
    if !bytes.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err(ApiError::invalid("Command names can use only letters, numbers, hyphens, and underscores."));
    }
    let normalized = without_slash.to_ascii_lowercase();
    if forbid_built_in && is_built_in_command(&normalized) {
        return Err(ApiError::invalid(format!("/{normalized} is a built-in command. Choose a different name.")));
    }
    Ok(normalized)
}

/// Validates and trims a slash command description.
///
/// # Errors
///
/// Returns [`ApiError`] when the description is empty, exceeds [`MAX_COMMAND_DESCRIPTION`], or
/// contains control characters.
pub fn check_command_description(input: &str) -> Result<String, ApiError> {
    let desc = input.trim();
    if desc.is_empty() || desc.chars().count() > MAX_COMMAND_DESCRIPTION {
        return Err(ApiError::invalid(format!("Give the command a description, in up to {MAX_COMMAND_DESCRIPTION} characters.")));
    }
    if desc.chars().any(char::is_control) {
        return Err(ApiError::invalid("Command descriptions must stay on one line."));
    }
    Ok(desc.to_owned())
}

/// Validates and trims a slash command usage hint (may be empty).
///
/// # Errors
///
/// Returns [`ApiError`] when the hint exceeds [`MAX_COMMAND_USAGE_HINT`] or contains control
/// characters.
pub fn check_command_usage_hint(input: &str) -> Result<String, ApiError> {
    let hint = input.trim();
    if hint.chars().count() > MAX_COMMAND_USAGE_HINT {
        return Err(ApiError::invalid(format!("Usage hints can be up to {MAX_COMMAND_USAGE_HINT} characters.")));
    }
    if hint.chars().any(char::is_control) {
        return Err(ApiError::invalid("Usage hints must stay on one line."));
    }
    Ok(hint.to_owned())
}

/// Validates argument text passed to `commands.run`. Never embeds the text in the error message.
///
/// # Errors
///
/// Returns [`ApiError`] when `input` exceeds [`MAX_COMMAND_TEXT`] characters.
pub fn check_command_text(input: &str) -> Result<String, ApiError> {
    let trimmed = input.trim();
    if trimmed.chars().count() > MAX_COMMAND_TEXT {
        return Err(ApiError::invalid(format!("Command text is too long. Use up to {MAX_COMMAND_TEXT} characters.")));
    }
    Ok(trimmed.to_owned())
}

// -------------------------------------------------------------------------------------------------
// Slash command management & execution types
// -------------------------------------------------------------------------------------------------

/// One slash command registered by a workspace app. Returned only to app managers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct AppCommand {
    /// Its ID.
    pub id: AppCommandId,
    /// The app that owns this command.
    pub app: BotAppId,
    /// Lowercase command name without leading `/`.
    pub name: String,
    /// Short help text shown in composer autocompletion.
    pub description: String,
    /// Argument usage hint shown in composer autocompletion.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub usage_hint: String,
    /// Destination HTTPS callback URL receiving signed `slash_command` requests.
    pub url: String,
    /// Member who registered this command.
    pub created_by: MemberId,
    /// When the command was created.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
    /// When the command was last updated.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub updated_at: Timestamp,
}

/// Registers a new slash command for an app. App managers only.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CreateCommand {
    /// The app that owns the new command (must be enabled and hold the `commands` scope).
    pub app: BotAppId,
    /// Unique lowercase command name without leading `/`.
    pub name: String,
    /// Short help text, up to [`MAX_COMMAND_DESCRIPTION`] characters.
    pub description: String,
    /// Optional argument usage hint, up to [`MAX_COMMAND_USAGE_HINT`] characters.
    #[serde(default)]
    pub usage_hint: String,
    /// Destination HTTPS callback URL.
    pub url: String,
}
method!(CreateCommand, "apps.createCommand" => CreateCommandOutput);

/// Result of [`CreateCommand`]. Includes the app's initial signing secret once if none existed yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateCommandOutput {
    /// The newly registered slash command.
    pub command: AppCommand,
    /// Initial `rves_...` HMAC signing secret, returned once if the app did not already have one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_secret: Option<Secret>,
}

/// Updates an existing slash command. Fields left as `None` stay unchanged. App managers only.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct UpdateCommand {
    /// The command to update.
    pub command: AppCommandId,
    /// New lowercase command name, if changing it.
    #[serde(default)]
    pub name: Option<String>,
    /// New short help text, if changing it.
    #[serde(default)]
    pub description: Option<String>,
    /// New argument usage hint, if changing it.
    #[serde(default)]
    pub usage_hint: Option<String>,
    /// New HTTPS callback URL, if changing it.
    #[serde(default)]
    pub url: Option<String>,
}
method!(UpdateCommand, "apps.updateCommand" => AppCommand);

/// Deletes a registered slash command. App managers only.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DeleteCommand {
    /// The command to delete.
    pub command: AppCommandId,
}
method!(DeleteCommand, "apps.deleteCommand" => Empty);

/// Lists slash commands configured on one app (including callback URLs). App managers only.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ListAppCommands {
    /// The app whose slash commands to list.
    pub app: BotAppId,
}
method!(ListAppCommands, "apps.listCommands" => AppCommandList);

/// Registered slash commands for one app.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct AppCommandList {
    /// Commands registered on this app, sorted by name.
    pub commands: Vec<AppCommand>,
}

/// Whether an available command in composer autocompletion is built-in or belongs to an app.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommandSource {
    /// Built-in client command.
    BuiltIn,
    /// Command owned by an enabled workspace app.
    App {
        /// Owning app ID.
        app_id: BotAppId,
        /// Owning app display name.
        app_name: String,
    },
}

/// One slash command available to the calling member for composer autocompletion. Never exposes
/// callback URLs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct AvailableCommand {
    /// Lowercase command name without leading `/`.
    pub name: String,
    /// Short help text.
    pub description: String,
    /// Optional argument usage hint.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub usage_hint: String,
    /// Whether this command is built-in or provided by a workspace app.
    pub source: CommandSource,
}

/// Lists all built-in and enabled app slash commands that the caller can use for autocompletion.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct List {}
method!(List, "commands.list" => ListOutput);

/// All commands available to the caller, sorted alphabetically by name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ListOutput {
    /// Built-in and active app commands available in this workspace.
    pub commands: Vec<AvailableCommand>,
}

/// Invokes a workspace app's slash command in a channel or thread.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Run {
    /// Channel where the caller invoked the command (must be writable by the caller).
    pub channel: ChannelId,
    /// Optional thread root when invoked inside a thread.
    #[serde(default)]
    pub thread: Option<MessageId>,
    /// Slash command name (with or without a leading `/`).
    pub command: String,
    /// Optional argument text after the command name (never logged or written to audit logs).
    #[serde(default)]
    pub text: String,
}
method!(Run, "commands.run" => RunOutput);

/// Immediate answer from running a slash command. Both fields are `None` when the app acknowledged
/// silently and plans to answer later via its `response_url` or open a modal.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RunOutput {
    /// Channel message posted if the app returned `response_type: "in_channel"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<Message>,
    /// Ephemeral message shown only to the caller if the app returned `response_type: "ephemeral"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ephemeral: Option<EphemeralMessage>,
}

/// Visibility of a slash command or response URL message.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ResponseType {
    /// Visible only to the member who ran the command or triggered the interaction.
    #[default]
    Ephemeral,
    /// Posted as a normal message in the channel or thread where the command ran.
    InChannel,
}

/// JSON body an app may return synchronously when answering a signed `slash_command` callback.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CommandResponse {
    /// Whether the answer is ephemeral (default) or posted in the channel.
    #[serde(default)]
    pub response_type: ResponseType,
    /// Message text in Rivet `mrkdwn` (optional when `blocks` is non-empty).
    #[serde(default)]
    pub text: String,
    /// Optional interactive blocks accompanying `text`.
    #[serde(default)]
    pub blocks: Vec<Block>,
}

/// JSON body an app sends to a short-lived `response_url` (`POST /apps/respond/{id}/{secret}`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ResponseUrlPayload {
    /// Whether a newly created message is ephemeral (default) or posted in the channel.
    #[serde(default)]
    pub response_type: ResponseType,
    /// Message text in Rivet `mrkdwn` (optional when `blocks` is non-empty).
    #[serde(default)]
    pub text: String,
    /// Optional interactive blocks accompanying `text`.
    #[serde(default)]
    pub blocks: Vec<Block>,
    /// When `true` on an interaction response URL, updates the app's original channel message in place.
    #[serde(default)]
    pub replace_original: bool,
    /// When `true` on an interaction response URL, deletes the app's original channel message.
    #[serde(default)]
    pub delete_original: bool,
}

/// A message shown only to one member and never stored in history, search, exports, unread counts,
/// or the durable event log.
///
/// Delivered directly in RPC answers and over the gateway as [`Signal::EphemeralMessage`](crate::event::Signal::EphemeralMessage)
/// scoped exclusively to [`recipient`](Self::recipient). Lives only in client memory for the
/// current session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct EphemeralMessage {
    /// Unique identifier for this ephemeral message.
    pub id: EphemeralMessageId,
    /// Channel where the ephemeral message should appear.
    pub channel: ChannelId,
    /// Optional thread root when the ephemeral message belongs to a thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<MessageId>,
    /// Bot member that authored this ephemeral message.
    pub author: MemberId,
    /// The sole member allowed to see this ephemeral message.
    pub recipient: MemberId,
    /// Message text in Rivet `mrkdwn`.
    pub text: String,
    /// Optional blocks accompanying `text`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<Block>,
    /// When the ephemeral message was created.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub created_at: Timestamp,
}

// -------------------------------------------------------------------------------------------------
// Interactive messages & modals
// -------------------------------------------------------------------------------------------------

/// Configures or removes an app's HTTPS interaction URL for `block_actions`, `view_actions`, `view_submission`,
/// and `view_closed` callbacks. App managers only.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SetInteractions {
    /// The app to configure (must hold the `interactions` scope when setting a URL).
    pub app: BotAppId,
    /// HTTPS callback URL, or `None` to remove the interaction URL.
    #[serde(default)]
    pub url: Option<String>,
}
method!(SetInteractions, "apps.setInteractions" => SetInteractionsOutput);

/// Result of [`SetInteractions`]. Includes the app's initial signing secret once if newly created.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetInteractionsOutput {
    /// The configured app ID.
    pub app: BotAppId,
    /// Active interaction callback URL, or `None` when cleared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Initial `rves_...` HMAC signing secret, returned once if none existed before this call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_secret: Option<Secret>,
}

/// Reads an app's configured interaction URL. App managers only.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct GetInteractions {
    /// The app to inspect.
    pub app: BotAppId,
}
method!(GetInteractions, "apps.getInteractions" => GetInteractionsOutput);

/// Result of [`GetInteractions`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct GetInteractionsOutput {
    /// The inspected app ID.
    pub app: BotAppId,
    /// Active interaction callback URL, or `None` when not configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Called by a client when a person uses an interactive block control on a message.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Act {
    /// The message holding the interactive block.
    pub message: MessageId,
    /// The `block_id` of the block containing the control.
    pub block_id: String,
    /// The `action_id` of the control used.
    pub action_id: String,
    /// The value produced by the control.
    pub value: ActionValue,
}
method!(Act, "interactions.act" => ActOutput);

/// Synchronous result returned to the client from [`Act`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ActOutput {
    /// Updated channel message if the app answered by updating the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<Message>,
    /// Ephemeral message shown only to the caller if the app answered with an ephemeral message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ephemeral: Option<EphemeralMessage>,
    /// Opened modal view if the app answered synchronously with `open_modal`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modal: Option<ModalView>,
}

/// Identifies the control and value in a signed `block_actions` or `view_actions` callback.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct InteractionAction {
    /// The block ID containing the control.
    pub block_id: String,
    /// The action ID of the control.
    pub action_id: String,
    /// Validated value submitted by the member.
    pub value: ActionValue,
}

/// JSON body an app may return synchronously when answering a signed `block_actions` callback.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InteractionResponse {
    /// Acknowledge silently (the app may still use `response_url` or `views.open`).
    Ack,
    /// Replace the original message's text and/or blocks in place.
    UpdateMessage {
        /// New message text in Rivet `mrkdwn` (optional when `blocks` is provided).
        #[serde(default)]
        text: Option<String>,
        /// Replacement blocks (when `None`, existing blocks stay unchanged).
        #[serde(default)]
        blocks: Option<Vec<Block>>,
    },
    /// Send an ephemeral message visible only to the interacting member.
    Ephemeral {
        /// Ephemeral message text in Rivet `mrkdwn`.
        #[serde(default)]
        text: String,
        /// Optional blocks accompanying `text`.
        #[serde(default)]
        blocks: Vec<Block>,
    },
    /// Open a modal dialog immediately for the interacting member.
    OpenModal {
        /// Modal view definition to open.
        view: ModalViewInput,
    },
}

/// Modal definition supplied by an app when opening or updating a modal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ModalViewInput {
    /// App-defined identifier that Rivet includes in each callback for this view.
    pub callback_id: String,
    /// Short plain-text modal title, up to [`MAX_MODAL_TITLE`] characters.
    pub title: String,
    /// Optional submit button label, up to [`MAX_MODAL_BUTTON_LABEL`] characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit: Option<String>,
    /// Optional close/cancel button label, up to [`MAX_MODAL_BUTTON_LABEL`] characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close: Option<String>,
    /// Optional opaque app state returned on submit/close and never sent to the client UI.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub private_metadata: String,
    /// When `true`, Rivet sends a signed `view_closed` callback when the user cancels the modal.
    #[serde(default)]
    pub notify_on_close: bool,
    /// Layout and input blocks rendered inside the modal.
    pub blocks: Vec<Block>,
}

/// Client-facing state of an open modal dialog. Never contains `private_metadata`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ModalView {
    /// Server-assigned modal ID.
    pub id: ModalId,
    /// Owning workspace app ID.
    pub app: BotAppId,
    /// App's bot member ID.
    pub bot_member: MemberId,
    /// App-defined callback identifier.
    pub callback_id: String,
    /// Plain-text modal title.
    pub title: String,
    /// Optional submit button label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit: Option<String>,
    /// Optional close/cancel button label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close: Option<String>,
    /// Layout and input blocks with normalized `block_id` values and safe internal image paths.
    pub blocks: Vec<Block>,
    /// Monotonically increasing revision bumped on every `views.update`.
    pub revision: i64,
    /// When this modal expires if not submitted or closed.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub expires_at: Timestamp,
}

/// Opens a modal view for the member who triggered a slash command or interactive message.
///
/// Consumes `trigger_id` atomically so a trigger can never open more than one modal. Bot method
/// requiring [`BotScope::Interactions`](crate::apps::BotScope::Interactions).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct OpenModal {
    /// Single-use, short-lived `rvt_...` trigger ID from a `slash_command` or `block_actions` callback.
    pub trigger_id: String,
    /// Modal view definition.
    pub view: ModalViewInput,
}
method!(OpenModal, "views.open", bot: Interactions => ModalView);

/// Replaces the contents of an open modal owned by this app. Bot method requiring
/// [`BotScope::Interactions`](crate::apps::BotScope::Interactions).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct UpdateModal {
    /// The open modal to update.
    pub modal: ModalId,
    /// Optional optimistic-concurrency check: fails with `Conflict` if the modal revision changed.
    #[serde(default)]
    pub expected_revision: Option<i64>,
    /// Replacement modal view definition.
    pub view: ModalViewInput,
}
method!(UpdateModal, "views.update", bot: Interactions => ModalView);

/// Sends one control change from the current modal without submitting the form.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ActModal {
    /// The modal visible to the caller.
    pub modal: ModalId,
    /// Revision the caller saw when using the control.
    pub revision: i64,
    /// The block containing the control.
    pub block_id: String,
    /// The control within the block.
    pub action_id: String,
    /// The value to check against the control.
    pub value: ActionValue,
}
method!(ActModal, "modals.act" => Empty);

/// Submits a member's filled-in modal form to the owning app.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SubmitModal {
    /// The open modal being submitted.
    pub modal: ModalId,
    /// Submitted input values keyed by `block_id -> action_id -> ActionValue`.
    #[serde(default)]
    pub values: BTreeMap<String, BTreeMap<String, ActionValue>>,
}
method!(SubmitModal, "modals.submit" => SubmitModalOutput);

/// Outcome returned to the client after [`SubmitModal`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SubmitModalOutput {
    /// The app accepted the submission and the modal is now closed.
    Closed,
    /// The app kept the modal open and returned validation errors keyed by `block_id`.
    Errors {
        /// Error message to display beside each failing input block (`block_id -> message`).
        errors: BTreeMap<String, String>,
    },
    /// The app kept the modal open and replaced its view with a next step.
    Updated {
        /// The updated modal view.
        modal: ModalView,
    },
}

/// Closes an open modal without submitting it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CloseModal {
    /// The open modal to close.
    pub modal: ModalId,
}
method!(CloseModal, "modals.close" => Empty);

/// Fetches the current state of one open modal belonging to the caller (for reconnect recovery).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct GetModal {
    /// The open modal to fetch.
    pub modal: ModalId,
}
method!(GetModal, "modals.get" => ModalView);

/// JSON body an app may return synchronously when answering a signed `view_submission` callback.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "response_action", rename_all = "snake_case")]
pub enum ViewSubmissionResponse {
    /// Accept the submission and close the modal.
    Clear,
    /// Keep the modal open and highlight field errors keyed by `block_id`.
    Errors {
        /// Map from input `block_id` to a plain-text error message.
        errors: BTreeMap<String, String>,
    },
    /// Keep the modal open and replace its contents with `view`.
    Update {
        /// Replacement modal view definition.
        view: ModalViewInput,
    },
}

// -------------------------------------------------------------------------------------------------
// Outgoing signed callback envelopes (schema version 1)
// -------------------------------------------------------------------------------------------------

/// Signed JSON body sent by Rivet to an app's slash command URL (`type: "slash_command"`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppCommandRequest {
    /// Public payload schema version (`1`).
    pub schema_version: u32,
    /// Always `"slash_command"`.
    #[serde(rename = "type")]
    pub kind: String,
    /// Unique identifier for this invocation (also sent in `X-Rivet-Event-Id`).
    pub invocation_id: Uuid,
    /// Workspace where the command ran.
    pub workspace_id: WorkspaceId,
    /// App handling the command.
    pub app_id: BotAppId,
    /// Lowercase command name without leading `/`.
    pub command: String,
    /// Argument text entered by the caller.
    pub text: String,
    /// Channel where the command ran.
    pub channel_id: ChannelId,
    /// Thread root ID when invoked inside a thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<MessageId>,
    /// Member who ran the command.
    pub member_id: MemberId,
    /// Short-lived, single-use trigger ID for `views.open`.
    pub trigger_id: String,
    /// Short-lived, limited-use URL for delayed answers (`POST /apps/respond/{id}/{secret}`).
    pub response_url: String,
    /// When the command was invoked.
    pub occurred_at: Timestamp,
}

/// Signed JSON body sent by Rivet to an app's interaction URL for `block_actions`,
/// `view_actions`, `view_submission`, or `view_closed`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppInteractionRequest {
    /// A member used an interactive block control on one of the app's messages.
    BlockActions {
        /// Public payload schema version (`1`).
        schema_version: u32,
        /// Unique identifier for this interaction (also sent in `X-Rivet-Event-Id`).
        interaction_id: Uuid,
        /// Workspace where the interaction happened.
        workspace_id: WorkspaceId,
        /// App owning the message.
        app_id: BotAppId,
        /// Channel holding the message.
        channel_id: ChannelId,
        /// Message holding the interactive block.
        message_id: MessageId,
        /// Thread root if the message is a thread reply.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<MessageId>,
        /// Member who interacted with the control.
        member_id: MemberId,
        /// Short-lived, single-use trigger ID for `views.open`.
        trigger_id: String,
        /// Short-lived, limited-use response URL bound to this message.
        response_url: String,
        /// Which block, action, and value the member used.
        action: InteractionAction,
        /// When the interaction happened.
        occurred_at: Timestamp,
    },
    /// The modal owner used a button, menu or input that sends changes immediately.
    ViewActions {
        /// Public callback format version.
        schema_version: u32,
        /// Unique ID from the signed request header.
        interaction_id: Uuid,
        /// Workspace that contains the modal.
        workspace_id: WorkspaceId,
        /// App that opened the modal.
        app_id: BotAppId,
        /// Open modal that contains the control.
        modal_id: ModalId,
        /// View revision that supplied the control.
        revision: i64,
        /// App-defined identifier for this view.
        callback_id: String,
        /// App state hidden from the client.
        private_metadata: String,
        /// Member who used the control.
        member_id: MemberId,
        /// Validated control value and identifiers.
        action: InteractionAction,
        /// When the action happened.
        occurred_at: Timestamp,
    },
    /// A member submitted an open modal owned by this app.
    ViewSubmission {
        /// Public payload schema version (`1`).
        schema_version: u32,
        /// Unique identifier for this submission (also sent in `X-Rivet-Event-Id`).
        interaction_id: Uuid,
        /// Workspace owning the modal.
        workspace_id: WorkspaceId,
        /// App owning the modal.
        app_id: BotAppId,
        /// Modal ID being submitted.
        modal_id: ModalId,
        /// App-defined `callback_id` from the modal view.
        callback_id: String,
        /// Opaque `private_metadata` stored when the modal was opened or updated.
        #[serde(default)]
        private_metadata: String,
        /// Member who submitted the modal.
        member_id: MemberId,
        /// Validated input values keyed by `block_id -> action_id -> ActionValue`.
        values: BTreeMap<String, BTreeMap<String, ActionValue>>,
        /// When the modal was submitted.
        occurred_at: Timestamp,
    },
    /// A member closed an open modal that requested `notify_on_close: true`.
    ViewClosed {
        /// Public payload schema version (`1`).
        schema_version: u32,
        /// Unique identifier for this close notification (also sent in `X-Rivet-Event-Id`).
        interaction_id: Uuid,
        /// Workspace owning the modal.
        workspace_id: WorkspaceId,
        /// App owning the modal.
        app_id: BotAppId,
        /// Modal ID that was closed.
        modal_id: ModalId,
        /// App-defined `callback_id` from the modal view.
        callback_id: String,
        /// Opaque `private_metadata` stored when the modal was opened or updated.
        #[serde(default)]
        private_metadata: String,
        /// Member who closed the modal.
        member_id: MemberId,
        /// When the modal was closed.
        occurred_at: Timestamp,
    },
}

/// Validates a [`ModalViewInput`] (metadata lengths and all modal blocks).
///
/// # Errors
///
/// Returns [`ApiError`] when any field length, control-character check, or block validation fails.
pub fn validate_modal_input(view: &ModalViewInput) -> Result<(), ApiError> {
    let cb = view.callback_id.trim();
    if cb.is_empty() || cb.chars().count() > MAX_MODAL_CALLBACK_ID || cb.chars().any(char::is_control) {
        return Err(ApiError::invalid(format!("Modal callback_id must be 1 to {MAX_MODAL_CALLBACK_ID} single-line characters.")));
    }
    let title = view.title.trim();
    if title.is_empty() || title.chars().count() > MAX_MODAL_TITLE || title.chars().any(char::is_control) {
        return Err(ApiError::invalid(format!("Modal title must be 1 to {MAX_MODAL_TITLE} single-line characters.")));
    }
    if let Some(submit) = &view.submit {
        let s = submit.trim();
        if s.is_empty() || s.chars().count() > MAX_MODAL_BUTTON_LABEL || s.chars().any(char::is_control) {
            return Err(ApiError::invalid(format!("Modal submit label must be 1 to {MAX_MODAL_BUTTON_LABEL} single-line characters.")));
        }
    }
    if let Some(close) = &view.close {
        let c = close.trim();
        if c.is_empty() || c.chars().count() > MAX_MODAL_BUTTON_LABEL || c.chars().any(char::is_control) {
            return Err(ApiError::invalid(format!("Modal close label must be 1 to {MAX_MODAL_BUTTON_LABEL} single-line characters.")));
        }
    }
    if view.private_metadata.chars().count() > MAX_MODAL_PRIVATE_METADATA {
        return Err(ApiError::invalid(format!("Modal private_metadata can be up to {MAX_MODAL_PRIVATE_METADATA} characters.")));
    }
    validate_modal_blocks(&view.blocks)
}

/// Validates per-field error strings returned by an app for a modal submission against `blocks`.
///
/// # Errors
///
/// Returns [`ApiError`] when `errors` is empty, exceeds [`MAX_MODAL_ERRORS`], references a
/// `block_id` not present as an input block in `blocks`, or has an empty/overlong error message.
pub fn validate_modal_errors(blocks: &[Block], errors: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>, ApiError> {
    if errors.is_empty() || errors.len() > MAX_MODAL_ERRORS {
        return Err(ApiError::invalid("The app returned an invalid set of modal field errors."));
    }
    let mut cleaned = BTreeMap::new();
    for (bid, message) in errors {
        let has_input = blocks.iter().any(|b| matches!(b, Block::Input { block_id: Some(id), .. } if id == bid));
        if !has_input {
            return Err(ApiError::invalid("The app returned a field error for a block that does not exist in this modal."));
        }
        let trimmed = message.trim();
        if trimmed.is_empty() || trimmed.chars().count() > MAX_MODAL_ERROR_LEN || trimmed.chars().any(char::is_control) {
            return Err(ApiError::invalid("The app returned an invalid field error message."));
        }
        cleaned.insert(bid.clone(), trimmed.to_owned());
    }
    Ok(cleaned)
}

/// Validates message text length for a slash command or interaction answer, generating fallback
/// text from `blocks` when `text` is blank and `blocks` is non-empty.
///
/// # Errors
///
/// Returns [`ApiError`] when both `text` and `blocks` are empty, or when `text` exceeds
/// [`MAX_TEXT`].
pub fn resolve_response_text(raw_text: &str, blocks: &[Block]) -> Result<String, ApiError> {
    let trimmed = raw_text.trim();
    if trimmed.chars().count() > MAX_TEXT {
        return Err(ApiError::invalid("That response text is too long."));
    }
    if !trimmed.is_empty() {
        return Ok(trimmed.to_owned());
    }
    if blocks.is_empty() {
        return Err(ApiError::invalid("Provide message text or at least one block."));
    }
    let fallback = crate::blocks::fallback_text(blocks);
    Ok(fallback)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_commands_are_sorted_unique_and_valid() {
        let mut prev = "";
        for cmd in BUILT_IN_COMMANDS {
            assert!(cmd.name > prev, "BUILT_IN_COMMANDS must be sorted and unique: {}", cmd.name);
            assert!(check_command_name(cmd.name, false).is_ok());
            assert!(check_command_name(cmd.name, true).is_err());
            assert!(!cmd.description.is_empty());
            prev = cmd.name;
        }
        for required in ["remind", "status", "topic", "invite", "dm", "me", "shrug", "away", "leave", "mute", "search"] {
            assert!(is_built_in_command(required), "missing required built-in /{required}");
        }
    }

    #[test]
    fn command_line_parser_handles_built_ins_apps_and_non_commands() {
        let me = parse_command("/me waves hello").unwrap();
        assert_eq!(me.name, "me");
        assert_eq!(me.args, "waves hello");
        assert!(matches!(me.target, CommandTarget::BuiltIn(c) if c.name == "me"));

        let app = parse_command("/Deploy-Prod   staging --force  ").unwrap();
        assert_eq!(app.name, "deploy-prod");
        assert_eq!(app.args, "staging --force");
        assert_eq!(app.target, CommandTarget::App);

        let bare = parse_command("/away").unwrap();
        assert_eq!(bare.name, "away");
        assert_eq!(bare.args, "");

        let multiline = parse_command("/note line 1\nline 2").unwrap();
        assert_eq!(multiline.name, "note");
        assert_eq!(multiline.args, "line 1\nline 2");

        // Non-commands must return None.
        assert!(parse_command("hello /me").is_none());
        assert!(parse_command(" /me waves").is_none());
        assert!(parse_command("/").is_none());
        assert!(parse_command("//comment").is_none());
        assert!(parse_command("/ spaced").is_none());
        assert!(parse_command("/usr/bin/env").is_none());
        assert!(parse_command("/-bad").is_none());
        assert!(parse_command(&format!("/{}", "a".repeat(MAX_COMMAND_NAME + 1))).is_none());
    }

    #[test]
    fn split_args_handles_quotes_and_escapes() {
        assert_eq!(
            split_args(r#"prod "release 2.0" 'with spaces' "say \"hi\"""#),
            vec!["prod", "release 2.0", "with spaces", r#"say "hi""#]
        );
        assert!(split_args("   ").is_empty());
        assert_eq!(split_args("a\tb\nc"), vec!["a", "b", "c"]);
    }

    #[test]
    fn command_validation_rejects_bad_names_and_lengths() {
        assert_eq!(check_command_name("/Deploy_1", true).unwrap(), "deploy_1");
        assert!(check_command_name("/me", true).is_err());
        assert!(check_command_name("bad name", true).is_err());
        assert!(check_command_name("_lead", true).is_err());
        assert!(check_command_name("", true).is_err());
        assert!(check_command_description("").is_err());
        assert!(check_command_description("line1\nline2").is_err());
        assert!(check_command_description(&"x".repeat(MAX_COMMAND_DESCRIPTION + 1)).is_err());
        assert_eq!(check_command_usage_hint("  [env]  ").unwrap(), "[env]");
        assert!(check_command_usage_hint(&"x".repeat(MAX_COMMAND_USAGE_HINT + 1)).is_err());
        assert!(check_command_text(&"x".repeat(MAX_COMMAND_TEXT + 1)).is_err());
    }

    #[test]
    fn interaction_and_modal_responses_round_trip() {
        let resp = InteractionResponse::Ephemeral { text: "Only you see this".into(), blocks: vec![] };
        let json = serde_json::to_string(&resp).unwrap();
        assert_eq!(serde_json::from_str::<InteractionResponse>(&json).unwrap(), resp);

        let sub = ViewSubmissionResponse::Errors { errors: BTreeMap::from([("b1".into(), "Required".into())]) };
        let json = serde_json::to_string(&sub).unwrap();
        assert_eq!(serde_json::from_str::<ViewSubmissionResponse>(&json).unwrap(), sub);
    }
}
