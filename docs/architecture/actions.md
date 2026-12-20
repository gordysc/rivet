# Desktop app actions

Rivet defines every desktop action in one table: `crates/rivet/src/actions/mod.rs`. Both UI controls and local agents use this table.

## Design rules

- **One table.** `ACTIONS` lists each action with a stable dotted name, a plain description, serde input and output types, and an `Effect`. A test compares the table below with it.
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

### What the window shows now

| Name | Effect | Description |
| --- | --- | --- |
| `window.location` | `read` | Read the account, open conversation, selection and connection. Use workspaces.list for memberships. |
| `news.wait` | `read` | Wait for the next post, thread reply or mention. A null post means timeout. Zero seconds reads recent news. |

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

### Member access, invites, settings and the audit log

| Name | Effect | Description |
| --- | --- | --- |
| `members.set_role` | `access` | Change a member's workspace role. A new guest keeps only direct messages and the channels you give. |
| `members.deactivate` | `destroy` | End a member's access to the workspace and revoke their open invites. |
| `members.reactivate` | `access` | Restore a deactivated member's access to the workspace. |
| `members.set_guest_access` | `access` | Change the channels or the end date of a guest. |
| `members.transfer_ownership` | `destroy` | Make another member an owner and become an admin. Only the new owner can undo this. |
| `invites.list` | `read` | List workspace invites without their links. |
| `invites.send` | `access` | Invite one person to the workspace by email. |
| `invites.revoke` | `destroy` | Revoke an invite so that nobody can use it. |
| `workspaces.update_settings` | `access` | Change the workspace's name, icon and rules, such as who may invite people. |
| `audit.list` | `read` | Read the workspace audit log, newest first. |

### Workspace data

| Name | Effect | Description |
| --- | --- | --- |
| `imports.list` | `read` | List Slack imports in this workspace. |
| `imports.get` | `read` | Read import progress and the check or final report. |
| `imports.check` | `write` | Check an uploaded archive and save the report. |
| `imports.stop` | `write` | Pause a Slack import at its saved position. |
| `imports.delete` | `destroy` | Delete an inactive import record and its ZIP. |
| `exports.list` | `read` | List available workspace exports. |
| `exports.get` | `read` | Read the progress of a workspace export. |
| `exports.start` | `access` | Request a Slack-compatible workspace ZIP. |
| `exports.cancel` | `destroy` | Cancel an export and discard its partial archive. |
| `exports.delete` | `destroy` | Delete an export record and its ZIP. |
| `channels.set_retention` | `destroy` | Set or clear a channel retention rule. Cleanup can permanently delete messages and files. |
| `holds.list` | `read` | List workspace legal holds. |
| `holds.items` | `read` | Read preserved messages and file details for a hold. |
| `holds.create` | `write` | Preserve content for a member or channel. |
| `holds.update` | `write` | Change the name or reason for an active hold. |
| `holds.release` | `destroy` | Release a hold and delete copies that no other hold protects. |
| `workspaces.set_retention` | `destroy` | Set default retention. Cleanup can permanently delete messages and files. |
| `imports.start` | `access` | Import Slack people, conversations, messages and files into the workspace. |
| `imports.continue` | `access` | Resume an import from its saved position. |
| `imports.upload` | `write` | Upload a local Slack ZIP for review. |
| `exports.download` | `write` | Save an export in the Downloads folder and return its local path. |
| `archives.cancel_transfer` | `write` | Stop the local ZIP upload or download. |

### Channels and channel members

| Name | Effect | Description |
| --- | --- | --- |
| `channels.list` | `read` | List joined channels and direct messages with unread counts. |
| `channels.browse` | `read` | Browse public channels and joined private channels in the workspace. |
| `channels.create` | `access` | Create a new public or private channel. |
| `channels.join` | `access` | Join a public channel by ID. |
| `channels.leave` | `access` | Leave a channel by ID. |
| `channels.open_direct` | `access` | Open or start a direct message with one or more members. |
| `channels.update` | `write` | Update a channel's name, topic, or description. |
| `channels.archive` | `access` | Archive a channel so it becomes read-only. |
| `channels.unarchive` | `access` | Unarchive a channel so members can post again. |
| `channels.make_private` | `destroy` | Permanently convert a public channel into a private channel. |
| `channels.delete` | `destroy` | Permanently delete a channel and all of its messages. |
| `channels.members` | `read` | List the members of a channel. |
| `channels.invite` | `access` | Add workspace members to a channel. |
| `channels.remove_member` | `access` | Remove a member from a channel. |
| `channels.mark_read` | `write` | Mark a channel read up to a given sequence or its newest message. |
| `channels.set_preferences` | `write` | Star, unstar, mute, or unmute a channel. |

### Bookmarks

| Name | Effect | Description |
| --- | --- | --- |
| `bookmarks.list` | `read` | List the links at the top of a conversation, in order. |
| `bookmarks.add` | `write` | Add a web link to the top of a conversation. |
| `bookmarks.update` | `write` | Change the title, link or emoji of a bookmark. |
| `bookmarks.move` | `write` | Move a bookmark to another position in its conversation. |
| `bookmarks.remove` | `destroy` | Remove a bookmark from its conversation. |

### Messages, pins, saved items, and link previews

| Name | Effect | Description |
| --- | --- | --- |
| `messages.history` | `read` | Fetch a page of messages in a channel or thread. |
| `messages.send` | `send` | Send a message or thread reply to a channel. |
| `messages.edit` | `send` | Edit an existing message's text. |
| `messages.delete` | `destroy` | Permanently delete a message. |
| `messages.react` | `write` | Add or remove an emoji reaction on a message. |
| `messages.forward` | `access` | Forward a message to another channel or thread. |
| `messages.link` | `read` | Build a canonical rivet:// link to a message. |
| `messages.mark_unread` | `write` | Mark a channel unread starting from a specific message. |
| `pins.list` | `read` | List pinned messages in a channel. |
| `pins.add` | `write` | Pin a message in its channel. |
| `pins.remove` | `destroy` | Unpin a message from its channel. |
| `saved.list` | `read` | List messages saved for later. |
| `saved.save` | `write` | Save a message for later, optionally with a due time. |
| `saved.update` | `write` | Update a saved message's state or due time. |
| `saved.remove` | `destroy` | Remove a message from saved items. |
| `links.remove_preview` | `destroy` | Remove one or all link previews from a message. |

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

### Canvases

| Name | Effect | Description |
| --- | --- | --- |
| `window.open_canvas` | `window` | Open Canvases, a document, or a channel canvas. |
| `window.canvas_layout` | `window` | Show the open canvas beside the conversation or full width. |
| `canvases.list` | `read` | List accessible canvases. |
| `canvases.get` | `read` | Read a canvas with its resolved embeds. |
| `canvases.get_for_channel` | `read` | Read a channel's main canvas. |
| `search.canvases` | `read` | Search canvas titles and contents. |
| `canvases.create` | `write` | Create a standalone or channel canvas. |
| `canvases.rename` | `write` | Rename a canvas. |
| `canvases.duplicate` | `write` | Copy a canvas to a private document. |
| `canvases.delete` | `destroy` | Delete a canvas permanently. |
| `canvases.share` | `destroy` | Grant, change or revoke canvas access. |
| `canvases.apply` | `write` | Apply a batch of collaborative block edits. |
| `canvases.list_comments` | `read` | Read discussion threads on canvas blocks. |
| `canvases.add_comment` | `send` | Post a comment or reply on a canvas. |
| `canvases.resolve_comment` | `write` | Resolve or reopen a comment thread. |
| `canvases.list_versions` | `read` | List saved versions. |
| `canvases.get_version` | `read` | Preview a saved version. |
| `canvases.save_version` | `write` | Save the current canvas as a version. |
| `canvases.restore_version` | `destroy` | Replace the current canvas with a saved version. |

### Files

| Name | Effect | Description |
| --- | --- | --- |
| `files.list` | `read` | List shared files in readable channels, with optional filters. |
| `files.upload` | `access` | Upload a file from a local path to the open workspace. |
| `files.download` | `write` | Download a workspace file to a folder on this computer. |
| `files.rename` | `write` | Rename an uploaded workspace file. |
| `files.delete` | `destroy` | Permanently delete a workspace file. |

### Lists, saved views, items and discussions

| Name | Effect | Description |
| --- | --- | --- |
| `lists.open` | `window` | Open Lists, optionally at a channel, list, saved view or item. |
| `lists.list_templates` | `read` | Lists the built-in starter templates available when creating a list. |
| `lists.create` | `write` | Creates a new standalone or channel-owned list, optionally seeded from a built-in template. |
| `lists.get` | `read` | Fetches one list's metadata, caller access level, fields and saved views. |
| `lists.list` | `read` | Lists one page of work-tracking lists visible to the caller, newest first. |
| `lists.update` | `write` | Updates a list's name, emoji or description. `None` leaves a field unchanged. |
| `lists.archive` | `write` | Archives a list, making it read-only until unarchived. |
| `lists.unarchive` | `write` | Reopens an archived list for editing. |
| `lists.delete` | `destroy` | Permanently deletes a list and all of its fields, views, items and comments. |
| `lists.duplicate` | `write` | Duplicates a readable list's fields, options, views and optionally its items into a new list. |
| `lists.share` | `access` | Shares a standalone list with a workspace member or channel, or updates an existing share. |
| `lists.unshare` | `destroy` | Removes a member or channel share from a standalone list. |
| `lists.list_shares` | `read` | Lists every share currently configured on a standalone list. |
| `lists.add_field` | `write` | Adds a new typed field to a list. |
| `lists.update_field` | `write` | Renames an existing field on a list. A field's type never changes. |
| `lists.reorder_fields` | `write` | Reorders every field on a list. `order` must contain every [`FieldId`] on the list exactly once. |
| `lists.delete_field` | `destroy` | Deletes a field, clearing its values from all items and stripping it from saved views. |
| `lists.add_option` | `write` | Adds one choice option to a `single_choice` or `multi_choice` field. |
| `lists.update_option` | `write` | Renames or recolours one choice option without altering item values. |
| `lists.reorder_options` | `write` | Reorders every option of a choice field. `order` must contain every [`OptionId`] exactly once. |
| `lists.delete_option` | `destroy` | Deletes a choice option, safely clearing or trimming item values and saved view filters. |
| `lists.create_view` | `write` | Creates a saved table or board view on a list. |
| `lists.update_view` | `write` | Updates an existing saved view on a list. |
| `lists.delete_view` | `destroy` | Deletes a saved view from a list. |
| `lists.create_item` | `write` | Creates a new item or subitem (one level deep) with optional initial field values and placement. |
| `lists.get_item` | `read` | Fetches one item with its field values and counts. |
| `lists.update_item` | `write` | Change an item title, completion or individual cells. |
| `lists.move_item` | `write` | Moves an item to a new position (and optionally a new parent group) without renumbering siblings. |
| `lists.delete_item` | `destroy` | Deletes an item and any of its subitems and comments. |
| `lists.list_items` | `read` | Lists one keyset-paged slice of items in a list with server-side filtering and sorting. |
| `lists.add_comment` | `send` | Adds a comment to an item's discussion thread. |
| `lists.edit_comment` | `send` | Edits the text of one of the caller's own item comments. |
| `lists.delete_comment` | `destroy` | Deletes a comment from an item's discussion thread. |
| `lists.list_comments` | `read` | Lists one keyset-paged slice of comments on an item, oldest first. |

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
| `scheduled.send_now` | `access` | Send a pending scheduled message immediately. |
| `scheduled.cancel` | `destroy` | Cancel a scheduled message. |
| `drafts.list` | `read` | List synced unsent drafts across channels and threads. |
| `drafts.set` | `write` | Save a synced draft for a channel or thread. |
| `drafts.clear` | `destroy` | Clear a synced draft for a channel or thread. |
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
| `groups.create` | `access` | Create a workspace user group. |
| `groups.update` | `access` | Update a user group's name, handle, description, or default channels. |
| `groups.set_members` | `access` | Replace the member list of a user group. |
| `groups.disable` | `access` | Disable a user group. |
| `groups.enable` | `access` | Re-enable a disabled user group. |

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
| `preferences.set_mcp` | `local` | Allow or stop local access through MCP. |

### Local agent permissions and exclusions

| Name | Effect | Description |
| --- | --- | --- |
| `agents.set_permission` | `local` | Change the permission level for a known local agent. |
| `agents.clear_download_folder` | `local` | Clear the agent download folder and disable agent downloads. |
| `agents.set_workspace_hidden` | `local` | Hide or reveal a workspace from local agents. |
| `agents.set_channel_hidden` | `local` | Hide or reveal a conversation from local agents. |
| `agents.test_connection` | `local` | Test whether local agents can reach Rivet, and say which one connected last. |

### Workspace apps, bot tokens, and incoming webhooks

| Name | Effect | Description |
| --- | --- | --- |
| `apps.list` | `read` | List workspace apps and their bot scopes. |
| `apps.create` | `access` | Create a workspace app and its bot user. |
| `apps.update` | `access` | Update a workspace app's name, description, or scopes. |
| `apps.set_enabled` | `access` | Enable or disable a workspace app and its bot. |
| `apps.list_tokens` | `read` | List bot token metadata for a workspace app without secrets. |
| `apps.revoke_token` | `destroy` | Permanently revoke a bot token. |
| `apps.list_webhooks` | `read` | List incoming webhook metadata for a workspace app without secrets. |
| `apps.revoke_webhook` | `destroy` | Permanently revoke an incoming webhook. |

### Interactive messages and app dialogs

| Name | Effect | Description |
| --- | --- | --- |
| `interactions.act` | `send` | Send a message control to its app. |
| `modals.act` | `send` | Send a dialog control to its app. |
| `modals.submit` | `send` | Send the completed form to its app. |
| `modals.close` | `write` | Cancel an app dialog and notify its app if requested. |
| `modals.get` | `read` | Refresh an app dialog after reconnecting. |
| `messages.dismiss_ephemeral` | `window` | Dismiss a private app answer in this window. |
| `commands.list` | `read` | List available slash commands. |
| `commands.run` | `send` | Run an app command in a channel or thread. |
| `window.open_app_commands` | `window` | Open an app's commands and interaction settings. |
| `apps.list_commands` | `read` | List the commands registered by an app. |
| `apps.create_command` | `access` | Register a slash command. |
| `apps.update_command` | `access` | Edit a slash command. |
| `apps.delete_command` | `destroy` | Delete a slash command. |
| `apps.get_interactions` | `read` | Read an app's interaction URL. |
| `apps.set_interactions` | `access` | Set or clear an app's interaction URL. |

### Window navigation

| Name | Effect | Description |
| --- | --- | --- |
| `window.open_channel` | `window` | Show a joined channel or direct message in this window. |
| `window.open_thread` | `window` | Open a thread in the right-hand pane of this window. |
| `window.close_thread` | `window` | Close the right-hand thread pane in this window. |
| `window.open_profile` | `window` | Open a workspace member's profile pane in this window. |
| `window.close_profile` | `window` | Close the right-hand profile pane in this window. |
| `window.open_page` | `window` | Open Activity, Threads, Search, Channel browser, People, Files, Lists, or a Later tab such as Sent. |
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
- **Leaving a workspace (`members.leave`):** The window has no control for this yet.
- **Sign-in providers and provisioning tokens:** An owner sets these in Workspace settings, because they hold a secret.
- **The audit log as a file (`audit.exportCsv`):** An owner saves the file at the window. `audit.list` reads the same entries.
- **Joining a workspace by email domain (`invites.discover`, `invites.joinByDomain`):** The window has no control for this yet.
