//! Row-level authenticated encryption for the on-disk workspace cache.
//!
//! Every row's JSON payload is encrypted with XChaCha20-Poly1305 using a fresh 24-byte random
//! nonce and associated data that binds the ciphertext to the format version, workspace, table,
//! and primary key. Moving ciphertext to another row or flipping any byte fails decryption.

use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chacha20poly1305::aead::{Aead as _, KeyInit as _, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rivet_core::{ChannelId, MessageId, WorkspaceId};
use uuid::Uuid;

/// Length of an XChaCha20-Poly1305 symmetric key, in bytes.
pub const KEY_LEN: usize = 32;
/// Length of an XChaCha20-Poly1305 random nonce, in bytes.
const NONCE_LEN: usize = 24;
/// Length of the Poly1305 authentication tag appended by the cipher, in bytes.
const TAG_LEN: usize = 16;
/// Ciphertext envelope version byte written before the nonce and encrypted payload.
const CIPHERTEXT_VERSION: u8 = 1;
/// Prefix shared by every associated-data label in version 1 of the cache format.
const AAD_PREFIX: &[u8] = b"rivet-cache:v1:";

/// A 256-bit random key that protects one workspace's SQLite cache file.
///
/// The desktop app stores this key in the operating system's keychain beside the account's session
/// token. `Debug` always prints a placeholder so key bytes never reach logs.
#[derive(Clone, PartialEq, Eq)]
pub struct CacheKey([u8; KEY_LEN]);

// Custom `Debug` hides raw key material so accidental `{key:?}` formatting cannot leak secrets.
impl fmt::Debug for CacheKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CacheKey(…)")
    }
}

impl CacheKey {
    /// Generates a fresh 256-bit random key using the operating system's CSPRNG.
    #[must_use]
    pub fn generate() -> Self {
        Self(rand::random())
    }

    /// Wraps an existing 32-byte key.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(bytes)
    }

    /// Encodes the key as standard ASCII base64 so OS keychains on Linux, macOS, and Windows store
    /// it reliably without binary-encoding quirks.
    #[must_use]
    pub fn encode(&self) -> String {
        STANDARD.encode(self.0)
    }

    /// Decodes a key previously produced by [`Self::encode`].
    ///
    /// Returns `None` when the stored bytes are not valid UTF-8, not valid base64, or not 32 bytes.
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(bytes).ok()?;
        let raw = STANDARD.decode(text.trim()).ok()?;
        // `try_into()` turns a `Vec<u8>` into `[u8; 32]` only when its length matches exactly.
        let fixed: [u8; KEY_LEN] = raw.try_into().ok()?;
        Some(Self(fixed))
    }

    /// Encrypts `plaintext` with a fresh random 24-byte nonce, authenticating `aad` alongside it.
    ///
    /// Output layout: `[version: 1 byte][nonce: 24 bytes][ciphertext + 16-byte tag]`.
    pub(crate) fn encrypt(&self, aad: &[u8], plaintext: &[u8]) -> Option<Vec<u8>> {
        let cipher = XChaCha20Poly1305::new(&self.0.into());
        let nonce_bytes: [u8; NONCE_LEN] = rand::random();
        let ciphertext = cipher.encrypt(&XNonce::from(nonce_bytes), Payload { msg: plaintext, aad }).ok()?;
        let mut out = Vec::with_capacity(1 + NONCE_LEN + ciphertext.len());
        out.push(CIPHERTEXT_VERSION);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);
        Some(out)
    }

    /// Decrypts a blob produced by [`Self::encrypt`] and verifies its version, key, and `aad`.
    ///
    /// Returns `None` if the blob is truncated, has an unknown version, was encrypted with another
    /// key, or fails authentication against `aad`.
    pub(crate) fn decrypt(&self, aad: &[u8], blob: &[u8]) -> Option<Vec<u8>> {
        if blob.len() < 1 + NONCE_LEN + TAG_LEN || blob[0] != CIPHERTEXT_VERSION {
            return None;
        }
        let nonce_bytes: [u8; NONCE_LEN] = blob[1..=NONCE_LEN].try_into().ok()?;
        let ciphertext = &blob[1 + NONCE_LEN..];
        let cipher = XChaCha20Poly1305::new(&self.0.into());
        cipher.decrypt(&XNonce::from(nonce_bytes), Payload { msg: ciphertext, aad }).ok()
    }
}

/// Builds associated data for the cache's encrypted header canary row.
pub(crate) fn aad_header(workspace: WorkspaceId) -> Vec<u8> {
    aad_parts(b"header:", &[workspace.0.as_bytes()])
}

/// Builds associated data for the cached `workspaces.boot` snapshot row.
pub(crate) fn aad_boot(workspace: WorkspaceId) -> Vec<u8> {
    aad_parts(b"boot:", &[workspace.0.as_bytes()])
}

/// Builds associated data for one channel timeline metadata row.
pub(crate) fn aad_timeline(workspace: WorkspaceId, channel: ChannelId) -> Vec<u8> {
    aad_parts(b"timeline:", &[workspace.0.as_bytes(), channel.0.as_bytes()])
}

/// Builds associated data for one thread timeline metadata row.
pub(crate) fn aad_thread(workspace: WorkspaceId, channel: ChannelId, root: MessageId) -> Vec<u8> {
    aad_parts(b"thread:", &[workspace.0.as_bytes(), channel.0.as_bytes(), root.0.as_bytes()])
}

/// Builds associated data for one cached message row.
pub(crate) fn aad_message(workspace: WorkspaceId, channel: ChannelId, thread: &[u8; 16], message: MessageId) -> Vec<u8> {
    aad_parts(b"message:", &[workspace.0.as_bytes(), channel.0.as_bytes(), thread, message.0.as_bytes()])
}

/// Builds associated data for one queued offline message row.
pub(crate) fn aad_pending(workspace: WorkspaceId, nonce: Uuid) -> Vec<u8> {
    aad_parts(b"pending:", &[workspace.0.as_bytes(), nonce.as_bytes()])
}

/// Concatenates the version prefix, table `tag`, and fixed-length key `parts` into one AAD buffer.
fn aad_parts(tag: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let extra: usize = parts.iter().map(|part| part.len()).sum();
    let mut out = Vec::with_capacity(AAD_PREFIX.len() + tag.len() + extra);
    out.extend_from_slice(AAD_PREFIX);
    out.extend_from_slice(tag);
    for part in parts {
        out.extend_from_slice(part);
    }
    out
}
