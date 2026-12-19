# Security

Report a vulnerability [privately on GitHub](https://github.com/gordysc/rivet/security/advisories/new),
not in a public issue. Only the latest release gets fixes.

Rivet holds a company's conversations. These are the promises it makes:

- Passwords are stored as Argon2id hashes. Session and invite tokens are stored as SHA-256 hashes, so
  a copy of the database doesn't let anyone sign in.
- Tokens, passwords and what people write aren't logged.
- People see only the workspaces they're in and the channels they may read. What they can't see is
  reported as not existing.
- Links open only when they're `http`, `https` or `mailto`.
- Nothing is sent to anyone but the server you choose. There's no telemetry.
