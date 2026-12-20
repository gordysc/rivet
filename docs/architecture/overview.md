# How Rivet is built

Rivet is meant for a company of thousands, running on machines the company owns. That asks for two
things that pull against each other: it has to grow, and one person has to be able to run it. So there
is one kind of server, it holds nothing that matters, and Postgres holds everything that does.

## The API

Each method is one type in `rivet-core`, which is also its request: `channels.create` is
`channel::Create`. The server implements it, the client calls it, and the compiler checks that they
agree. Clients send `POST /api/channels.create` with JSON. Slack's API has the same shape, which makes
it familiar to people writing integrations.

## The log

Every lasting change in a workspace is an event in its log, with a position: 1, 2, 3, and so on. The
app loads a workspace once with `workspaces.boot`, which also says how far the log had got. From then
on it follows the log over a WebSocket, the gateway, and applies each event to its own copy.

That makes the hard cases ordinary. After a lost connection the app says where it got to and is sent
the rest. A second device sees the same events in the same order. Nothing is polled.

A message's place in its channel is the position of the event that posted it. Sorting, paging and "read
up to here" are all comparisons of one number, and don't depend on any server's clock.

### How positions stay in order

A transaction that changes a workspace first locks that workspace's row (`change.rs`). Changes to one
workspace therefore happen one at a time, and positions are in commit order. Without that, a client
could be sent event 8, then have event 7 appear behind it and never know.

The cost is a limit on how fast one workspace can change: one over the length of a transaction, which is
a few milliseconds, so hundreds of changes a second. A company of five thousand sends a few messages a
second at its busiest. Workspaces don't wait for each other, so the number of them isn't limited by
this.

### How events reach people

Each server with someone connected to a workspace runs one task that reads that workspace's log, and
hands each event to its connections. Every connection knows which channels its member is in and passes
on only what they may see. An event is read and turned into JSON once on each server, however many
people get it.

## Several servers

Servers tell each other that a log has grown through Redis, and the message says only that: the events
are read from Postgres. So a notice that's lost or late can't lose or reorder anything. Each server also
looks every few seconds without being told. Typing and presence go through Redis whole, as missing one
doesn't matter.

With a single server Redis isn't needed. Any server can answer any request, so a load balancer needs no
stickiness, and servers can be replaced one at a time: clients reconnect to another and catch up.

## Who may see what

- An **account** is a person's login. An **organisation** owns **workspaces**. A **member** is an
  account in one workspace, and it's what messages, mentions and channels refer to. Nothing in one
  workspace refers to anything in another.
- Every event has an audience: the workspace, everyone but guests, a channel, or one member. The
  gateway checks it for events as they happen and when catching up.
- Every method for a workspace starts from an `Actor`, which exists only for an active member of it.

## What a message says

Message text is Slack's `mrkdwn`, read by `rivet-core`'s `markup` module. Tools that post to Slack
already write it, and a Slack export can be imported without converting anything.

## Who refines a draft

A person can ask an AI provider to refine a draft before sending it. This happens between their
computer and the provider. The server takes no part and doesn't know.

- It's off until the person chooses a provider in Preferences. They use their own account, so Rivet has
  no key of its own and pools nothing.
- **Claude** needs an API key. Anthropic doesn't let other apps use a Claude subscription, so Rivet never
  starts Claude Code and never offers to sign in to claude.ai. The key is kept in the system's keychain.
- **Codex** and **Antigravity** run as the command-line tools that the person installed and signed in
  to. Rivet starts them unmodified, through the modes that their makers document, and never reads what
  they sign in with. Don't call those providers' private APIs with a tool's sign-in: their terms forbid it.
- Antigravity keeps every conversation on disk. Rivet notes the conversation's ID before it sends the
  draft, and deletes the conversation afterwards. If Rivet quits first, the next start deletes it.
- Mentions, links and code are replaced with tokens such as `[[1]]` before a draft leaves the computer.
  An answer that changes a token is refused.
- The answer replaces the draft, as one step to undo. Rivet never sends it.

## Local agents

MCP is off by default. Preferences > Agents controls access on this computer.
Any program under the same OS account can use the read tools, including tools for messages and drafts.
A client name proves nothing. The window checks each action's effect before it runs the action.
Other people can put instructions in messages. Both result formats mark workspace text as untrusted data.

Linux uses a private directory under the login runtime directory. macOS uses a short private path under
`/private/tmp`. Both ends check peer credentials. The directory has mode `0700` and the socket has
mode `0600`. Windows checks the account SID through a protected pipe access list and rejects remote clients.
Rivet opens no TCP port for MCP.

`rivet mcp` answers discovery on standard streams, even when the app is closed.
Each call opens a new local connection. A cancellation closes only that connection.
A restart cannot replay a call. The bridge saves nothing and never opens the keychain.
The app uses its existing session and server permissions.

Rivet implements the small protocol subset with serde and Tokio. The diagnostics crate already uses
`rmcp`. Its full session machinery adds code to the desktop and still needs a separate local transport.
One dispatcher serves both the bridge and the socket. It supports the
[per-request version](https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning)
and the 2025-11-25 and 2025-06-18 handshakes.
`schemars` derives both schemas from each action. Only the desktop enables schemas in core.

Tokio handles streams, deadlines and JSON-RPC. Each agent gets four concurrent calls and 60 calls per minute.
The app accepts 32 connections, queues 16 calls and admits at most 240 calls per minute across connections.
Rune takes at most two calls per frame and calls `actions::run_json` without a queue lock.
A dropped receiver stops the wait and signals the window to cancel any download.
The switch closes the queue, listener and connections. A new listener gets a new queue.

### Reading and following a workspace

`window.location` reports the signed-in account, workspace, conversation, selection and gateway state.
`workspaces.list` also works at the workspace chooser. The search actions use the app's query parser,
time zone, sort order and server cursors. History uses the first or last message sequence for the next anchor.
For lists without a server cursor, pass `next_offset` as `offset` with the same filters.
These pages default to ten items and accept up to 25. The order can change when people edit the list.
Each result includes app links for navigation. A file links to the message that shared it.

The sidebar knows whether a channel has unread messages. Event positions also count unrelated changes.
`channels.unreadCounts` counts other people's unread posts and mentions for one page of joined channels.
It checks the caller's current memberships and read positions in one database snapshot.

The window checks `mcp::visible` for reads, returned objects, resource filters and live updates.
The server still checks each API call. `Backend::read` delivers replies without calling `App::changed`.
Background reads leave the transcript, selection, drafts and read positions alone.
Opening a view and marking a channel or thread read are separate actions.
Only read actions appear in MCP while the app allows read access alone.

[Resources](https://modelcontextprotocol.io/specification/2026-07-28/server/resources)
point to recent live posts. The workspace holds up to 64 pointers without message bodies.
`resources/list` gives the messages and mentions feeds. `resources/templates/list` gives channel and thread patterns.
Read the latest matching pointer with `resources/read`. Use `messages.history` to fetch the message.

Each [subscription](https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/subscriptions)
keeps its own local connection open. Send `subscriptions/listen` with `notifications.resourceSubscriptions`.
Rivet acknowledges the filters before sending `notifications/resources/updated` with the URI and subscription ID.
Each client can open two streams of eight resources each. A full queue of 16 updates ends the stream.
Send `notifications/cancelled` with the original request ID to stop listening.

Clients without subscriptions can call `news.wait` for the next matching post.
The default deadline is 30 seconds. The maximum is 50 seconds.
A zero-second request reads recent news. A null post means no match.
Gateway events and a single timer drive the wait. Disconnecting, closing the workspace or turning off MCP ends it.

### Agent downloads

`files.download` requires write access. To choose a folder, set `RIVET_MCP_DOWNLOAD_DIR` before starting the desktop app.
Use an existing absolute path without symbolic links. The agent can supply only a file name.
Rivet opens each folder relative to its parent and uses the final handle for creation, placement and cleanup.
A hard link publishes the completed file. If the name exists or the filesystem lacks hard links, the download fails.
