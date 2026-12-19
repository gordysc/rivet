//! Tests that talk to a real server over HTTP and WebSockets, each with a database of its own.
//!
//! They need Postgres: `make dev/up` starts one, and `make check/test` points `DATABASE_URL` at it.

#![expect(clippy::unwrap_used, reason = "a failed unwrap is a failed test")]

mod accounts;
mod channels;
mod gateway;
mod harness;
mod limits;
mod members;
mod messages;
mod presence;
mod sessions;
mod two_factor;
mod workspaces;
