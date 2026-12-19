The repository's own rules are in AGENTS.md. Flag anything that breaks them, above all:

- A query or method that could show someone another workspace, a private channel or a direct message
  they aren't in, or let a guest see what isn't theirs. Check the audience of every event logged.
- A write to a workspace's data outside a `Change`, a change that clients aren't told about, or
  `app.db`, network calls or slow work while a `Change` is open.
- Tokens, passwords or message text reaching a log, an error or a fixture.
- SQL built from text, and edits to a migration that's already on main.
- Public items whose documentation is missing, wrong, or only repeats the name.
- `unwrap`, `expect`, slicing or arithmetic that can panic on real data outside tests.
- IO, blocking calls or sleeps on the app's UI thread.

Formatting and lint are checked by CI, so leave them out.
