//! Rivet's server.
//!
//! - [`rpc`] turns the methods in `rivet-core` into HTTP routes. Each feature has a module with one
//!   function for each of its methods, and lists them in its `routes`.
//! - [`change`] is how anything is written: it changes rows and logs events in one transaction.
//! - [`gateway`] sends that log to clients as it grows.
//! - [`presence`] tracks who is connected across servers and announces changes.
//! - [`bus`] tells the other servers when it has grown.
//!
//! Servers hold nothing that matters, so any number of them can share one database.

pub mod accounts;
pub mod activity;
pub mod admin;
pub mod app;
pub mod apps;
pub mod auth;
pub mod bookmarks;
pub mod bus;
pub mod canvases;
pub mod change;
pub mod channels;
pub mod compliance;
pub mod config;
pub mod drafts;
pub mod emoji;
pub mod error;
pub mod exports;
pub mod files;
pub mod gateway;
pub mod groups;
pub mod imports;
pub mod invites;
pub mod limits;
pub mod links;
pub mod lists;
pub mod mail;
pub mod members;
pub mod messages;
pub mod metrics;
pub mod notify;
pub mod ops;
pub mod pins;
pub mod presence;
pub mod reminders;
pub mod rpc;
pub mod saved;
pub mod scheduled;
pub mod scheduled_statuses;
pub mod scim;
pub mod search;
pub mod sections;
pub mod sso;
pub mod storage;
pub mod threads;
pub mod totp;
pub mod workspaces;

pub use app::App;
pub use error::{Error, Result};
