//! Desktop links to workspace content and invitations.
//!
//! The workspace link formats, strict parser, and text scanners live in [`rivet_core::links`] so the server
//! and the desktop app agree on one canonical form. This module re-exports those items for the app.

pub use rivet_core::links::{MAX_RIVET_LINK_LEN, MessageLink, RivetLink, SCHEME, find_in_text, find_links_in_text};

use rivet_client::api::Api;
use rivet_core::account::Secret;
use url::{Url, form_urlencoded};

/// Desktop entry points accept invitations separately from shareable workspace references.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DesktopLink {
    /// A destination in a workspace the reader already belongs to.
    Workspace(RivetLink),
    /// A credential that only the join form may submit.
    Invite(InviteLink),
}

/// A join code bound to the server that issued it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InviteLink {
    /// The normalized API base, including any deployment path.
    pub(crate) server: Url,
    /// The fragment never belongs in a server address or a saved session.
    pub(crate) code: Secret,
}

impl DesktopLink {
    /// Accepts only a workspace destination or a complete, server-specific invitation.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        if let Some(link) = RivetLink::parse(raw) {
            return Some(Self::Workspace(link));
        }
        InviteLink::parse(raw).map(Self::Invite)
    }

    /// Keeps the full link redacted until the instance writes its private IPC frame.
    pub(crate) fn to_secret(&self) -> Secret {
        match self {
            Self::Workspace(link) => Secret::new(link.to_url_string()),
            Self::Invite(link) => link.to_secret(),
        }
    }
}

impl InviteLink {
    /// Separates the secret before parsing the server, so no URL error can include the code.
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        if raw.len() > MAX_RIVET_LINK_LEN || !raw.bytes().all(|b| b.is_ascii_graphic()) {
            return None;
        }
        let (address, code) = raw.split_once('#')?;
        if code.is_empty() || !code.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
            return None;
        }
        let (base, query) = address.split_once('?')?;
        if !base.eq_ignore_ascii_case("rivet://invite") || !query.starts_with("server=") || query.contains('&') {
            return None;
        }
        let (_, value) = form_urlencoded::parse(query.as_bytes()).next()?;
        if value.contains('\\') || value.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return None;
        }
        let server = Api::server_address(Url::parse(&value).ok()?).ok()?;
        Some(Self { server, code: Secret::new(code) })
    }

    /// Encodes the server as one query value and keeps the credential in the fragment.
    pub(crate) fn to_secret(&self) -> Secret {
        let query = form_urlencoded::Serializer::new(String::new()).append_pair("server", self.server.as_str()).finish();
        Secret::new(format!("rivet://invite?{query}#{}", self.code.expose()))
    }
}
