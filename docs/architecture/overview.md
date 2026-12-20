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
