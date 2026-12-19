//! One bounded request per local connection. The diagnostics proxy never sees agent traffic.

use std::io;
use std::time::Duration;

use interprocess::local_socket::tokio::{Listener, Stream, prelude::*};
use interprocess::local_socket::{ListenerOptions, Name};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

use super::Query;
use crate::capture::Monitor;

/// A slow or stale peer cannot hold a request open indefinitely.
const TIMEOUT: Duration = Duration::from_secs(3);

/// Uses a private directory because some Unix systems ignore socket file permissions.
#[cfg(unix)]
fn name(port: u16) -> io::Result<Name<'static>> {
    use interprocess::local_socket::GenericFilePath;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let path = rivet::saved::folder().ok_or(io::ErrorKind::NotFound)?.join("diagnostics");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&path)?;
    let metadata = path.symlink_metadata()?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    path.join(format!("{port}.sock")).to_fs_name::<GenericFilePath>()
}

/// Windows uses a local named pipe with an owner-only access list.
#[cfg(windows)]
fn name(port: u16) -> io::Result<Name<'static>> {
    use interprocess::local_socket::GenericNamespaced;
    format!("rivet-diagnostics-{port}").to_ns_name::<GenericNamespaced>()
}

/// Only the console that owns the loopback port may replace a stale socket.
fn bind(port: u16) -> io::Result<Listener> {
    let options = ListenerOptions::new().name(name(port)?);
    #[cfg(unix)]
    let options = options.try_overwrite(true);
    #[cfg(windows)]
    let options = {
        use interprocess::os::windows::{local_socket::ListenerOptionsExt, security_descriptor::SecurityDescriptor};
        // OW is Windows' owner rights SID. Protect this ACL from inherited permissions.
        options.security_descriptor(SecurityDescriptor::deserialize(widestring::u16cstr!("D:P(A;;GA;;;OW)"))?)
    };
    options.create_tokio()
}

/// Reads a length prefix before allocating storage. Neither peer can request an arbitrary allocation.
async fn read<T: DeserializeOwned>(stream: &mut Stream, max: usize) -> io::Result<T> {
    let size = stream.read_u32().await? as usize;
    if size > max {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; size];
    stream.read_exact(&mut data).await?;
    Ok(serde_json::from_slice(&data)?)
}

/// Writes exactly one JSON document and its byte count.
async fn write(stream: &mut Stream, data: impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(&data)?;
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await
}

/// Opens a fresh connection so the same agent can follow console restarts.
pub(super) async fn request(port: u16, query: Query) -> io::Result<Value> {
    timeout(TIMEOUT, async {
        let mut stream = Stream::connect(name(port)?).await?;
        write(&mut stream, query).await?;
        read(&mut stream, 128 * 1024).await
    })
    .await?
}

/// Limits concurrent snapshots even when many agents query the same console.
pub async fn listen(port: u16, monitor: Monitor) -> io::Result<()> {
    let listener = bind(port)?;
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(4));
    loop {
        let permit = slots.clone().acquire_owned().await.map_err(io::Error::other)?;
        let mut stream = listener.accept().await?;
        let monitor = monitor.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ = timeout(TIMEOUT, async {
                let query: Query = read(&mut stream, 4096).await?;
                if !query.valid() {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                // Drop the guard before sorting, formatting or waiting for a reader.
                let snapshot = monitor.lock().clone();
                write(&mut stream, query.answer(&snapshot, monitor.now())).await
            })
            .await;
        });
    }
}
