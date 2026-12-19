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

/// Keeps the socket path short even when the home and configuration paths are long.
#[cfg(unix)]
fn name(port: u16) -> io::Result<Name<'static>> {
    use interprocess::local_socket::GenericFilePath;

    // The agent and the console can inherit different temporary and runtime directories.
    let uid = rustix::process::geteuid().as_raw();
    let path = std::path::PathBuf::from(format!("/tmp/rivet-diagnostics-{uid}"));
    private_directory(&path, uid)?;
    path.join(format!("{port}.sock")).to_fs_name::<GenericFilePath>()
}

/// Rejects symlinks, other owners and shared directories before either peer uses the socket.
#[cfg(unix)]
fn private_directory(path: &std::path::Path, uid: u32) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    if let Err(error) = std::fs::DirBuilder::new().mode(0o700).create(path)
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(error);
    }
    let metadata = path.symlink_metadata()?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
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
///
/// # Errors
///
/// Returns an error if the console is unavailable, times out or sends an invalid reply.
pub(super) async fn request(port: u16, query: Query) -> io::Result<Value> {
    timeout(TIMEOUT, async {
        let mut stream = Stream::connect(name(port)?).await?;
        write(&mut stream, query).await?;
        read(&mut stream, 128 * 1024).await
    })
    .await?
}

/// Limits concurrent snapshots even when many agents query the same console.
///
/// # Errors
///
/// Returns an error if the listener cannot bind or accept another connection.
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Checks the access rules even when a directory already exists.
    #[test]
    fn socket_directory_must_be_private_and_owned_by_the_user() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("private");
        let uid = rustix::process::geteuid().as_raw();
        private_directory(&directory, uid).unwrap();
        assert!(private_directory(&directory, uid ^ 1).is_err());
        let link = root.path().join("link");
        symlink(&directory, &link).unwrap();
        assert!(private_directory(&link, uid).is_err());
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(private_directory(&directory, uid).is_err());
    }

    /// Both ends must work with configuration paths longer than a Unix socket address.
    #[tokio::test]
    async fn long_configuration_paths_allow_agent_connections() {
        // Only the child gets the long paths. Other tests can read their environment concurrently.
        if std::env::var_os("RIVET_TEST_LONG_HOME").is_none() {
            let root = tempfile::tempdir().unwrap();
            let home = root.path().join("a".repeat(150));
            std::fs::create_dir(&home).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "mcp::socket::tests::long_configuration_paths_allow_agent_connections"])
                .env("RIVET_TEST_LONG_HOME", "1")
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", &home)
                .env("XDG_RUNTIME_DIR", &home)
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = proxy.local_addr().unwrap().port();
        let listener = bind(port).unwrap();
        let _agent = Stream::connect(name(port).unwrap()).await.unwrap();
        timeout(TIMEOUT, listener.accept()).await.unwrap().unwrap();
    }
}
