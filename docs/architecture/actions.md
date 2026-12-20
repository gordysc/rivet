# Desktop app actions

Rivet defines every desktop action in one table: `crates/rivet/src/actions/mod.rs`. Both UI controls and local agents use this table.

## Design rules

- **One table.** `ACTIONS` lists each action with a stable dotted name, a plain description, serde input and output types, and an `Effect`.
- **One server path.** UI methods and actions share the same dispatch helpers in `crates/rivet/src/actions/`. No feature keeps two copies of a server call.
- **Explicit targets by ID.** Every non-window action names its target by ID. It never reads the open channel, focus, composer draft, selection, or open dialog.
- **Background isolation.** Non-window actions never move focus, close dialogs, or change unsent composer drafts.
- **Guaranteed completion.** `actions::run` and `actions::run_json` invoke the caller's completion on the UI thread when the work ends. If the workspace changes, the account signs out, or the window closes, the caller receives an `ActionError` right away. Work started in one workspace never lands in another.
- **No secrets.** The `NoSecret` trait enforces at compile time that no action input or output holds a `Secret`.

## Effect categories

| Effect | Meaning |
| --- | --- |
| `read` | Reads state from the local store or the server without changing anything. |
| `window` | Changes only what this window shows, or updates local preferences on this computer. |
| `write` | Writes data for the signed-in member or workspace without messaging other people. |
| `send` | Posts, edits, forwards, or immediately sends content visible to other people. |
| `destroy` | Permanently deletes, revokes, or irreversibly narrows access to workspace data. |
| `access` | Changes who can see something, who belongs to it, or what it may do. |
| `local` | Changes a control that only the person at this window may change. |

## Action table

### Workspaces and members

| Name | Effect | Description |
| --- | --- | --- |
| `workspaces.list` | `read` | List the workspaces available to the signed-in account. |
| `workspaces.current` | `read` | Read metadata and current member details for the open workspace. |
| `workspaces.create` | `write` | Create a new workspace for the signed-in account. |
| `workspaces.open` | `window` | Switch the window to another workspace. |
| `workspaces.leave_view` | `window` | Close the current workspace view and return to the workspace chooser. |
| `members.list` | `read` | List people and apps in the open workspace with presence. |
| `members.get` | `read` | Read one workspace member's profile and presence by ID. |

### Channels and channel members

| Name | Effect | Description |
| --- | --- | --- |
| `channels.list` | `read` | List joined channels and direct messages with unread counts. |
| `channels.browse` | `read` | Browse public channels and joined private channels in the workspace. |
| `channels.create` | `write` | Create a new public or private channel. |
| `channels.join` | `write` | Join a public channel by ID. |
| `channels.leave` | `write` | Leave a channel by ID. |
| `channels.open_direct` | `write` | Open or start a direct message with one or more members. |
| `channels.update` | `write` | Update a channel's name, topic, or description. |
| `channels.archive` | `write` | Archive a channel so it becomes read-only. |
| `channels.unarchive` | `write` | Unarchive a channel so members can post again. |
| `channels.make_private` | `destroy` | Permanently convert a public channel into a private channel. |
| `channels.delete` | `destroy` | Permanently delete a channel and all of its messages. |
| `channels.members` | `read` | List the members of a channel. |
| `channels.invite` | `write` | Add workspace members to a channel. |
| `channels.remove_member` | `write` | Remove a member from a channel. |
| `channels.mark_read` | `write` | Mark a channel read up to a given sequence or its newest message. |
| `channels.set_preferences` | `write` | Star, unstar, mute, or unmute a channel. |

### Messages, pins, saved items, and link previews

| Name | Effect | Description |
| --- | --- | --- |
| `messages.history` | `read` | Fetch a page of messages in a channel or thread. |
| `messages.send` | `send` | Send a message or thread reply to a channel. |
| `messages.edit` | `send` | Edit an existing message's text. |
| `messages.delete` | `destroy` | Permanently delete a message. |
| `messages.react` | `write` | Add or remove an emoji reaction on a message. |
| `messages.forward` | `send` | Forward a message to another channel or thread. |
| `messages.link` | `read` | Build a canonical `rivet://` link to a message. |
| `messages.mark_unread` | `write` | Mark a channel unread starting from a specific message. |
| `pins.list` | `read` | List pinned messages in a channel. |
| `pins.add` | `write` | Pin a message in its channel. |
| `pins.remove` | `write` | Unpin a message from its channel. |
| `saved.list` | `read` | List messages saved for later. |
| `saved.save` | `write` | Save a message for later, optionally with a due time. |
| `saved.update` | `write` | Update a saved message's state or due time. |
| `saved.remove` | `write` | Remove a message from saved items. |
| `links.remove_preview` | `write` | Remove one or all link previews from a message. |

### Activity

| Name | Effect | Description |
| --- | --- | --- |
| `activity.list` | `read` | List personal activity, newest first. Filter by mentions, thread replies, or reactions and optionally show only unread items. |
| `activity.mark_read` | `write` | Mark one activity item read by its kind and message ID. Return the new unread total. |
| `activity.mark_all_read` | `write` | Mark all activity read through the current workspace position, across all filters and devices. |

### Threads

| Name | Effect | Description |
| --- | --- | --- |
| `threads.list` | `read` | List followed threads with their latest replies and unread counts. |
| `threads.get` | `read` | Read one followed thread's summary and unread state. |
| `threads.messages` | `read` | Fetch a page of replies in a thread. |
| `threads.follow` | `write` | Follow a thread to receive updates on new replies. |
| `threads.unfollow` | `write` | Stop following a thread. |
| `threads.mark_read` | `write` | Mark a thread read up to a given event sequence. |

### Files

| Name | Effect | Description |
| --- | --- | --- |
| `files.list` | `read` | List shared files in readable channels, with optional filters. |
| `files.upload` | `access` | Upload a file from a local path to the open workspace. |
| `files.download` | `write` | Download a workspace file to a folder on this computer. |
| `files.rename` | `write` | Rename an uploaded workspace file. |
| `files.delete` | `destroy` | Permanently delete a workspace file. |

### Reminders, scheduled messages, drafts, and sent messages

| Name | Effect | Description |
| --- | --- | --- |
| `reminders.list` | `read` | List reminders for the signed-in member. |
| `reminders.create` | `write` | Create a standalone or message-linked reminder. |
| `reminders.complete` | `write` | Mark a reminder as completed. |
| `reminders.delete` | `destroy` | Delete a reminder. |
| `scheduled.list` | `read` | List pending and failed scheduled messages. |
| `scheduled.create` | `write` | Schedule a message to be sent at a future time. |
| `scheduled.edit` | `write` | Edit a pending scheduled message. |
| `scheduled.send_now` | `send` | Send a pending scheduled message immediately. |
| `scheduled.cancel` | `destroy` | Cancel a scheduled message. |
| `drafts.list` | `read` | List synced unsent drafts across channels and threads. |
| `drafts.set` | `write` | Save a synced draft for a channel or thread. |
| `drafts.clear` | `write` | Clear a synced draft for a channel or thread. |
| `messages.sent` | `read` | List messages and replies you sent in readable channels, newest first. |

### Search

| Name | Effect | Description |
| --- | --- | --- |
| `search.messages` | `read` | Search messages across readable channels. |
| `search.files` | `read` | Search files shared across readable channels. |
| `search.quick` | `read` | Quickly find channels and people matching text. |

### Sidebar sections

| Name | Effect | Description |
| --- | --- | --- |
| `sections.list` | `read` | List custom sidebar sections and built-in sidebar group settings. |
| `sections.create` | `write` | Create a custom sidebar section. |
| `sections.update` | `write` | Update a custom sidebar section's name, emoji, collapsed state, or sort order. |
| `sections.update_built_in` | `write` | Update a built-in sidebar group's collapsed state or sort order. |
| `sections.delete` | `destroy` | Delete a custom sidebar section. |
| `sections.reorder` | `write` | Reorder custom sidebar sections. |
| `sections.move_channel` | `write` | Move a conversation into a custom sidebar section or back to its default group. |

### User groups

| Name | Effect | Description |
| --- | --- | --- |
| `groups.list` | `read` | List user groups in the open workspace. |
| `groups.members` | `read` | List the members of a user group. |
| `groups.create` | `write` | Create a workspace user group. |
| `groups.update` | `write` | Update a user group's name, handle, description, or default channels. |
| `groups.set_members` | `write` | Replace the member list of a user group. |
| `groups.disable` | `write` | Disable a user group. |
| `groups.enable` | `write` | Re-enable a disabled user group. |

### Custom emoji

| Name | Effect | Description |
| --- | --- | --- |
| `emoji.list` | `read` | List custom emoji and aliases in the open workspace. |
| `emoji.add` | `write` | Register an uploaded image file as a custom workspace emoji. |
| `emoji.alias` | `write` | Create a custom emoji alias pointing to an existing emoji. |
| `emoji.rename` | `write` | Rename a custom workspace emoji or alias. |
| `emoji.remove` | `destroy` | Permanently remove a custom workspace emoji and any aliases pointing to it. |

### Profile, presence, status, scheduled status, and do not disturb

| Name | Effect | Description |
| --- | --- | --- |
| `profile.get` | `read` | Read the signed-in member's profile, status, presence, and do not disturb state. |
| `profile.update` | `write` | Update profile fields for the signed-in member or (as admin) another member. |
| `presence.set` | `write` | Set whether the signed-in member manually appears away. |
| `status.set` | `write` | Set the signed-in member's current status. |
| `status.clear` | `write` | Clear the signed-in member's current status. |
| `status.list_scheduled` | `read` | List pending scheduled statuses for the signed-in member. |
| `status.schedule` | `write` | Schedule a status to start at a future time. |
| `status.edit_scheduled` | `write` | Edit a pending scheduled status. |
| `status.cancel_scheduled` | `destroy` | Cancel a pending scheduled status. |
| `dnd.set` | `write` | Pause or resume notifications, or update the daily do not disturb schedule. |

### Notification and local preferences

| Name | Effect | Description |
| --- | --- | --- |
| `notifications.get` | `read` | Read workspace notification preferences for the signed-in member. |
| `notifications.set` | `write` | Update workspace notification level, keywords, previews, and sound. |
| `notifications.set_channel` | `write` | Update per-channel notification overrides. |
| `preferences.get` | `read` | Read local desktop appearance, layout, and accessibility preferences. |
| `preferences.set` | `window` | Update local appearance, theme, text size, accessibility, and preview preferences. |

### Workspace apps, bot tokens, and incoming webhooks

| Name | Effect | Description |
| --- | --- | --- |
| `apps.list` | `read` | List workspace apps and their bot scopes. |
| `apps.create` | `write` | Create a workspace app and its bot user. |
| `apps.update` | `write` | Update a workspace app's name, description, or scopes. |
| `apps.set_enabled` | `write` | Enable or disable a workspace app and its bot. |
| `apps.list_tokens` | `read` | List bot token metadata for a workspace app without secrets. |
| `apps.revoke_token` | `destroy` | Permanently revoke a bot token. |
| `apps.list_webhooks` | `read` | List incoming webhook metadata for a workspace app without secrets. |
| `apps.revoke_webhook` | `destroy` | Permanently revoke an incoming webhook. |

### Window navigation

| Name | Effect | Description |
| --- | --- | --- |
| `window.open_channel` | `window` | Show a joined channel or direct message in this window. |
| `window.open_thread` | `window` | Open a thread in the right-hand pane of this window. |
| `window.close_thread` | `window` | Close the right-hand thread pane in this window. |
| `window.open_profile` | `window` | Open a workspace member's profile pane in this window. |
| `window.close_profile` | `window` | Close the right-hand profile pane in this window. |
| `window.open_page` | `window` | Open Activity, Threads, Search, Channel browser, People, Files, or a Later tab such as Sent. |
| `window.open_channel_details` | `window` | Open the Channel details dialog for a specific channel. |
| `window.open_preferences` | `window` | Open Preferences at a specific section, or close it when section is omitted. |
| `window.toggle_sidebar` | `window` | Show, hide, or toggle the channel sidebar in this window. |
| `window.step_channel` | `window` | Move to the next or previous channel (or unread channel) in sidebar order. |
| `window.toggle_unread_only` | `window` | Turn the sidebar unread-only filter on, off, or toggle it. |
| `window.open_message_link` | `window` | Jump this window to a specific message and highlight it. |

## Left out

### Excluded because of secrets

Actions never take or return a secret. The person must do these tasks directly in the window:

- **Account sign-in, sign-up, and credentials:** `accounts.signIn`, `accounts.signUp`, `accounts.verifyTwoFactor`, `accounts.changePassword`, and `accounts.resetPassword` handle passwords or session tokens. `accounts.requestPasswordReset`, `accounts.startTwoFactor`, `accounts.confirmTwoFactor`, `accounts.disableTwoFactor`, and `accounts.verifyEmail` handle TOTP secrets or verification codes.
- **Workspace invite codes:** `invites.create` returns a bearer invite code (`Secret`). `invites.accept` takes one.
- **App token and webhook secrets:** `apps.createToken` returns a one-time `rvb_...` bot token (`Secret`). `apps.createWebhook` and `apps.rotateWebhook` return a one-time `rvw_...` webhook secret (`Secret`).
- **AI provider API keys:** Preferences > Writing help stores and removes an Anthropic API key in the system keychain. Those steps take a secret.

### Excluded for other reasons

- **Account sign-out (`accounts.signOut`):** Sign-out ends the local desktop session and clears keychain credentials, so it stays a manual window step.
- **External file openers:** `files.download` saves a file to disk and does not launch an external program.
- **Draft AI refinement:** Interactive draft refinement edits an open composer buffer directly and runs external AI tools on local text.
- **Typing indicators and live heartbeats:** Ephemeral presence and typing frames on the gateway are UI lifecycle signals, not discrete actions.
- **Clipboard copy and native OS pickers:** Clipboard copy, native file dialogs, and OS notification settings require interactive desktop focus.
- **Server-only admin and bookmark APIs:** `rivet-core` defines `admin` methods (`members.deactivate`, `members.reactivate`, `members.setRole`, `members.setGuestAccess`, `members.transferOwnership`, `members.leave`, `workspaces.updateSettings`) with no desktop UI yet. It also defines `invites.list`, `invites.send`, `invites.revoke`, `invites.discover`, `invites.joinByDomain`, `audit.list`, `audit.exportCsv`, and `bookmarks` without desktop UI yet.
