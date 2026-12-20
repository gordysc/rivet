# Working on Rivet

Rivet is team chat a company can run itself: a server and a native desktop app, both in Rust. The app
is drawn with [Rune](https://github.com/anomalyco/rune). This guide is for anyone changing it, human
or not.

## Layout

| Crate | Holds | Depends on |
| --- | --- | --- |
| `rivet-core` | What the server and client agree on: types, API methods, gateway events. No IO. | nothing of ours |
| `rivet-server` | The API, the gateway and the database | core |
| `rivet-client` | Typed API calls, the live gateway, and an in-memory workspace store. No UI. | core |
| `rivet` | The desktop app | client, core |

A feature has the same name everywhere. Channels are `channel.rs` in core and `channels.rs` in the
server, so to add a feature, add a module to each and one line where the others are listed.

[docs/architecture](docs/architecture/overview.md) says why it's built this way. Read it before
changing how the parts fit.

## The client

- `rivet-client` has no UI and does not depend on Rune.
- **`api.rs`** calls any `Method` with only the headers its scope needs. Plain `http://` is allowed
  only for loopback unless explicitly opted in with `Api::new_insecure`.
- **`gateway.rs`** owns the WebSocket connection, resumes from the last sequence number it delivered,
  pings on a fixed schedule, and reconnects with jittered exponential backoff until the handle is
  dropped, the server asks for a reload, or the session ends.
- **`store.rs`** is pure: no IO and no clock reads. Callers pass timestamps in, apply `BootOutput` and
  gateway events, and read timelines, unread counts, typing and presence from hash-backed maps.
- **`session.rs`** defines the versioned data saved between runs, never tokens.

## The app

- **State** is one `App` in `app.rs`, with a `Home` for the open workspace. The code that draws only
  reads it. Call `App::changed` after a change: it saves the state, loads messages and marks them read.
- **Never block the window.** `Backend::call` sends a request and gives its answer to a closure.
- **`pages/`** has one file for each page or pane. **`ui/`** has the parts that pages share. Look in
  `ui/widgets.rs` and in Rune's kit before you draw something new.
- **Colours** come from the kit and `theme::Tokens`, never from a literal in a page. The kit's
  `surface_float` is the colour of text, so use `Tokens::raised` behind a part that floats.
- **Add a scene** in `demo.rs` for each new state, and list it in `launch.rs`. The tests draw each scene
  at two sizes in both themes. Look at it in light and dark: `make app/snap SCENE=thread THEME=light`.
  `make app/sheet` puts many scenes in one picture.
- **Add a `.key()`** to each element that comes and goes, and to each element that a test presses.
- **A new button needs an action.** Add every new desktop capability to `actions/` (`actions::ACTIONS`), and share that one path between the UI and the action.

## The server

- **A method of the API** is a request type in core with `method!(Create, "channels.create" => Output)`,
  an `async fn create(app: App, actor: Actor, req: Create) -> Result<Output>` in the server, and
  `.on(create)` in that module's `routes`. The caller is `Anyone`, `SignedIn` or `Actor`.
- **Every write** to a workspace goes through a `Change`: `begin`, change rows with `change.db()`, `log`
  an event for whoever should know, `commit`. Inside one, never use `app.db` and never do anything
  slow. `change.rs` says why. Events in the log are kept, so a field added to anything inside one
  needs `#[serde(default)]`. When an event changes shape, add a sample in
  `crates/rivet-core/tests/events/` and never edit old ones. There are four exceptions.
  Presence (`presence.rs`) is a partial one: live connections, heartbeats and idle updates aren't in
  the event log and write directly without locking the workspace, while `presence.set` (manual
  `away`) does use a `Change`. The sweep in `files.rs`, which removes uploads that nobody shared, is
  another: no one sees it, and it locks each row. The preview worker in `links/` is the third: no one
  sees its queue, cache and images, and a lease or a row lock protects each row. Attaching a preview
  to a message does use a `Change`. Live canvas edits (`canvases/`) are the fourth: keystrokes,
  history checkpoints and block comments lock only that canvas's row and write to the
  per-canvas `canvas_ops` log so editing never stalls the workspace lock or floods `events`, while
  canvas metadata changes (create, rename, duplicate, share, restore, delete) still use a `Change`.
- **Every read and write is limited** to `actor.workspace`, and to channels that `channels::access` or
  `channels::writable` allows. Answer "not found" for what the caller may not know exists. A read that
  checks access and queries in separate statements uses `app.snapshot()` so both see one moment.
- **Schema changes** are a new file in `migrations/`, which
  `make server/migration NAME=pins` names with the time. Never edit one that's been merged. If `main`
  gains a later one than yours, give yours a later time.
- **Queries** use `sqlx::query_as` with `bind`. Never build SQL from text.

## Documentation

Good documentation is part of the change, and CI fails without it. A file that isn't documented
in full yet has an `#![allow]` at the top. When you change such a file, document all of it and remove
that line.

- Write for a reader who is new to Rust.
- `///` on every item, field and variant, public or private, and `//!` at the top of every module. The
  first sentence stands alone and says what the thing is or does.
- Say what the name and type can't: units, limits, who may call it, what happens at the edges, why.
  "Its ID." is fine for an ID; `/// Sets the name.` on `set_name` is noise.
- `# Errors` on every public function returning a `Result`, and `# Panics` where one can panic.
- Comments inside functions say why, when the code can't. They also explain the Rust that a newcomer
  can miss: why a value is cloned or moved, what a closure captures, what a lifetime ties together,
  when a guard drops, what `?` converts, why a bound is `Send`. Don't narrate plain code line by line.
- `// SAFETY:` above every `unsafe` block, with the invariant that makes it sound.
- In `Cargo.toml`, say why each dependency is there and what each feature turns on.
- Plain words and short sentences, in present tense. Document how it is, not how it came to be.
- Docs, READMEs and error messages use Simplified Technical English: active voice, one instruction in
  a sentence, 20 words at most for an instruction and 25 for a description.

## Tests

- In client and app tests, build core types from `rivet_core::samples` and set the fields each test needs.
- Server behaviour is tested from outside, in `crates/rivet-server/tests/api/`, as a client would see
  it. `Person` signs up, joins and calls methods; `Gateway` listens. Each test has its own database.
- Test what people can see happen, including what must be refused: another workspace, a private
  channel, a guest.
- A bug fix starts with a test that fails.
- When CI fails, `make check/ci-failures PR=56` prints the failed tests and their messages.
  `make check/ci` shows every open pull request.

## Rules

- Tokens, passwords and message text never reach a log, an error or a fixture. Wrap secrets in `Secret`.
- No `unwrap` or `expect` outside tests, unless the message says why it can't happen.
- Errors are sentences for people: what went wrong and what to do about it.
- UI text is sentence case, plain and short. Buttons name what they do.
- Rivet must run on Linux, macOS and Windows. CI checks Linux only, so put anything that differs
  behind `cfg` and say which systems you couldn't try.

## Work in parallel

- **Merge the shared parts first.** Types in core, the schema and the layout of a module go to `main`
  before anyone branches for work that needs them. Otherwise every branch has to be rebased.
- **Give each worktree its own database**: `make worktree/env ISSUE=42`, then use `make` as usual. Run
  `make worktree/clean` when you finish. Uploads stay beside the database, not in the worktree: in
  `~/.local/share/rivet-dev/`, with a folder for each database.
- Optionally run `make branch/rebase` to rebase onto `origin/main` with Python 3. The script uses
  `rustfmt` to join braced imports. After a squash merge, use `make branch/rebase FROM=<old-parent-tip>`
  to replay only the child commits.

## Before you push

Before you push, run `make check/quick` to check formatting and migrations, run Clippy and build
the docs. CI runs the tests on every pull request except those that only change documentation.
`make check/all` runs the tests on your own computer too.

Commits and PR titles are Conventional Commits, such as `feat(channels): add topics`. Keep a pull
request to one issue. Greptile reviews each one once, when it's opened, so open it when it's ready,
then fix or answer every comment. Don't ask it to review your changes again.
