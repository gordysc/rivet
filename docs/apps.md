# Connect apps and webhooks

Connect external tools to a Rivet workspace with an app. Each app owns one bot member, scoped bot tokens, and incoming webhooks.

By default, only workspace admins and owners can manage apps. An admin can change the `manage_apps` setting to `members` with `workspaces.updateSettings`. Guests can never manage apps.

## Make an app

Call `apps.create` with a signed-in user token and the `rivet-workspace` header.

```sh
curl -fsS "https://chat.example.com/api/apps.create" \
  -H "Authorization: Bearer rvs_your_session_token" \
  -H "rivet-workspace: 019ae000-0000-7000-8000-000000000001" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "Deploy Bot",
    "description": "Posts build and release alerts.",
    "scopes": ["channels:read", "messages:read", "messages:write"]
  }'
```

The server creates one bot member for the app and returns its `id` and `bot_member` ID. The bot member shows a bot mark in the workspace directory. It has no password or email address, and nobody can sign in as the bot.

Use `apps.update` to change the name, the description, or the scopes of an app. Use `apps.setEnabled` with `"enabled": false` to disable an app. Disabling an app deactivates its bot, rejects all of its tokens and webhooks at once, and closes its open gateway connections.

## Post with an incoming webhook

An incoming webhook posts messages to one fixed channel as the app's bot.

Caution: Keep the webhook URL secret. Anyone with the URL can post to the target channel.

1. Call `apps.createWebhook` with the app ID, the channel ID, and a label.

   ```sh
   curl -fsS "https://chat.example.com/api/apps.createWebhook" \
     -H "Authorization: Bearer rvs_your_session_token" \
     -H "rivet-workspace: 019ae000-0000-7000-8000-000000000001" \
     -H "Content-Type: application/json" \
     -d '{
       "app": "019ae000-0000-7000-8000-000000000010",
       "channel": "019ae000-0000-7000-8000-000000000020",
       "name": "GitHub Actions"
     }'
   ```

   The server adds the bot to the channel if the bot is not in it yet. The response shows the `rvw_...` secret once.

2. Send a `POST` request to `/hooks/{id}/{secret}` with a JSON body.

   ```sh
   curl -fsS "https://chat.example.com/hooks/019ae000-0000-7000-8000-000000000030/rvw_your_webhook_secret" \
     -H "Content-Type: application/json" \
     -d '{"text": "Release *v1.4.0* is live. See <https://ci.example.com/42|build #42>."}'
   ```

   The server answers `ok` in plain text on success.

You can also send `application/x-www-form-urlencoded` with a `payload` field that holds the same JSON object.

```sh
curl -fsS "https://chat.example.com/hooks/019ae000-0000-7000-8000-000000000030/rvw_your_webhook_secret" \
  --data-urlencode 'payload={"text": "Build finished."}'
```

### Webhook payload details

- **Text and fallbacks:** The server uses `text` first. If `text` is absent or empty, it builds text from simple `blocks` (`header`, `section`, `context`). If `blocks` are also empty, it uses `attachments` (`title`, `text`, or `fallback`).
- **Slack mrkdwn:** Rivet supports `*bold*`, `_italic_`, `~strike~`, code spans, code blocks, and `<url|label>` links. The server converts Slack `<!date^...|fallback>`, `<!subteam^...|@group>`, `<@U...|name>`, and `<#C...|name>` entities into plain text.
- **Broadcast mentions:** `<!channel>`, `<!here>`, and `<!everyone>` follow the workspace `mention_everyone` setting for regular members.
- **Custom names and icons:** The server accepts `username` and `icon_emoji` for Slack compatibility, but it ignores both fields. Every webhook message posts under the app's bot identity so no webhook can impersonate a workspace member.
- **Limits:** Each request body can be up to 64 KiB. By default, each webhook allows up to 60 posts per minute.
- **Lifecycle:** A webhook stops if you revoke it with `apps.revokeWebhook`, disable its app, archive the channel, or remove the bot from the channel. Use `apps.rotateWebhook` to replace a leaked secret at once.

### Webhook responses

| Status | Body | Meaning |
| --- | --- | --- |
| `200` | `ok` | The server posted the message. |
| `400` | `invalid_payload` | The JSON or form payload is not valid. |
| `400` | `no_text` | The payload has no usable text, blocks, or attachments. |
| `400` | `msg_too_long` | The message exceeds the 12,000-character limit. |
| `403` | `app_disabled` | The owning app is disabled. |
| `403` | `not_in_channel` | The bot is no longer in the target channel. |
| `403` | `not_allowed` | The workspace policy blocks broadcast mentions for members. |
| `404` | `no_service` | The webhook ID is unknown, the secret is wrong, or the webhook is revoked. |
| `410` | `channel_is_archived` | The target channel is archived. |
| `413` | `payload_too_large` | The request body exceeds 64 KiB. |
| `429` | `rate_limited` | The webhook exceeded its per-minute rate limit. |

## Call the API with a bot token

A bot token authenticates API calls and `/gateway` WebSocket connections as the app's bot.

Caution: Keep every `rvb_...` token secret. The server stores only its hash and cannot show the token again.

1. Issue a named token with `apps.createToken`.

   ```sh
   curl -fsS "https://chat.example.com/api/apps.createToken" \
     -H "Authorization: Bearer rvs_your_session_token" \
     -H "rivet-workspace: 019ae000-0000-7000-8000-000000000001" \
     -H "Content-Type: application/json" \
     -d '{
       "app": "019ae000-0000-7000-8000-000000000010",
       "name": "Production worker"
     }'
   ```

2. Add the bot to every channel where it must post or read private messages with `channels.invite`.
3. Send API calls with `Authorization: Bearer rvb_...`.

   ```sh
   curl -fsS "https://chat.example.com/api/messages.post" \
     -H "Authorization: Bearer rvb_your_bot_token" \
     -H "Content-Type: application/json" \
     -d '{
       "channel": "019ae000-0000-7000-8000-000000000020",
       "text": "Deployment complete.",
       "thread": null,
       "broadcast": false,
       "nonce": "019ae000-0000-7000-8000-000000000099"
     }'
   ```

The `rivet-workspace` header is optional for bot tokens because each token belongs to one workspace. If you send `rivet-workspace`, it must match the app's workspace.

A bot token can also open `/gateway` with `Authorization: Bearer rvb_...`. The gateway sends only events that the bot's scopes and channel memberships allow. Revoke a single token at any time with `apps.revokeToken`; any open gateway connection on that token closes at once.

## Scopes

Every API method is closed to bot tokens by default. A bot can call a method only when its app holds the required scope.

| Scope | Allowed API methods and routes |
| --- | --- |
| `channels:read` | `channels.browse`, `channels.members`, `bookmarks.list`. Also lets the bot read unjoined public channels with other read scopes. |
| `messages:read` | `messages.history`, `threads.list`, `threads.get`, `pins.list`, `search.messages`, `emoji.list`, `GET /emoji/{id}`, custom emoji events on `/gateway`. |
| `messages:write` | `messages.post`, `messages.postEphemeral`, `messages.forward` (also requires `messages:read`), `messages.edit` (own messages), `messages.delete` (own messages). |
| `reactions:write` | `messages.react`. |
| `people:read` | `members.list`, member update events, and presence signals on `/gateway`. |
| `files:read` | `files.list`, `search.files`, `GET /files/{id}`, `GET /files/{id}/thumbnail`. |
| `files:write` | `POST /files`, `files.rename` (own files), `files.delete` (own files). |
| `commands` | Register and receive workspace slash commands. |
| `interactions` | Receive `block_actions`, `view_actions`, `view_submission`, and `view_closed` callbacks, and call `views.open` and `views.update`. |

Account methods, sessions, workspace administration, audit logs, app management, invites, custom emoji management, reminders, scheduled messages, drafts, saved items, sidebar sections, and personal preferences are never open to bot tokens. A bot never sees a private channel unless someone adds it to that channel.

## Receive outgoing events

Subscribe an app to signed HTTPS callbacks for messages, mentions, reactions, channels, and workspace joins. See [Receive outgoing app events](app-events.md).

## Build slash commands and interactive messages

Register slash commands, attach interactive blocks to messages, handle button and select callbacks, and open modals. See [Build slash commands and interactive messages](app-commands.md).
