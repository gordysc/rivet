# Build slash commands and interactive messages

Add slash commands, block layouts, interactive controls, and modal dialogs to a Rivet workspace app.

Only app managers can register slash commands or set an interaction URL. Guests and bot tokens can never manage app settings.

## Scopes

Grant these scopes to an app with `apps.create` or `apps.update`:

| Scope | Purpose |
| --- | --- |
| `commands` | Register and receive workspace slash commands. |
| `interactions` | Receive `block_actions`, `view_actions`, `view_submission`, and `view_closed` callbacks, and call `views.open` and `views.update`. |
| `messages:write` | Post messages with `blocks` and call `messages.postEphemeral`. |

## Slash commands

An app registers named slash commands for a workspace. Each command name is unique in the workspace and cannot match a built-in command.

### Built-in commands

Rivet clients handle these built-in commands locally: `archive`, `away`, `clear`, `dm`, `dnd`, `help`, `invite`, `leave`, `me`, `mute`, `purpose`, `remind`, `remove`, `rename`, `search`, `shrug`, `status`, `topic`, and `who`.

### Register a slash command

1. Grant the `commands` scope to the app.
2. Call `apps.createCommand` with the app ID, command name, description, optional usage hint, and HTTPS URL.

```sh
curl -fsS "https://chat.example.com/api/apps.createCommand" \
  -H "Authorization: Bearer rvs_your_session_token" \
  -H "rivet-workspace: 019ae000-0000-7000-8000-000000000001" \
  -H "Content-Type: application/json" \
  -d '{
    "app": "019ae000-0000-7000-8000-000000000010",
    "name": "deploy",
    "description": "Deploy a release to an environment",
    "usage_hint": "[env] [tag]",
    "url": "https://bot.example.com/rivet/commands/deploy"
  }'
```

If the app has no signing secret yet, `apps.createCommand` creates one and returns it once in `signing_secret`.

Use `apps.updateCommand`, `apps.deleteCommand`, and `apps.listCommands` to maintain commands. Members call `commands.list` to fetch all built-in and active app commands for composer autocompletion.

### Receive a slash command callback

When a member runs a command via `commands.run`, Rivet checks that the member can write in that channel or thread. Rivet then sends a signed `POST` request to the command URL with a 3-second deadline.

```json
{
  "schema_version": 1,
  "type": "slash_command",
  "invocation_id": "019ae000-0000-7000-8000-000000000101",
  "workspace_id": "019ae000-0000-7000-8000-000000000001",
  "app_id": "019ae000-0000-7000-8000-000000000010",
  "command": "deploy",
  "text": "staging v2.4.0",
  "channel_id": "019ae000-0000-7000-8000-000000000020",
  "thread_id": null,
  "member_id": "019ae000-0000-7000-8000-000000000005",
  "trigger_id": "rvt_single_use_token",
  "response_url": "https://chat.example.com/apps/respond/019ae000-0000-7000-8000-000000000102/rvr_secret",
  "occurred_at": "2026-12-19T23:00:00Z"
}
```

Rivet never writes command `text` to logs, error messages, or audit entries.

Answer within 3 seconds with HTTP `200 OK` and one of these responses:

- An empty body to acknowledge receipt and answer later through `response_url` or `views.open`.
- A JSON object with `response_type` (`"ephemeral"` by default, or `"in_channel"`), `text`, and optional `blocks`.

```json
{
  "response_type": "in_channel",
  "text": "Started deployment of v2.4.0 to staging."
}
```

### Answer later with a response URL

Send a `POST` request with JSON to `response_url` to post follow-up messages after the initial 3-second window.

```json
{
  "response_type": "ephemeral",
  "text": "Deployment finished.",
  "blocks": [
    {
      "type": "section",
      "text": { "type": "mrkdwn", "text": "Release *v2.4.0* is live on staging." }
    }
  ]
}
```

For an interaction response URL attached to a channel message, you can set `"replace_original": true` to edit that message or `"delete_original": true` to delete it.

Each response URL expires after 30 minutes and accepts at most 5 posts.
Rivet checks the app and its scope again before applying a reply, including delayed replies.
Disabling the app or revoking the required scope prevents a pending reply from changing the workspace.

## Blocks

Workspace apps can attach `blocks` to messages via `messages.post`, `messages.edit`, `messages.postEphemeral`, slash command answers, interaction answers, and modals. Always include fallback `text` for search, notifications, and older clients; if `text` is empty, Rivet extracts fallback text from the blocks.

### Supported block types

| Type | Fields |
| --- | --- |
| `section` | Optional `block_id`, optional `text`, optional `fields` (up to 10), optional `accessory`. Must set `text` or at least one field. |
| `header` | Optional `block_id`, required `plain_text` `text` (up to 150 characters). |
| `divider` | Optional `block_id`. |
| `context` | Optional `block_id`, required `elements` (1 to 10 `plain_text`, `mrkdwn`, or `image` items). |
| `image` | Optional `block_id`, `image_url` or `file_id`, required `alt_text`, optional `plain_text` `title`. |
| `actions` | Optional `block_id`, required `elements` (1 to 25 interactive controls). |
| `input` | Optional `block_id`, required `plain_text` `label`, required `element`, optional `plain_text` `hint`, optional `optional` and `dispatch_action` flags. |

### Supported elements

- **`button`**: `action_id`, `plain_text` `text`, optional `value`, optional `http`/`https` `url`, optional `style` (`default`, `primary`, `danger`), optional `confirm`.
- **`static_select`**: `action_id`, optional `placeholder`, 1 to 100 `options` (`text`, `value`, optional `description`), optional `initial_option` value, optional `confirm`.
- **`member_select`**: `action_id`, optional `placeholder`, optional `initial_member`, optional `confirm`.
- **`channel_select`**: `action_id`, optional `placeholder`, optional `initial_channel`, optional `confirm`.
- **`overflow`**: `action_id`, 2 to 5 `options` (`text`, `value`, optional `url`), optional `confirm`.
- **`datepicker`**: `action_id`, optional `placeholder`, optional `initial_date` (`YYYY-MM-DD`), optional `confirm`.
- **`timepicker`**: `action_id`, optional `placeholder`, optional `initial_time` (24-hour `HH:MM`), optional `confirm`.
- **`checkboxes`**: `action_id`, 1 to 10 `options`, optional `initial_options` list, optional `confirm`.
- **`radio_buttons`**: `action_id`, 1 to 10 `options`, optional `initial_option` value, optional `confirm`.
- **`plain_text_input`** (inside `input` blocks): `action_id`, optional `placeholder`, optional `initial_value`, optional `multiline`, optional `min_length`, optional `max_length`.

### Block message example

```json
{
  "channel": "019ae000-0000-7000-8000-000000000020",
  "text": "Approve release v2.4.0?",
  "thread": null,
  "broadcast": false,
  "nonce": "019ae000-0000-7000-8000-000000000199",
  "blocks": [
    {
      "type": "header",
      "block_id": "hdr",
      "text": { "type": "plain_text", "text": "Release v2.4.0" }
    },
    {
      "type": "section",
      "block_id": "summary",
      "text": { "type": "mrkdwn", "text": "Ready to deploy *v2.4.0* to production?" }
    },
    {
      "type": "actions",
      "block_id": "controls",
      "elements": [
        {
          "type": "button",
          "action_id": "approve",
          "text": { "type": "plain_text", "text": "Approve" },
          "value": "v2.4.0",
          "style": "primary"
        }
      ]
    }
  ]
}
```

### Safe block images

A block image never instructs a reader's computer to contact an external host.

- Pass `image_url` to let Rivet fetch the image on the server through its safe HTTP fetcher, re-encode it to PNG or JPEG, store it, and replace `image_url` with an internal `/apps/images/{id}` path.
- Pass `file_id` to embed a workspace image file that the bot uploaded or that belongs to the channel. Rivet serves it through `/files/{id}` with normal channel access checks.

An app can send the returned `file_id` and `image` together when editing blocks.
The path must match `/files/{file_id}` exactly. Rivet checks file access again.

### Unknown block types

Clients decode unknown block, element, and style tags as `unknown` instead of failing to read a message or gateway stream from a newer server. The server edge validator rejects unknown tags on write so apps detect invalid names immediately.

### Edits, deletion, retention, holds, and forwards

A forward keeps a snapshot of the blocks and links to their images.
Readers of the destination can download those images without access to the original channel.
Editing or deleting the source leaves the forward intact.
Deleting a channel keeps files that blocks in other channels still use.

Rivet preserves blocks and their images before a covered edit, deletion, or retention purge.
Owners can find the snapshots in `holds.items` and download images through `/holds/{hold}/files/{file}`.
Use the workspace file ID or the ID from `/apps/images/{id}`.
A hold alone gives no access through the ordinary image routes.

## Interactive messages

1. Grant the `interactions` scope to the app.
2. Call `apps.setInteractions` with the app ID and your HTTPS interaction URL.

When a member uses a control on one of the app's messages, the client calls `interactions.act`. Rivet checks that the member can read the message, that `block_id` and `action_id` still exist in the message, and that the submitted value is valid. Rivet then sends a signed `block_actions` request with a 3-second deadline.

```json
{
  "schema_version": 1,
  "type": "block_actions",
  "interaction_id": "019ae000-0000-7000-8000-000000000201",
  "workspace_id": "019ae000-0000-7000-8000-000000000001",
  "app_id": "019ae000-0000-7000-8000-000000000010",
  "channel_id": "019ae000-0000-7000-8000-000000000020",
  "message_id": "019ae000-0000-7000-8000-000000000050",
  "member_id": "019ae000-0000-7000-8000-000000000005",
  "trigger_id": "rvt_single_use_token",
  "response_url": "https://chat.example.com/apps/respond/019ae000-0000-7000-8000-000000000202/rvr_secret",
  "action": {
    "block_id": "controls",
    "action_id": "approve",
    "value": { "type": "button", "value": "v2.4.0" }
  },
  "occurred_at": "2026-12-19T23:01:00Z"
}
```

Answer with an empty HTTP `200 OK` or one of these JSON objects:

- `{"type": "ack"}` to acknowledge without an immediate message change.
- `{"type": "update_message", "text": "...", "blocks": [...]}` to update the message in place.
- `{"type": "ephemeral", "text": "...", "blocks": [...]}` to send an ephemeral message to the acting member.
- `{"type": "open_modal", "view": { ... }}` to open a modal immediately.

An `update_message` reply can omit `blocks` to keep the existing controls.
Rivet checks the 12,000-character text limit and uses the current blocks for fallback text.

## Modals

An app opens a modal for one member either synchronously via `{"type": "open_modal", "view": ...}` or by calling `views.open` with a single-use `trigger_id` (valid for 30 seconds). Call `views.update` with the modal ID and optional `expected_revision` to replace the view while it stays open.

```json
{
  "trigger_id": "rvt_single_use_token",
  "view": {
    "callback_id": "deploy_form",
    "title": "Deploy release",
    "submit": "Deploy",
    "close": "Cancel",
    "private_metadata": "env=prod",
    "notify_on_close": true,
    "blocks": [
      {
        "type": "input",
        "block_id": "tag_block",
        "label": { "type": "plain_text", "text": "Release tag" },
        "element": {
          "type": "plain_text_input",
          "action_id": "tag_input",
          "placeholder": { "type": "plain_text", "text": "v2.4.0" }
        }
      }
    ]
  }
}
```

Rivet keeps `private_metadata` on the server and never sends it to the client UI.

### Delivery and reconnect behavior

Rivet pushes `modal_opened`, `modal_updated`, and `modal_closed` as live gateway signals addressed only to the target member. Rivet does not write modals to the durable workspace event log. Active modal state lives in Postgres for 30 minutes so a client can still call `modals.get` after a reconnect to refresh an open dialog, or submit it until it closes or expires.

### Handle modal controls

Call `modals.act` with `modal`, `revision`, `block_id`, `action_id`, and `value` when the member uses a button or menu.
For an input block, send changes only when `dispatch_action` is true.
Rivet checks the owner, current revision, control, value, and access to selected members and channels.

The app receives a signed `view_actions` callback with `modal_id`, `revision`, `callback_id`, `private_metadata`, and `action`.
The `action` object has the same fields as in `block_actions`.
Return a successful HTTP status to acknowledge it. Rivet ignores the response body.
Call `views.update` with `expected_revision` to change the modal.

### Handle submit and close callbacks

Rivet accepts one submission at a time for each view revision.
The member can retry after a callback fails.
If `views.update` replaces the view first, Rivet rejects the old reply, including a request to close the modal.

When the member submits the modal via `modals.submit`, Rivet validates required inputs and sends a signed `view_submission` callback. Answer with:

- An empty HTTP `200 OK` or `{"response_action": "clear"}` to close the modal.
- `{"response_action": "errors", "errors": {"tag_block": "Start the tag with v."}}` to keep the modal open and show per-field errors.
- `{"response_action": "update", "view": { ... }}` to replace the modal with a next step.

If `notify_on_close` is `true` and the member cancels the modal via `modals.close`, Rivet sends a signed `view_closed` callback.

## Action messages

Messages sent with `/me` follow the same unread, thread, and notification rules as other messages from people.

## Ephemeral messages

Ephemeral messages appear only for one member. They never enter channel history, search, exports, unread counts, or the workspace event log.

Rivet delivers ephemeral messages in the synchronous RPC answer and as a live `ephemeral_message` gateway signal scoped only to the recipient member. Ephemeral messages live only in client memory for the current session; any proxied block image attached to one expires after 1 hour.

Apps with `messages:write` can also send an ephemeral message directly with `messages.postEphemeral`.

## Request signatures

Every `slash_command`, `block_actions`, `view_actions`, `view_submission`, and `view_closed` callback uses the same HMAC-SHA256 signature headers as outgoing app events (`X-Rivet-Timestamp`, `X-Rivet-Signature`, and `X-Rivet-Event-Id`) over `v1:{timestamp}:{raw_body}`. Use `apps.rotateEventsSecret` to rotate the shared signing secret with a 24-hour overlap window. See [Receive outgoing app events](app-events.md#verify-request-signatures).

## Limits

| Item | Limit |
| --- | --- |
| Command name | 1 to 32 ASCII lowercase letters, numbers, `-`, or `_` |
| Command description / usage hint | 100 characters each, single line |
| Commands per app / per workspace | 25 per app, 200 per workspace |
| Command argument text | 4,000 characters |
| Synchronous callback deadline | 3 seconds |
| Response URL lifetime / uses | 30 minutes, 5 posts |
| Trigger ID lifetime / uses | 30 seconds, single use |
| Modal lifetime / title / metadata | 30 minutes, 48-character title, 3,000-character `private_metadata` |
| Blocks per message / per modal | 50 per message, 100 per modal |
| Serialized blocks JSON size / depth | 64 KiB, maximum nesting depth 8 |
| Images per block list | 10 images |
| Section fields / context items / actions items | 10 fields, 10 context items, 25 actions items |
| Select / choice / overflow options | 100 static select, 10 checkboxes/radios, 2 to 5 overflow |
