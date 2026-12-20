# Agents on your computer

Rivet can serve agents that run on your computer, such as Claude Code, Codex or Cursor.
An agent reads messages, searches, and makes changes through the Rivet desktop app, with your account.
It uses the [Model Context Protocol](https://modelcontextprotocol.io) (MCP).

This is off until you turn it on. Rivet asks you before each new agent can read anything.

## Connect an agent

1. In Rivet, open **Preferences > Agents**.
2. Turn on **Allow local agents**.
3. Choose your agent app. Copy the command or the settings that Rivet shows.
4. Run the command, or put the settings in the file of your agent app. On Windows, use PowerShell for the command.
5. Start the agent. Rivet asks whether it may read. Press **Allow read only** or **Block**.
6. To let the agent make changes, choose another level for it in **Preferences > Agents**.

Keep Rivet open while the agent works. The agent cannot start the app.

The copied text holds the full path of the Rivet program. Copy it again if you move the app.
On macOS, move Rivet to **Applications** before you copy it. For an AppImage, the path is the image file.

Other agents work if they can start an MCP server over standard input. The command is the path of Rivet, with the argument `mcp`.

Each tool takes space in the context of the agent. To offer only some groups of tools, name them:

```sh
rivet mcp --tools messages,channels,search
```

## Test the connection

Press **Test the connection** in **Preferences > Agents**. Rivet says whether agents can reach it, which agent connected last, and what that agent may do.

This command prints the report in a terminal. It leaves out whether an owner turned agents off. It exits with code 1 if agents cannot reach Rivet.

```sh
rivet mcp --check
```

## What each level allows

| Level | Reads | Ordinary changes | Deletions, uploads and changes of access |
| --- | --- | --- | --- |
| Block | No | No | No |
| Read only | Yes | No | No |
| Ask first | Yes | Rivet asks you | Rivet asks you |
| Act without asking | Yes | Yes | Rivet asks you |

- A question shows the whole change and its destination. It ends after 45 seconds, and no answer means no.
- A change of access is, for example, an invitation, a new channel or a shared list.
- An agent has your permissions on the server and no more.
- Other people see a change by an agent as your change.

No agent can change its own level, sign in or out, read a password or token, or install an update.
The person at the window also keeps these actions: choosing the download folder, uploading a Slack archive, and downloading a workspace export.

## Hide workspaces and conversations

In **Preferences > Agents**, you can hide a workspace or a conversation from every agent.
An agent then gets the same answer as for an item that does not exist.

## Turn agents off

- **Stop all agents** is at the bottom of the window while an agent is connected. It ends all connections and turns off local agents.
- **Allow local agents** in **Preferences > Agents** turns access on and off.
- An owner can turn agents off for everyone in a workspace. Open **Workspace settings > General** and choose **Off for everyone**.

The setting of the owner stops the Rivet app only. It does not stop a changed app, or another program that signs in as a member.

## How Rivet protects the connection

- Rivet opens no network port for agents. Only programs under your own account on this computer can connect.
- Linux and macOS use a socket in a private folder. Windows uses a named pipe. Both ends check which account is on the other side.
- Rivet asks the system which program connected. It remembers your choice for that program together with the name that the agent gives.
- The name proves nothing, because the agent supplies it. Check the path of the program in the question.
- Two scripts that run in the same interpreter and give the same name share one choice.
- A program under your account can also reach your files and your screen. Run only agents that you trust.

Messages can hold text that tries to direct an agent. Rivet marks text from a workspace as untrusted, but the agent decides what it follows.
Use **Ask first** for an agent that reads messages from people you do not know.

## What Rivet keeps

Rivet keeps this on your computer, in `agents.json` in the folder of your profile:

- The agents that you allowed or blocked, with their levels.
- The workspaces and conversations that you hid, and the download folder.
- The last 100 successful actions: the agent, the action, the time and the IDs to open the result. It keeps no message text.

Rivet sends nothing to the company that makes the agent. The agent itself sends what it reads to its own model.

## Tools

An agent can use a name in place of an ID, such as `#general` or `@Ada Lovelace`.
[Desktop app actions](architecture/actions.md) says what each tool does.

| Group | Tools |
| --- | --- |
| `messages` | `drafts.clear`, `drafts.list`, `drafts.set`, `links.remove_preview`, `messages.delete`, `messages.dismiss_ephemeral`, `messages.edit`, `messages.forward`, `messages.history`, `messages.link`, `messages.mark_unread`, `messages.react`, `messages.send`, `messages.sent`, `pins.add`, `pins.list`, `pins.remove`, `reminders.complete`, `reminders.create`, `reminders.delete`, `reminders.list`, `saved.list`, `saved.remove`, `saved.save`, `saved.update`, `scheduled.cancel`, `scheduled.create`, `scheduled.edit`, `scheduled.list`, `scheduled.send_now`, `threads.follow`, `threads.get`, `threads.list`, `threads.mark_read`, `threads.messages`, `threads.unfollow` |
| `channels` | `bookmarks.add`, `bookmarks.list`, `bookmarks.move`, `bookmarks.remove`, `bookmarks.update`, `channels.archive`, `channels.browse`, `channels.create`, `channels.delete`, `channels.invite`, `channels.join`, `channels.leave`, `channels.list`, `channels.make_private`, `channels.mark_read`, `channels.members`, `channels.open_direct`, `channels.remove_member`, `channels.set_preferences`, `channels.set_retention`, `channels.unarchive`, `channels.update`, `sections.create`, `sections.delete`, `sections.list`, `sections.move_channel`, `sections.reorder`, `sections.update`, `sections.update_built_in` |
| `people` | `dnd.set`, `groups.create`, `groups.disable`, `groups.enable`, `groups.list`, `groups.members`, `groups.set_members`, `groups.update`, `members.deactivate`, `members.get`, `members.list`, `members.reactivate`, `members.set_guest_access`, `members.set_role`, `members.transfer_ownership`, `presence.set`, `profile.get`, `profile.update`, `status.cancel_scheduled`, `status.clear`, `status.edit_scheduled`, `status.list_scheduled`, `status.schedule`, `status.set` |
| `search` | `activity.list`, `activity.mark_all_read`, `activity.mark_read`, `news.wait`, `search.canvases`, `search.files`, `search.messages`, `search.quick` |
| `files` | `files.delete`, `files.download`, `files.list`, `files.rename`, `files.upload` |
| `lists` | `lists.add_comment`, `lists.add_field`, `lists.add_option`, `lists.archive`, `lists.create`, `lists.create_item`, `lists.create_view`, `lists.delete`, `lists.delete_comment`, `lists.delete_field`, `lists.delete_item`, `lists.delete_option`, `lists.delete_view`, `lists.duplicate`, `lists.edit_comment`, `lists.get`, `lists.get_item`, `lists.list`, `lists.list_comments`, `lists.list_items`, `lists.list_shares`, `lists.list_templates`, `lists.move_item`, `lists.open`, `lists.reorder_fields`, `lists.reorder_options`, `lists.share`, `lists.unarchive`, `lists.unshare`, `lists.update`, `lists.update_field`, `lists.update_item`, `lists.update_option`, `lists.update_view` |
| `canvases` | `canvases.add_comment`, `canvases.apply`, `canvases.create`, `canvases.delete`, `canvases.duplicate`, `canvases.get`, `canvases.get_for_channel`, `canvases.get_version`, `canvases.list`, `canvases.list_comments`, `canvases.list_versions`, `canvases.rename`, `canvases.resolve_comment`, `canvases.restore_version`, `canvases.save_version`, `canvases.share` |
| `commands` | `commands.list`, `commands.run`, `interactions.act`, `modals.act`, `modals.close`, `modals.get`, `modals.submit` |
| `workspace` | `apps.create`, `apps.create_command`, `apps.delete_command`, `apps.get_interactions`, `apps.list`, `apps.list_commands`, `apps.list_tokens`, `apps.list_webhooks`, `apps.revoke_token`, `apps.revoke_webhook`, `apps.set_enabled`, `apps.set_interactions`, `apps.update`, `apps.update_command`, `audit.list`, `emoji.add`, `emoji.alias`, `emoji.list`, `emoji.remove`, `emoji.rename`, `exports.cancel`, `exports.delete`, `exports.get`, `exports.list`, `exports.start`, `holds.create`, `holds.items`, `holds.list`, `holds.release`, `holds.update`, `imports.check`, `imports.continue`, `imports.delete`, `imports.get`, `imports.list`, `imports.start`, `imports.stop`, `invites.list`, `invites.revoke`, `invites.send`, `workspaces.create`, `workspaces.current`, `workspaces.leave_view`, `workspaces.list`, `workspaces.open`, `workspaces.set_retention`, `workspaces.update_settings` |
| `app` | `notifications.get`, `notifications.set`, `notifications.set_channel`, `preferences.get`, `preferences.set`, `window.canvas_layout`, `window.close_profile`, `window.close_thread`, `window.location`, `window.open_app_commands`, `window.open_canvas`, `window.open_channel`, `window.open_channel_details`, `window.open_message_link`, `window.open_page`, `window.open_preferences`, `window.open_profile`, `window.open_thread`, `window.step_channel`, `window.toggle_sidebar`, `window.toggle_unread_only` |
