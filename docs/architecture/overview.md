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
- A person can set up every provider, and chooses a model and an effort for each. Rivet asks the provider
  for its models when Preferences opens, and has no list of its own. Until the person chooses, Claude
  uses the model in `providers.rs`, and the command-line tools use their own defaults. When the
  window gets the focus back, Rivet looks again for the tools that weren't ready.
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
[Agents on your computer](../agents.md) explains it to people.
The window asks before the first read. It pairs the name the client gives with the full path of the program that started the bridge.
Rivet gets the process ID from the socket and checks the executable and parent through the OS.
For a direct connection Rivet uses the client's own executable. An unknown program gets no access.
The name proves nothing. Two scripts that use the same interpreter and name can share a decision.

Each action is a tool, or is in the list of exceptions in `mcp/catalog.rs` with a reason. A test checks this.
Each action declares an effect. Tools, resource requests and subscriptions share one permission check.
Each tool is in one group. `rivet mcp --tools messages,files` offers only those groups, so the list takes less of an agent's context.
A group is not a permission.

- A blocked agent cannot use any of them. The first grant permits reads only.
- Read only refuses every change without a question.
- Ask first requires approval for each change. Act without asking allows ordinary writes and sends.
- Both levels require confirmation for deletion or a change of audience. Sharing an attachment changes the audience.
- An upload always asks, and shows the full path. Rivet refuses a path that contains a link.
- A draft that the person wrote stays. An agent can replace only a draft that an agent saved.
- Agents cannot change their own permissions, choose the provider that refines drafts or install updates.
- Sign-in, passwords, recovery and two-step codes have no tools.

The window holds one question. It admits at most four questions per minute from new agents, and 20 in total.
The person sees the complete arguments, the destination, the names of people and the text of the message before a change.
Rivet refuses a change to a message that neither the window nor the agent has read, because it cannot show the text.
Escape, closing the question, disconnecting and a 45-second deadline all refuse the request.
The window checks the connection, grant, account and destination again before it releases an answer.
It removes hidden and unreadable records before it calculates local offsets. It then adds names and links.
The final check covers the whole answer, including nested links, forwards and file shares.
Rivet withholds the server cursor if filtering removes rows. A cursor can identify a hidden item.
When the person hides channels, thread and Activity counts cover only visible items on the page.
A failed read gives a fixed message. A failed change gives the reason that the window shows. Both result formats identify workspace text as untrusted content that other people can write.

An agent can use a name where an action takes the ID of a conversation, a member or a group, such as `#general` or `@design`.
The window looks up the name before it checks permission, so a question shows the real target. `mcp/names.rs` finds these fields in the schema of each action.
The call fails if nothing has the name, or if several items have it. A hidden conversation counts as absent.

A change can carry an `idempotency_key`. A repeated call with the same key returns the first result.
The window remembers the last 64 keys until it closes. For messages the server also refuses the repeat, so it holds after a restart.
If nobody knows whether a change was made, the repeat fails and asks the agent to check.

Each profile keeps grants, exclusions, a download folder and up to 100 successful actions in `agents.json`.
Each activity entry holds a grant index, a registered action name, a time and identifiers to reopen the result.
It holds no arguments, result text, credentials or URLs. The preferences tool cannot read this file.

Linux uses a private directory under the login runtime directory. macOS uses a short private path under
`/private/tmp`. Both ends check peer credentials. The directory has mode `0700` and the socket has
mode `0600`. Windows grants pipe access only to the current SID and refuses remote clients.
The Windows bridge checks the connected pipe owner and the server account, token restrictions and integrity before sending data.
The small `rivet-pipe` crate isolates these Windows calls. Rivet opens no TCP port for MCP.

An owner can turn agents off for a workspace. The app then treats it as a hidden workspace, but tells the agent why.
The server stores this setting and cannot enforce it.

Preferences > Agents and `rivet mcp --check` show whether the endpoint answers, and what the last agent did.
The terminal gets the report over the socket without a grant. It names the last agent and nothing from a workspace. Only the page also says that an owner turned agents off.

`rivet mcp` keeps one connection open while the app is available. This lets the window show an idle agent.
If the bridge starts offline, it answers discovery itself and tries a fresh connection for each later call.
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
A dropped receiver wakes the window to cancel the call.
Stop all agents closes the queue, listener and connections. It drops questions, cancels HTTP requests and discards late replies.
A new listener gets a new queue.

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
`activity.list` includes the actor name, conversation name and a link to the message.
For reactions the link uses the original message position.

[Resources](https://modelcontextprotocol.io/specification/2026-07-28/server/resources)
point to recent live posts. The workspace holds up to 64 pointers without message bodies.
`resources/list` lists feeds for messages, mentions and replies. `resources/templates/list` gives channel and thread patterns.
Read the latest matching pointer with `resources/read`. Use `messages.history` to fetch the message.

Each [subscription](https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/subscriptions)
belongs to the connection that requested it. The window checks the grant and every filter on each event.
A workspace-wide feed skips hidden posts. A permission edit ends pending waits and subscriptions.
Send `subscriptions/listen` with `notifications.resourceSubscriptions`.
Rivet acknowledges the filters before sending `notifications/resources/updated` with the URI and subscription ID.
Each client can open two streams of eight resources each. A full queue of 16 updates ends the stream.
Send `notifications/cancelled` with the original request ID to stop listening.

Clients without subscriptions can call `news.wait` for the next matching post.
Use `mentions` for mentions and `replies` for thread replies. Combine both filters for replies that mention you.
The live reply feed covers joined channels. Use Activity for older replies in followed threads.
The default deadline is 30 seconds. The maximum is 50 seconds.
A zero-second request reads recent news. A null post means no match.
Gateway events and a single timer drive the wait. Disconnecting, closing the workspace or turning off MCP ends it.

### Agent downloads

`files.download` requires write access and a visible file share. Downloads start disabled.
Choose an existing folder in Preferences > Agents with the system folder picker. Clear the choice to disable downloads.
Rivet rejects symbolic links. An agent can suggest a file name. It cannot choose or read the folder.
A successful call returns only the file ID.
Rivet opens each folder relative to its parent and uses the final handle for creation, placement and cleanup.
A hard link publishes the completed file. If the name exists or the filesystem lacks hard links, the download fails.
