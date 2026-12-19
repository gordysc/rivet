# Receive outgoing app events

Subscribe a workspace app to outgoing HTTPS events. Rivet sends signed JSON `POST` requests to your URL when matching workspace events happen.

Only app managers can configure event subscriptions. By default, admins and owners manage apps. Guests and bot tokens can never manage event subscriptions.

## Set up an event subscription

You can provision the signing secret first so your server can verify the initial URL challenge.

1. Call `apps.rotateEventsSecret` with your app ID to generate an `rves_...` signing secret.
2. Save the signing secret in your receiver. Rivet shows each secret once and cannot show it again.
3. Call `apps.setEvents` with the app ID, your HTTPS URL, and a non-empty list of event types.

```sh
curl -fsS "https://chat.example.com/api/apps.setEvents" \
  -H "Authorization: Bearer rvs_your_session_token" \
  -H "rivet-workspace: 019ae000-0000-7000-8000-000000000001" \
  -H "Content-Type: application/json" \
  -d '{
    "app": "019ae000-0000-7000-8000-000000000010",
    "url": "https://bot.example.com/rivet/events",
    "events": ["message.posted", "app.mention", "reaction.added"]
  }'
```

If you skip step 1, `apps.setEvents` creates the first signing secret and returns it once in `signing_secret`.

The app must hold the required scope for every event type in `events`.

### Answer the URL verification challenge

Before Rivet saves a new or changed URL, it sends a signed `url_verification` request.

```json
{
  "schema_version": 1,
  "type": "url_verification",
  "workspace_id": "019ae000-0000-7000-8000-000000000001",
  "app_id": "019ae000-0000-7000-8000-000000000010",
  "challenge": "rvc_random_token"
}
```

1. Verify the `X-Rivet-Signature` header before you answer.
2. Return HTTP `200 OK` with JSON containing the exact `challenge` string.

```json
{
  "challenge": "rvc_random_token"
}
```

Rivet refuses the URL if the response status, JSON format, or challenge value does not match.

## Manage a subscription

| Method | Purpose |
| --- | --- |
| `apps.setEvents` | Create or update the destination URL and subscribed event types. |
| `apps.getEvents` | Read the subscription, secret rotation metadata, and recent delivery history. |
| `apps.rotateEventsSecret` | Create a new signing secret with a 24-hour overlap window for the old secret. |
| `apps.testEvents` | Send one signed synthetic `test` event and record the result in history. |
| `apps.setEventsPaused` | Pause or resume event delivery for the app. |
| `apps.removeEvents` | Delete the subscription, its pending deliveries, and its signing secret. |

Every management action writes an entry to the workspace audit log. Audit entries never include receiver URLs, signing secrets, or message text.

## Verify request signatures

Rivet signs every outgoing request with HMAC-SHA256. Each request carries these headers:

- `X-Rivet-Timestamp`: Unix timestamp in whole seconds.
- `X-Rivet-Signature`: One or more comma-separated `v1=<hex>` signatures.
- `X-Rivet-Event-Id`: Stable UUID for `event` and `test` requests.

Rivet computes each signature over the exact string `v1:{timestamp}:{raw_body}`.

During a 24-hour rotation window after `apps.rotateEventsSecret`, `X-Rivet-Signature` contains two entries: the new signature and the previous signature. Accept the request if any `v1=` entry matches your secret in constant time.

Reject requests whose `X-Rivet-Timestamp` is more than 300 seconds away from your server clock to stop replay attacks.

### Constant-time verification example (Python)

```python
import hashlib
import hmac
import time


def verify_rivet_signature(secret: str, timestamp: str, raw_body: bytes, header: str) -> bool:
    try:
        sent_at = int(timestamp)
    except ValueError:
        return False
    if abs(time.time() - sent_at) > 300:
        return False

    signed = b"v1:" + timestamp.encode("utf-8") + b":" + raw_body
    expected = hmac.new(secret.encode("utf-8"), signed, hashlib.sha256).hexdigest()

    for part in header.split(","):
        token = part.strip()
        if not token.startswith("v1="):
            continue
        candidate = token[3:]
        if hmac.compare_digest(candidate, expected):
            return True
    return False
```

Set `RIVET_SECRET_KEY` on the Rivet server to encrypt stored signing secrets at rest with XChaCha20-Poly1305.

## Event payloads (schema version 1)

Every workspace event uses a public, versioned JSON envelope separate from Rivet's internal gateway events.

```json
{
  "schema_version": 1,
  "type": "event",
  "event_id": "019ae000-0000-7000-8000-000000000099",
  "workspace_id": "019ae000-0000-7000-8000-000000000001",
  "app_id": "019ae000-0000-7000-8000-000000000010",
  "occurred_at": "2026-12-19T23:00:00Z",
  "event": {
    "type": "message.posted",
    "message": {
      "id": "019ae000-0000-7000-8000-000000000050",
      "channel_id": "019ae000-0000-7000-8000-000000000020",
      "author_id": "019ae000-0000-7000-8000-000000000005",
      "text": "Deployment complete.",
      "broadcast": false,
      "created_at": "2026-12-19T23:00:00Z"
    },
    "mentions": [],
    "mentions_everyone": false
  }
}
```

### Synthetic test payload

`apps.testEvents` sends this payload:

```json
{
  "schema_version": 1,
  "type": "test",
  "event_id": "019ae000-0000-7000-8000-0000000000aa",
  "workspace_id": "019ae000-0000-7000-8000-000000000001",
  "app_id": "019ae000-0000-7000-8000-000000000010",
  "occurred_at": "2026-12-19T23:00:00Z"
}
```

### Supported event types

| Event type | Required scope | Visibility rule at send time | Payload fields |
| --- | --- | --- | --- |
| `message.posted` | `messages:read` | Public or private channel where the bot is a member. | `message`, `mentions`, `mentions_everyone` |
| `message.edited` | `messages:read` | Channel where the bot is a member. | `message` |
| `message.deleted` | `messages:read` | Channel where the bot is a member. Never includes text. | `channel_id`, `message_id`, `thread_id`, `deleted_at` |
| `app.mention` | `messages:read` | Channel where the bot is a member and the message mentions the bot. | `message` |
| `message.dm` | `messages:read` | Direct or group message where the bot is a member. | `message` |
| `reaction.added` | `messages:read` | Live message in a channel where the bot is a member. | `channel_id`, `message_id`, `member_id`, `emoji` |
| `reaction.removed` | `messages:read` | Live message in a channel where the bot is a member. | `channel_id`, `message_id`, `member_id`, `emoji` |
| `member.joined_channel` | `channels:read` | Public or private channel where the bot is a member. | `channel_id`, `member_id` |
| `member.left_channel` | `channels:read` | Public or private channel where the bot is a member. | `channel_id`, `member_id` |
| `channel.created` | `channels:read` | Public channel, or private channel where the bot is a member. | `channel` |
| `channel.renamed` | `channels:read` | Public channel, or private channel where the bot is a member. | `channel` |
| `channel.archived` | `channels:read` | Public channel, or private channel where the bot is a member. | `channel` |
| `member.joined_workspace` | `people:read` | Active workspace member other than the bot itself. | `member` |

Note: `channels.openDirect` currently refuses opening direct messages with bots. The `message.dm` event type is ready for direct messages when a bot is a member of one.

### Nested object shapes

- **`message`**: `id`, `channel_id`, `author_id`, `text`, optional `thread_id`, `broadcast`, `created_at`, optional `edited_at`.
- **`channel`**: `id`, `name`, `kind` (`public` or `private`), `topic`, `purpose`, `archived`, optional `created_by`, `created_at`.
- **`member`**: `id`, `display_name`, `full_name`, `role`, `bot`, `joined_at`.

## Permissions and loop protection

Rivet checks permissions again before every delivery attempt, not only when the event happens.

- If the bot leaves a channel, pending and new events for that channel stop at once.
- If a manager removes a scope from the app, pending and new events requiring that scope stop at once.
- If a message is deleted or removed by retention, pending deliveries for that message drop at once. Content held under a legal hold is never sent.
- A bot never receives events for its own messages, edits, deletions, reactions, or incoming webhook posts.

## Delivery, ordering, and retries

- **At-least-once delivery:** Rivet keeps one stable `event_id` across retries and server takeovers. Deduplicate events by `event_id` in your receiver.
- **Per-channel order:** For one app and one channel, Rivet delivers events in event-log order. The next event in that channel waits until the earlier event succeeds, is dropped by a live permission check, or hits its retry or age limit. Events in different channels and workspace-level events can arrive concurrently.
- **Retries and backoff:** Any non-2xx status other than `410` retries with growing, random delays up to 8 tries and 24 hours of event age.
- **`Retry-After`:** Rivet honours `Retry-After` headers (seconds or HTTP-date) up to one hour.
- **`410 Gone`:** Answering HTTP `410` ends the subscription at once, clears pending deliveries, and emails the app's managers.
- **Automatic pause:** Ten failed delivery attempts in a row pause the subscription and email the app's managers with the reason. Fix the receiver, then call `apps.setEventsPaused` with `"paused": false`.
- **Delivery history:** `apps.getEvents` keeps the last 100 attempts for managers with timestamp, event type, attempt number, status code, error label, and duration. History never stores request or response bodies.

## Network safety

- Production subscriptions require `https://` on port 443 with no credentials in the URL.
- Rivet resolves DNS itself and refuses any private, loopback, link-local, or cloud metadata address.
- Rivet refuses cross-host redirects and refuses `301`, `302`, and `303` redirects on `POST`.
- Each attempt uses short connect and total time limits and reads only a small response body.
- Per-app and per-workspace concurrency limits prevent a slow receiver from delaying other apps or workspaces.
