//! A private Unix socket. Both ends check the kernel's peer credentials.

use std::fs::{self, DirBuilder, File, Permissions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{Mode, OFlags};
use tokio::net::{UnixListener, UnixStream};

/// The effective ID also owns new files and sockets.
fn uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// Refuses other accounts, even if a connection gets past the directory permissions.
fn check_user(peer: u32) -> io::Result<()> {
    if peer == uid() { Ok(()) } else { Err(ErrorKind::PermissionDenied.into()) }
}

/// Checks every component before use. Only root or this account can replace a child.
/// A sticky temporary directory also protects children that this account owns.
fn check_path(dir: &Path) -> io::Result<()> {
    if !dir.is_absolute() || dir.components().any(|part| part == std::path::Component::ParentDir) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mut path = PathBuf::new();
    for part in dir.components() {
        path.push(part);
        let meta = path.symlink_metadata()?;
        if !meta.is_dir() || (meta.uid() != 0 && meta.uid() != uid()) || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0) {
            return Err(ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}

/// Checks a private directory without changing permissions on an existing path.
fn private(dir: &Path) -> io::Result<()> {
    check_path(dir)?;
    let meta = dir.symlink_metadata()?;
    check_user(meta.uid())?;
    if meta.mode() & 0o7777 != 0o700 {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

/// Uses the login runtime directory or its standard location for a launcher without XDG variables.
#[cfg(not(target_os = "macos"))]
fn directory() -> io::Result<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(|| PathBuf::from(format!("/run/user/{}", uid())), PathBuf::from);
    private(&base)?;
    Ok(base.join("rivet"))
}

/// Avoids the /tmp symlink and long home or application sandbox paths on macOS.
#[cfg(target_os = "macos")]
fn directory() -> io::Result<PathBuf> {
    let base = Path::new("/private/tmp");
    check_path(base)?;
    Ok(base.join(format!("rivet-{}", uid())))
}

/// Leaves space for the final zero even on macOS, with its 104-byte socket address.
fn address(dir: &Path) -> io::Result<PathBuf> {
    private(dir)?;
    let path = dir.join("mcp.sock");
    if path.as_os_str().len() >= 104 {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok(path)
}

/// Rejects symbolic links, regular files, and sockets that belong to another account.
fn socket(path: &Path) -> io::Result<fs::Metadata> {
    let meta = path.symlink_metadata()?;
    check_user(meta.uid())?;
    if !meta.file_type().is_socket() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(meta)
}

/// Connects without creating any files in the bridge process.
///
/// # Errors
/// Returns an error for an absent, unsafe, or unreachable endpoint.
pub(super) async fn connect() -> io::Result<UnixStream> {
    let path = address(&directory()?)?;
    if socket(&path)?.mode() & 0o7777 != 0o600 {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let stream = UnixStream::connect(path).await?;
    check_user(stream.peer_cred()?.uid())?;
    Ok(stream)
}

/// Holds an exclusive directory lock through cleanup, including during a rapid restart.
pub(super) struct Listener {
    /// Receives local streams.
    listener: UnixListener,
    /// File to remove before the lock drops.
    path: PathBuf,
    /// Identifies our socket if another process replaces the path.
    inode: u64,
    /// The kernel releases this lock even after a crash.
    _lock: File,
}

impl Listener {
    /// Opens the private directory for this login.
    ///
    /// # Errors
    /// Returns an error if the path is unsafe or another app owns the socket.
    pub(super) async fn bind() -> io::Result<Self> {
        Self::at(&directory()?).await
    }

    /// Serializes stale socket recovery with bind. Never takes a live endpoint.
    async fn at(dir: &Path) -> io::Result<Self> {
        check_path(dir.parent().ok_or(ErrorKind::InvalidInput)?)?;
        match DirBuilder::new().mode(0o700).create(dir) {
            Err(error) if error.kind() != ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        let path = address(dir)?;
        let lock = File::from(rustix::fs::open(dir, OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())?);
        lock.try_lock().map_err(|_| ErrorKind::AddrInUse)?;
        match socket(&path) {
            Ok(_) => match UnixStream::connect(&path).await {
                Err(error) if error.kind() == ErrorKind::ConnectionRefused => fs::remove_file(&path)?,
                _ => return Err(ErrorKind::AddrInUse.into()),
            },
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(&path)?;
        // The directory already excludes other accounts before chmod. Never change the process umask.
        fs::set_permissions(&path, Permissions::from_mode(0o600))?;
        let inode = socket(&path)?.ino();
        Ok(Self { listener, path, inode, _lock: lock })
    }

    /// Discards unauthenticated streams without terminating the listener.
    ///
    /// # Errors
    /// Returns a socket error if the operating system cannot accept a connection.
    pub(super) async fn accept(&self) -> io::Result<UnixStream> {
        loop {
            let (stream, _) = self.listener.accept().await?;
            if stream.peer_cred().and_then(|cred| check_user(cred.uid())).is_ok() {
                return Ok(stream);
            }
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if socket(&self.path).is_ok_and(|meta| meta.ino() == self.inode) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl super::protocol::PeerOutput for tokio::net::unix::WriteHalf<'_> {
    async fn peer_closed(&self) {
        loop {
            match self.ready(tokio::io::Interest::WRITABLE).await {
                // Ready::WRITE_CLOSED is set by EPOLLHUP (Linux) or EVFILT_WRITE EV_EOF (macOS)
                // once the peer closes its reading side, not on a write-only half-close.
                Ok(ready) if ready.is_write_closed() => return,
                Err(_) => return,
                Ok(_) => tokio::time::sleep(std::time::Duration::from_millis(25)).await,
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    //! Exercises the real endpoint in a directory unique to each test.

    use super::*;
    use crate::backend::Backend;
    use crate::mcp::{Dispatch, Service, poll, serve_agents};
    use crate::{actions, demo};
    use serde_json::{Value, json};
    use std::os::unix::fs::symlink;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::watch;
    use tokio::time::timeout;

    /// A directory permission error cannot authorize a different peer.
    #[test]
    fn credentials() {
        assert!(check_user(uid()).is_ok());
        assert_eq!(check_user(uid().wrapping_add(1)).unwrap_err().kind(), ErrorKind::PermissionDenied);
    }

    /// Refuses unsafe directories and links. A stale socket is safe to replace under the lock.
    #[tokio::test]
    async fn private_endpoint() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("rivet");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        assert!(Listener::at(&dir).await.is_err());
        fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
        let alias = root.path().join("alias");
        symlink(&dir, &alias).unwrap();
        assert!(Listener::at(&alias).await.is_err());
        assert!(Listener::at(&alias.join("child")).await.is_err());
        assert!(!dir.join("child").exists());
        let path = address(&dir).unwrap();
        let other = root.path().join("other");
        fs::write(&other, []).unwrap();
        symlink(&other, &path).unwrap();
        assert!(Listener::at(&dir).await.is_err());
        assert!(path.is_symlink());
        fs::remove_file(&path).unwrap();
        drop(UnixListener::bind(&path).unwrap());
        let first = Listener::at(&dir).await.unwrap();
        assert_eq!(socket(&path).unwrap().mode() & 0o777, 0o600);
        assert!(Listener::at(&dir).await.is_err());
        let client = UnixStream::connect(&path).await.unwrap();
        first.accept().await.unwrap();
        drop(client);
        drop(first);
        assert!(!path.exists());
    }

    /// Sends a modern request without a legacy handshake.
    async fn request(stream: &mut BufReader<UnixStream>, id: u32, method: &str, mut params: Value) {
        params["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("2026-07-28");
        params["_meta"]["io.modelcontextprotocol/clientCapabilities"] = json!({});
        let line = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        stream.get_mut().write_all(format!("{line}\n").as_bytes()).await.expect("the test stream accepts a request");
    }

    /// Receives a complete JSON-RPC frame.
    async fn response(stream: &mut BufReader<UnixStream>) -> Value {
        let mut line = String::new();
        stream.read_line(&mut line).await.expect("the test stream returns a frame");
        serde_json::from_str(&line).expect("the test frame contains JSON")
    }

    /// Drives two real sockets and the same window queue as the desktop.
    #[tokio::test]
    async fn simultaneous_clients_and_switch() {
        timeout(Duration::from_secs(15), async {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("rivet");
            let listener = Listener::at(&dir).await.unwrap();
            let path = address(&dir).unwrap();
            let mut app = demo::app(Backend::null());
            let (control, changes) = watch::channel(None);
            app.mcp = Some(Service { control, jobs: None, pending: Vec::new(), rate: Default::default() });
            assert!(!app.preferences.mcp);
            actions::run(&mut app, actions::preferences::SetMcp { enabled: true }, |_| {});
            let program = crate::mcp::peer::program(std::process::id()).unwrap();
            app.agents
                .book
                .grants
                .push((crate::mcp::Agent { name: "Unnamed agent".into(), program: program.clone() }, crate::mcp::Level::Read));
            let dispatch = Dispatch {
                jobs: changes.borrow().clone().unwrap(),
                window: Default::default(),
                program,
                stream: std::sync::Arc::new(crate::mcp::Wait { window: Default::default() }),
            };
            let server = tokio::spawn(serve_agents(listener, dispatch));
            let mut first = BufReader::new(UnixStream::connect(&path).await.unwrap());
            let mut second = BufReader::new(UnixStream::connect(&path).await.unwrap());
            request(&mut first, 1, "tools/list", json!({})).await;
            let list = response(&mut first).await;
            let tools = list["result"]["tools"].as_array().unwrap();
            assert!(tools.iter().any(|tool| tool["name"] == "preferences.get"));
            for tool in tools {
                let action = actions::find(tool["name"].as_str().unwrap()).unwrap();
                assert_eq!(tool["annotations"]["readOnlyHint"], action.effect == actions::Effect::Read, "{}", action.name);
            }
            // Drain the connection notice before counting queued calls.
            poll(&mut app, &mut rune::Tx::default());
            request(&mut first, 2, "tools/call", json!({"name":"preferences.set_mcp","arguments":{"enabled":false}})).await;
            assert_eq!(response(&mut first).await["error"]["code"], -32602);
            request(&mut first, 3, "tools/call", json!({"name":"files.list"})).await;
            request(&mut second, 3, "tools/call", json!({"name":"preferences.get","_meta":{"progressToken":"p"}})).await;
            assert_eq!(response(&mut second).await["params"]["progress"], 0);
            // Wait for both calls to enter the queue before this frame. No timing assumptions.
            while app.mcp.as_ref().unwrap().jobs.as_ref().unwrap().len() < 2 {
                tokio::task::yield_now().await;
            }
            poll(&mut app, &mut rune::Tx::default());
            let finished = response(&mut second).await;
            assert_eq!(finished["params"]["progressToken"], "p");
            assert_eq!(finished["params"]["progress"], 1);
            let result = response(&mut second).await;
            assert_eq!(result["result"]["structuredContent"]["data"]["mcp"], true);
            assert_eq!(app.backend.pending_count("files.list"), 1);
            first
                .get_mut()
                .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":3}}\n")
                .await
                .unwrap();
            request(&mut first, 4, "ping", json!({})).await;
            assert_eq!(response(&mut first).await["id"], 4);
            poll(&mut app, &mut rune::Tx::default());
            assert!(app.mcp.as_ref().unwrap().pending.is_empty());
            actions::run(&mut app, actions::preferences::SetMcp { enabled: false }, |_| {});
            server.await.unwrap().unwrap();
            assert!(!path.exists());
            for mut stream in [first, second] {
                assert_eq!(stream.read_line(&mut String::new()).await.unwrap(), 0);
            }
        })
        .await
        .unwrap();
    }

    /// Half-closing a piped socket drains accepted calls, while a dead peer cancels work and questions at once.
    #[tokio::test]
    async fn piped_half_close_drains_and_dead_peer_cancels() {
        timeout(Duration::from_secs(15), async {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("rivet");
            let listener = Listener::at(&dir).await.unwrap();
            let path = address(&dir).unwrap();
            let mut app = demo::app(Backend::null());
            let (control, changes) = watch::channel(None);
            app.mcp = Some(Service { control, jobs: None, pending: Vec::new(), rate: Default::default() });
            actions::run(&mut app, actions::preferences::SetMcp { enabled: true }, |_| {});
            let program = crate::mcp::peer::program(std::process::id()).unwrap();
            let workspace = app.home.as_ref().unwrap().store.workspace().id;
            app.agents
                .book
                .grants
                .push((crate::mcp::Agent { name: "Unnamed agent".into(), program: program.clone() }, crate::mcp::Level::Read));
            let dispatch = Dispatch {
                jobs: changes.borrow().clone().unwrap(),
                window: Default::default(),
                program: program.clone(),
                stream: std::sync::Arc::new(crate::mcp::Wait { window: Default::default() }),
            };
            let server = tokio::spawn(serve_agents(listener, dispatch));

            // 1. Half-close drains accepted tool calls and drops subscriptions and news.wait at once.
            let stream = UnixStream::connect(&path).await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let meta = json!({"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}});
            let frames = [
                json!({
                    "jsonrpc":"2.0","id":1,"method":"subscriptions/listen",
                    "params":{"_meta":meta,"notifications":{"resourceSubscriptions":[format!("rivet://news/{workspace}/messages")]}}
                }),
                json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"news.wait","arguments":{"seconds":30},"_meta":meta}}),
                json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"preferences.get","_meta":meta}}),
            ];
            let batch = frames.into_iter().map(|frame| format!("{frame}\n")).collect::<String>();
            write_half.write_all(batch.as_bytes()).await.unwrap();
            write_half.shutdown().await.unwrap();

            let replies = {
                let read_all = async {
                    let mut out = Vec::new();
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap() == 0 {
                            break out;
                        }
                        out.push(serde_json::from_str::<Value>(&line).expect("piped stream returns JSON frames"));
                    }
                };
                tokio::pin!(read_all);
                loop {
                    tokio::select! {
                        out = &mut read_all => break out,
                        () = tokio::time::sleep(Duration::from_millis(5)) => {
                            poll(&mut app, &mut rune::Tx::default());
                        }
                    }
                }
            };
            assert!(
                replies.iter().any(|frame| frame["id"] == 3 && frame["result"]["structuredContent"]["data"]["mcp"] == true),
                "piped tool call must receive its answer before EOF"
            );
            assert!(replies.iter().all(|frame| frame["id"] != 1 && frame["id"] != 2));
            poll(&mut app, &mut rune::Tx::default());
            assert!(app.mcp.as_ref().unwrap().pending.is_empty());

            // 2. Full disconnect closes an open approval question without waiting for the 5 s drain.
            app.agents.book.grants.clear();
            let mut unapproved = BufReader::new(UnixStream::connect(&path).await.unwrap());
            request(&mut unapproved, 10, "tools/call", json!({"name":"preferences.get"})).await;
            timeout(Duration::from_secs(2), async {
                while app.agents.question.is_none() {
                    poll(&mut app, &mut rune::Tx::default());
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            let dropped = std::time::Instant::now();
            drop(unapproved);
            timeout(Duration::from_secs(2), async {
                while app.agents.question.is_some() {
                    poll(&mut app, &mut rune::Tx::default());
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            assert!(dropped.elapsed() < Duration::from_secs(2));
            assert!(app.agents.book.grants.is_empty());

            // 3. Full disconnect cancels an in-flight call without waiting for the 5 s drain.
            app.agents.book.grants.push((crate::mcp::Agent { name: "Unnamed agent".into(), program }, crate::mcp::Level::Read));
            let mut caller = BufReader::new(UnixStream::connect(&path).await.unwrap());
            request(&mut caller, 11, "tools/call", json!({"name":"files.list"})).await;
            timeout(Duration::from_secs(2), async {
                while app.mcp.as_ref().unwrap().pending.is_empty() {
                    poll(&mut app, &mut rune::Tx::default());
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            let dropped = std::time::Instant::now();
            drop(caller);
            timeout(Duration::from_secs(2), async {
                while !app.mcp.as_ref().unwrap().pending.is_empty() {
                    poll(&mut app, &mut rune::Tx::default());
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            assert!(dropped.elapsed() < Duration::from_secs(2));

            actions::run(&mut app, actions::preferences::SetMcp { enabled: false }, |_| {});
            server.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }
}
