//! Talks to a Rivet server and keeps a local copy of a workspace. No UI.
//!
//! - [`api`] calls every [`Method`](rivet_core::Method) over HTTP with the headers its scope needs.
//! - [`gateway`] holds the WebSocket open, resumes after a lost connection, and pushes updates.
//! - [`store`] applies `workspaces.boot` and each event into one in-memory copy of the workspace.
//! - [`session`] holds the plain data an app saves between runs, without tokens.

pub mod api;
pub mod gateway;
pub mod sections;
pub mod session;
pub mod store;
mod threads;

pub use api::{Api, ClientError};
pub use gateway::{GatewayHandle, Update};
pub use sections::SectionStore;
pub use store::{Applied, Item, Notify, ReminderNotice, SavedRecord, Store, Timeline, Unread};
pub use url::Url;
