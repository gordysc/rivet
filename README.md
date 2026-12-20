<div align="center">

<img src="docs/assets/logo.png" width="128" height="128" alt="Rivet">

# Rivet

**Team chat your company runs itself: fast, native, and yours.**

[![CI](https://github.com/gordysc/rivet/actions/workflows/ci.yml/badge.svg)](https://github.com/gordysc/rivet/actions/workflows/ci.yml)
[![MIT license](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

</div>

Rivet is a Slack-style chat for companies that want to hold their own conversations. The server is one
binary over Postgres, and scales by running more of them. The app is native on Linux, macOS and
Windows, written in Rust and drawn on the GPU with [Rune](https://github.com/anomalyco/rune). There's
no browser inside it and no telemetry.

It's early. The [issues](https://github.com/gordysc/rivet/issues) show what's built and what's next.

## Run the server

```sh
git clone https://github.com/gordysc/rivet
cd rivet
make server/run    # starts Postgres and Redis in Docker, then the server on port 7400
```

You need [Rust](https://rustup.rs) and Docker.

To run Rivet in production with TLS, follow [docs/deploy.md](docs/deploy.md).

## Run the app

```sh
make app/run     # sign in to the server above, at localhost:7400
make app/demo    # or look at a made-up workspace, without a server
```

To work on both, use `make dev/run`. It runs the server and a debug build of the app in one terminal.
Close the app or press Ctrl+C to stop both.

Run `make dev/diagnostics` to open both apps with the [Rune diagnostics console](docs/diagnostics.md).
It traces local traffic, combines both logs and charts CPU, memory and transfer rates.
Agents can [query the live session over MCP](docs/diagnostics.md#connect-an-agent).

Agents on your computer can also work in Rivet itself. [docs/agents.md](docs/agents.md) says how to connect one.

On Linux, install the headers for libxkbcommon and Wayland first. On Debian and Ubuntu, the packages are
`libxkbcommon-dev` and `libwayland-dev`.

On macOS, the keychain asks for your password after each rebuild. To stop this, create an Apple
Development certificate in Xcode, in **Settings > Accounts > Manage Certificates**. A free Apple ID is
enough. The `make` commands that run the app then sign each build. When macOS asks again, select
**Always Allow**.

`make` without a target lists all the commands.

## How it works

```mermaid
flowchart LR
  app[Rivet app] -- API calls --> one[rivet-server]
  one -- events --> app
  one & two[rivet-server] <--> db[(Postgres)]
  one & two <-. "something changed" .-> redis[(Redis)]
```

Everything that changes in a workspace is an event in its log, in order. The app keeps its own copy and
follows the log, so it's instant to use, and after a lost connection it picks up where it left off.
[docs/architecture](docs/architecture/overview.md) has the rest.

## License

[MIT](LICENSE). [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) lists the bundled works. Rivet isn't affiliated with Slack Technologies.
