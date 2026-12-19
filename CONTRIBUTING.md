# Contributing

Thanks for helping. Bug reports, ideas and pull requests are all welcome. For anything big, open an
issue first so we can agree on the shape.

## Set up

1. Install [Rust](https://rustup.rs). The right toolchain installs itself.
2. Install Docker, which runs the Postgres and Redis that the server needs.
3. `make dev/run` starts them, the server and the app. `make server/run` leaves out the app.

`make` lists everyday commands, and `make check/help` shows one section. Each prints the command it
runs, so you can also run that yourself.

[AGENTS.md](AGENTS.md) explains how the code is laid out and the rules it follows. It's short, and
it's for people too.

## Send a pull request

- Run `make check/quick` before you push.
- Title it as a [Conventional Commit](https://www.conventionalcommits.org), such as
  `fix(messages): keep the scroll position when a reply arrives`. Pull requests are squashed, so the
  title becomes the commit.
- Add a snapshot in light and dark for anything visible.
- Greptile reviews it once, when you open it. Answer each comment: make a fix, or say why you didn't.
