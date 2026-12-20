//! Talks to a Rivet server and keeps a local copy of a workspace. No UI.
//!
//! - [`api`] calls every [`Method`](rivet_core::Method) over HTTP with the headers its scope needs.
//! - [`gateway`] holds the WebSocket open, resumes after a lost connection, and pushes updates.
//! - [`store`] applies `workspaces.boot` and each event into one in-memory copy of the workspace.
//! - [`session`] holds the plain data an app saves between runs, without tokens.
//! - [`upload`] streams files to `/files` with progress updates and cancellation.
//! - [`download`] streams files from `/files/{id}` safely to disk with progress and cancellation.

mod activity;
pub mod api;
pub mod canvas;
pub mod canvas_live;
pub mod download;
pub mod gateway;
pub mod lists;
pub mod sections;
pub mod session;
pub mod store;
mod threads;
pub mod upload;

pub use api::{Api, ClientError};
pub use canvas::{CanvasBatch, CanvasDocument, RenderedBlock, TextRange, TextRangeKind};
pub use download::{DownloadEvent, DownloadHandle, DownloadProgress, safe_download_name};
pub use gateway::{GatewayHandle, Update};
pub use sections::SectionStore;
pub use store::{
    Applied, ChannelPatch, Item, MemberPatch, Notify, NotifyCheck, PendingId, PendingSendRecord, ReminderNotice, ResolvedEmoji,
    SavedRecord, Store, Timeline, Unread,
};
pub use upload::{UploadEvent, UploadHandle, UploadProgress, UploadSource};
pub use url::Url;
