//! A local named pipe with an explicit Windows access list for one account.

use std::io::{self, ErrorKind};
use std::os::windows::io::AsHandle;
use std::time::Duration;

use interprocess::os::windows::named_pipe::tokio::{DuplexPipeStream, PipeListener};
use interprocess::os::windows::named_pipe::{PipeListenerOptions, pipe_mode::Bytes};
use interprocess::os::windows::security_descriptor::SecurityDescriptor;
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use widestring::U16CString;

/// A separate name for each user also permits concurrent logins.
fn path(sid: &str) -> String {
    format!(r"\\.\pipe\dev.rivet.Rivet-mcp-{sid}")
}

/// Opens the local client end without permission to impersonate this process.
///
/// # Errors
/// Returns an error if Windows cannot identify the user or open the pipe.
pub(super) async fn connect() -> io::Result<NamedPipeClient> {
    let name = path(&rivet_pipe::user_sid()?);
    // Another agent may have connected just before the listener replaces an instance.
    for _ in 0..20 {
        match ClientOptions::new().security_qos_flags(0).open(&name) {
            Err(error) if error.raw_os_error() == Some(231) => tokio::time::sleep(Duration::from_millis(10)).await,
            result => {
                let pipe = result?;
                rivet_pipe::verify(pipe.as_handle())?;
                return Ok(pipe);
            }
        }
    }
    Err(ErrorKind::WouldBlock.into())
}

/// Each new instance inherits the listener's protected access list.
pub(super) struct Listener(PipeListener<Bytes, Bytes>);

/// A pipe that closes immediately when access stops, even if the peer stops reading.
pub(super) struct Stream(pub(super) DuplexPipeStream<Bytes>);

impl Drop for Stream {
    fn drop(&mut self) {
        // Do not leave a background thread in FlushFileBuffers for a stalled reader.
        self.0.assume_flushed();
    }
}

impl Listener {
    /// Requires the first pipe instance and refuses remote connections.
    ///
    /// # Errors
    /// Returns an error if the access list or pipe creation fails.
    pub(super) async fn bind() -> io::Result<Self> {
        let user = rivet_pipe::user_sid()?;
        // A protected DACL grants access only to this SID, including for subsequent instances.
        let acl = U16CString::from_str(format!("O:{user}D:P(A;;GA;;;{user})")).map_err(|_| ErrorKind::InvalidInput)?;
        let descriptor = SecurityDescriptor::deserialize(&acl)?;
        PipeListenerOptions::new()
            .path(path(&user))
            .accept_remote(false)
            .security_descriptor(Some(descriptor))
            .create_tokio_duplex::<Bytes>()
            .map(Self)
    }

    /// Windows checks the user against the access list at each open.
    ///
    /// # Errors
    /// Returns an error if Windows cannot supply the next pipe instance.
    pub(super) async fn accept(&self) -> io::Result<Stream> {
        self.0.accept().await.map(Stream)
    }
}

impl super::protocol::PeerOutput for &DuplexPipeStream<Bytes> {
    async fn peer_closed(&self) {
        // Windows named pipes do not support half-close, so read EOF always means a dead peer.
    }
}
