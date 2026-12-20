//! Tests that talk to a real server over HTTP and WebSockets, each with a database of its own.
//!
//! They need Postgres: `make dev/up` starts one, and `make check/test` points `DATABASE_URL` at it.

#![expect(clippy::unwrap_used, reason = "a failed unwrap is a failed test")]

mod accounts;
mod activity;
mod admin;
mod app_commands;
mod app_events;
mod apps;
mod bookmarks;
mod canvases;
mod channels;
mod compliance;
mod drafts;
mod emoji;
mod exports;
mod files;
mod forward;
mod gateway;
mod groups;
mod harness;
mod imports;
mod limits;
mod links;
mod lists;
mod members;
mod messages;
mod notify;
mod ops;
mod pins;
mod presence;
mod reminders;
mod saved;
mod scheduled;
mod scheduled_statuses;
mod scim;
mod search;
mod sections;
mod sessions;
mod sso;
mod threads;
mod two_factor;
mod workspaces;
