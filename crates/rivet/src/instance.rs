//! Single-instance coordination for one running copy per user and profile.
//!
//! A second launch detects the running copy, sends an optional validated `rivet://` link and
//! optional desktop activation token over a user-private IPC channel, waits for acknowledgment,
//! and exits. The first copy brings its window forward and navigates to the link.
//!
//! - **Linux and macOS:** A private directory (mode `0o700`), an exclusive lock file
//!   (`instance.lock`), a per-instance random token (`instance.token`, mode `0o600`), and a Unix
//!   domain socket (`instance.sock`, mode `0o600`). If the primary crashes, the OS releases the
//!   lock file immediately and the next launch removes the stale socket and takes over.
//! - **Windows:** A local named pipe (`\\.\pipe\rivet-instance-<hash>`) created with
//!   `first_pipe_instance(true)` and `reject_remote_clients(true)`, paired with the same
//!   per-profile random token in the user's private folder. Windows automatically destroys the
//!   pipe when the owning process crashes. (Not tested on live Windows because CI runs on Linux.)
//!
//! Demo, snapshot (`--snap`, `--tree`, `--script`), and diagnostic starts skip this module.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rand::RngExt;
use rivet_core::account::Secret;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::link::DesktopLink;

/// Maximum byte size accepted on the IPC channel, including the trailing newline.
///
/// Larger messages are rejected immediately so a local process cannot exhaust memory.
pub const MAX_IPC_BYTES: usize = 2048;

/// Maximum length of a forwarded desktop activation token (`XDG_ACTIVATION_TOKEN` /
/// `DESKTOP_STARTUP_ID`), in ASCII bytes.
const MAX_ACTIVATION_TOKEN_LEN: usize = 256;

/// Protocol version required in every IPC handoff frame.
const PROTOCOL_VERSION: u8 = 1;

/// Exact acknowledgment line sent by the primary copy after accepting a handoff.
const ACK_OK: &[u8] = b"OK\n";

/// Exact rejection line sent when a handoff message fails validation or authentication.
const ACK_REJECT: &[u8] = b"ERR\n";

/// Maximum time a connecting secondary copy waits for socket reads and writes.
const IO_TIMEOUT: Duration = Duration::from_secs(2);

/// How many times a secondary copy retries connecting while a primary is finishing socket setup.
const CONNECT_RETRIES: u32 = 20;

/// Delay between secondary connection retries.
const CONNECT_RETRY_DELAY: Duration = Duration::from_millis(50);

/// Name of the exclusive advisory lock file inside an instance directory.
const LOCK_FILE: &str = "instance.lock";

/// Name of the Unix domain socket inside an instance directory.
#[cfg(unix)]
const SOCKET_FILE: &str = "instance.sock";

/// Name of the random per-instance authentication token file inside an instance directory.
const TOKEN_FILE: &str = "instance.token";

/// Data sent by a second launch to the already-running primary copy.
///
/// [`fmt::Debug`] omits raw token contents so secrets never appear in logs.
#[derive(Clone, PartialEq, Eq)]
pub struct IncomingLaunch {
    /// Validated `rivet://` link passed to the second launch, if any.
    pub link: Option<DesktopLink>,
    /// Optional Wayland/X11 activation token from the launching desktop environment.
    pub activation_token: Option<String>,
}

impl fmt::Debug for IncomingLaunch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IncomingLaunch")
            .field("has_link", &self.link.is_some())
            .field("has_activation_token", &self.activation_token.is_some())
            .finish()
    }
}

/// Wire JSON payload exchanged over the local IPC channel.
#[derive(Serialize, Deserialize)]
struct WireMessage {
    /// Wire protocol version; must equal [`PROTOCOL_VERSION`].
    v: u8,
    /// Per-instance authentication token read from [`TOKEN_FILE`].
    token: String,
    /// Optional raw `rivet://` link string, strictly re-parsed by the receiver.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<Secret>,
    /// Optional activation token forwarded from the second launch's environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    activation_token: Option<String>,
}

/// Outcome of attempting to claim the single-instance channel for a profile.
pub enum Acquire {
    /// This process is the primary copy and is now listening for later launches.
    Primary(SingleInstance),
    /// Another copy is already running and accepted this launch's handoff; exit cleanly.
    HandedOff,
}

/// Active single-instance listener owned by the primary copy.
///
/// Dropping this handle (or calling [`Self::release`]) stops the listener thread, removes the
/// socket and token files, and releases the exclusive lock so a relaunch can claim immediately.
pub struct SingleInstance {
    /// Flag polled by the accept loop to stop cleanly on shutdown.
    stop: Arc<AtomicBool>,
    /// Directory containing the lock, token, and (on Unix) socket files.
    dir: PathBuf,
    /// Exclusive lock file kept open on Unix until release; dropping it frees the kernel lock.
    #[cfg(unix)]
    lock_file: Option<File>,
    /// Background listener thread joined on drop or release.
    #[cfg(unix)]
    worker: Option<std::thread::JoinHandle<()>>,
    /// Shutdown notification for the Windows named pipe listener task.
    #[cfg(target_os = "windows")]
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

impl fmt::Debug for SingleInstance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SingleInstance").field("dir", &self.dir).finish_non_exhaustive()
    }
}

impl SingleInstance {
    /// Releases the single-instance lock and removes the socket before process exit or relaunch.
    pub fn release(&mut self) {
        self.stop.store(true, Ordering::Release);
        #[cfg(unix)]
        {
            // Wake the blocking `accept` call by opening a brief loopback connection to our own socket.
            let sock = self.dir.join(SOCKET_FILE);
            let _ = std::os::unix::net::UnixStream::connect(&sock);
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
            let _ = fs::remove_file(&sock);
            let _ = fs::remove_file(self.dir.join(TOKEN_FILE));
            self.lock_file = None;
        }
        #[cfg(target_os = "windows")]
        {
            if let Some(tx) = self.shutdown_tx.take() {
                let _ = tx.send(());
            }
            let _ = fs::remove_file(self.dir.join(TOKEN_FILE));
        }
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        self.release();
    }
}

/// Computes the private IPC directory for a user profile folder.
///
/// On Linux and macOS, Unix domain socket paths are limited to roughly 104 bytes (`sun_path`), so
/// this places the socket in `$XDG_RUNTIME_DIR/rivet-<hash>` (or `$TMPDIR/rivet-<uid>-<hash>`
/// when `XDG_RUNTIME_DIR` is unset), scoped uniquely to the canonical profile directory.
/// On Windows, the token file lives directly inside `<profile_dir>\instance`.
#[must_use]
pub fn instance_folder(profile_dir: &Path) -> PathBuf {
    let hash = profile_hash(profile_dir);
    #[cfg(unix)]
    {
        if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            let base = PathBuf::from(runtime);
            if base.is_absolute() {
                return base.join(format!("rivet-{hash}"));
            }
        }
        // Fallback when `XDG_RUNTIME_DIR` is absent (for example macOS or minimal Linux sessions).
        let uid = current_uid_suffix();
        std::env::temp_dir().join(format!("rivet-{uid}-{hash}"))
    }
    #[cfg(not(unix))]
    {
        let _ = hash;
        profile_dir.join("instance")
    }
}

/// Resolves a profile-specific configuration folder from an optional `--profile` name.
///
/// Valid profile names contain only ASCII letters, digits, `-`, and `_` (1 to 48 characters).
/// Invalid names are rejected with `None`.
#[must_use]
pub fn validate_profile_name(raw: &str) -> Option<&str> {
    let valid = !raw.is_empty() && raw.len() <= 48 && raw.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    valid.then_some(raw)
}

/// Reads the optional desktop activation token from environment variables (`XDG_ACTIVATION_TOKEN`
/// or `DESKTOP_STARTUP_ID`), returning `None` if absent or malformed.
#[must_use]
pub fn env_activation_token() -> Option<String> {
    for name in ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"] {
        if let Ok(value) = std::env::var(name)
            && is_valid_activation_token(&value)
        {
            return Some(value);
        }
    }
    None
}

/// Validates an activation token: non-empty, bounded length, printable ASCII without whitespace.
#[must_use]
pub fn is_valid_activation_token(raw: &str) -> bool {
    !raw.is_empty() && raw.len() <= MAX_ACTIVATION_TOKEN_LEN && raw.bytes().all(|b| b > 0x20 && b < 0x7f)
}

/// Claims the single-instance channel inside `dir`, or hands off `launch` to the running primary.
///
/// `on_launch` runs on a background thread whenever a later copy hands off a launch to this
/// primary copy. Tests pass a temporary directory to exercise two-copy handoff and crash recovery
/// without touching the user's real home or runtime folders.
///
/// # Errors
///
/// Returns an [`io::Error`] when the private directory cannot be created safely, permissions
/// cannot be restricted to the current user, or IPC binding fails.
pub fn acquire_in(dir: &Path, launch: IncomingLaunch, on_launch: impl Fn(IncomingLaunch) + Send + Sync + 'static) -> io::Result<Acquire> {
    #[cfg(unix)]
    {
        unix::acquire_in(dir, launch, Arc::new(on_launch))
    }
    #[cfg(target_os = "windows")]
    {
        windows::acquire_in(dir, launch, Arc::new(on_launch))
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = (dir, launch, on_launch);
        Ok(Acquire::Primary(SingleInstance { stop: Arc::new(AtomicBool::new(false)), dir: dir.to_path_buf() }))
    }
}

/// Serializes `launch` and `token` into a single newline-delimited wire frame within
/// [`MAX_IPC_BYTES`].
fn encode_wire_message(launch: &IncomingLaunch, token: &str) -> io::Result<Vec<u8>> {
    let activation_token = launch.activation_token.as_deref().filter(|t| is_valid_activation_token(t)).map(str::to_owned);
    let wire = WireMessage {
        v: PROTOCOL_VERSION,
        token: token.to_owned(),
        link: launch.link.as_ref().map(DesktopLink::to_secret),
        activation_token,
    };
    // `?` converts `serde_json::Error` into `io::Error` via its `From` implementation.
    let mut bytes = serde_json::to_vec(&wire)?;
    bytes.push(b'\n');
    if bytes.len() > MAX_IPC_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "IPC message exceeds maximum size"));
    }
    Ok(bytes)
}

/// Parses and validates one wire message against `expected_token`.
///
/// Rejects oversized messages, control bytes, wrong protocol version, mismatched tokens, invalid
/// `rivet://` links, and malformed activation tokens.
fn decode_wire_message(raw: &[u8], expected_token: &str) -> Option<IncomingLaunch> {
    if raw.is_empty() || raw.len() > MAX_IPC_BYTES {
        return None;
    }
    // Strip a single trailing newline; reject any other control byte (including embedded CR/LF/NUL).
    let body = raw.strip_suffix(b"\n").unwrap_or(raw);
    if body.iter().any(|&b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let text = std::str::from_utf8(body).ok()?;
    let wire: WireMessage = serde_json::from_str(text).ok()?;
    if wire.v != PROTOCOL_VERSION {
        return None;
    }
    if !constant_time_eq(wire.token.as_bytes(), expected_token.as_bytes()) {
        return None;
    }
    let link = match wire.link {
        Some(raw_link) => Some(DesktopLink::parse(raw_link.expose())?),
        None => None,
    };
    let activation_token = match wire.activation_token {
        Some(token) => {
            if !is_valid_activation_token(&token) {
                return None;
            }
            Some(token)
        }
        None => None,
    };
    Some(IncomingLaunch { link, activation_token })
}

/// Constant-time byte slice comparison so authentication tokens do not leak via timing.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Generates a random 32-byte hex authentication token for one primary instance.
fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill(&mut bytes);
    let mut out = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Computes a short deterministic hex digest of a profile path so IPC names stay bounded.
fn profile_hash(profile_dir: &Path) -> String {
    let canonical = fs::canonicalize(profile_dir).unwrap_or_else(|_| profile_dir.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Bounds a Windows pipe request before buffering it, even if the sender omits the newline.
#[cfg(any(target_os = "windows", test))]
async fn read_pipe_line(reader: &mut (impl tokio::io::AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    // One extra byte distinguishes an oversized request from a frame exactly at the limit.
    let mut limited = BufReader::new(reader.take((MAX_IPC_BYTES + 1) as u64));
    let mut line = Vec::new();
    limited.read_until(b'\n', &mut line).await?;
    if line.len() > MAX_IPC_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "IPC message too large"));
    }
    Ok(line)
}

/// Reads up to `MAX_IPC_BYTES` from `reader` until `\n` or EOF, failing if the message exceeds the
/// cap.
fn read_bounded_line(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(256);
    let mut limited = reader.take((MAX_IPC_BYTES + 1) as u64);
    let mut byte = [0u8; 1];
    loop {
        match limited.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                buf.push(byte[0]);
                if buf.len() > MAX_IPC_BYTES {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "IPC message too large"));
                }
                if byte[0] == b'\n' {
                    break;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(buf)
}

/// Writes `token` to `<dir>/instance.token` with owner-only permissions on Unix.
fn write_token_file(dir: &Path, token: &str) -> io::Result<()> {
    let path = dir.join(TOKEN_FILE);
    let tmp = dir.join(format!("{TOKEN_FILE}.{}.tmp", std::process::id()));
    {
        #[cfg(unix)]
        let mut file = {
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new().create(true).truncate(true).write(true).mode(0o600).open(&tmp)?
        };
        #[cfg(not(unix))]
        let mut file = fs::OpenOptions::new().create(true).truncate(true).write(true).open(&tmp)?;
        file.write_all(token.as_bytes())?;
        file.sync_all()?;
    }
    fs::rename(&tmp, &path)?;
    Ok(())
}

/// Reads the per-instance authentication token from `<dir>/instance.token`.
fn read_token_file(dir: &Path) -> io::Result<String> {
    let raw = fs::read_to_string(dir.join(TOKEN_FILE))?;
    let trimmed = raw.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid instance token"));
    }
    Ok(trimmed.to_owned())
}

/// Returns a short user identifier string for fallback temp directories on Unix without `unsafe`.
#[cfg(unix)]
fn current_uid_suffix() -> String {
    use std::os::unix::fs::MetadataExt;
    // Derive the current user's numeric UID safely from our own process directory on Linux, or from
    // `USER` / `HOME` ownership on macOS, avoiding any `unsafe` libc call.
    if let Ok(meta) = fs::metadata("/proc/self") {
        return meta.uid().to_string();
    }
    if let Some(home) = std::env::var_os("HOME")
        && let Ok(meta) = fs::metadata(home)
    {
        return meta.uid().to_string();
    }
    std::env::var("USER").unwrap_or_else(|_| "user".to_owned())
}

/// Unix implementation using a `0o700` directory, `File::try_lock`, and a `0o600` Unix socket.
#[cfg(unix)]
mod unix {
    use std::fs::TryLockError;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::thread;

    use super::*;

    /// Creates `dir` with mode `0o700` and verifies it is a real directory (not a symlink) owned
    /// by this user.
    fn ensure_private_dir(dir: &Path) -> io::Result<()> {
        if let Ok(meta) = fs::symlink_metadata(dir) {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "instance path is not a private directory"));
            }
            // Enforce owner-only access so other local users cannot see or connect to the socket.
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            verify_dir_owner(&meta)?;
            return Ok(());
        }
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        let meta = fs::symlink_metadata(dir)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "instance path is not a directory"));
        }
        verify_dir_owner(&meta)?;
        Ok(())
    }

    /// Ensures the directory owner matches the current user when detectable from `/proc/self`.
    fn verify_dir_owner(meta: &fs::Metadata) -> io::Result<()> {
        if let Ok(self_meta) = fs::metadata("/proc/self")
            && meta.uid() != self_meta.uid()
        {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "instance directory is owned by another user"));
        }
        Ok(())
    }

    /// Acquires the Unix single-instance lock or hands off `launch` to the running primary.
    pub(super) fn acquire_in(
        dir: &Path,
        launch: IncomingLaunch,
        on_launch: Arc<dyn Fn(IncomingLaunch) + Send + Sync>,
    ) -> io::Result<Acquire> {
        ensure_private_dir(dir)?;
        let lock_path = dir.join(LOCK_FILE);
        let lock_file = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&lock_path)?;
        let _ = fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600));

        match lock_file.try_lock() {
            Ok(()) => become_primary(dir, lock_file, on_launch),
            Err(TryLockError::WouldBlock) => {
                // Another live process holds the lock; hand off our launch payload and wait for ACK.
                if send_to_primary(dir, &launch).is_ok() {
                    return Ok(Acquire::HandedOff);
                }
                // The previous primary may have just exited while we tried to connect; try once more to claim.
                match lock_file.try_lock() {
                    Ok(()) => become_primary(dir, lock_file, on_launch),
                    Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "running Rivet instance did not answer")),
                }
            }
            Err(TryLockError::Error(err)) => Err(err),
        }
    }

    /// Binds a fresh `0o600` Unix domain socket after removing any stale socket left by a crash.
    fn become_primary(dir: &Path, lock_file: File, on_launch: Arc<dyn Fn(IncomingLaunch) + Send + Sync>) -> io::Result<Acquire> {
        let sock_path = dir.join(SOCKET_FILE);
        // Remove any stale socket file left behind after a crash of an earlier process.
        if fs::symlink_metadata(&sock_path).is_ok() {
            fs::remove_file(&sock_path)?;
        }
        let token = generate_token();
        write_token_file(dir, &token)?;
        let listener = UnixListener::bind(&sock_path)?;
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;

        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker = thread::Builder::new().name("rivet-instance".into()).spawn(move || {
            for incoming in listener.incoming() {
                if worker_stop.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = incoming else { continue };
                let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                let handled = read_bounded_line(&mut stream).ok().and_then(|bytes| decode_wire_message(&bytes, &token));
                match handled {
                    Some(payload) => {
                        let _ = stream.write_all(ACK_OK);
                        on_launch(payload);
                    }
                    None => {
                        let _ = stream.write_all(ACK_REJECT);
                    }
                }
            }
        })?;

        Ok(Acquire::Primary(SingleInstance { stop, dir: dir.to_path_buf(), lock_file: Some(lock_file), worker: Some(worker) }))
    }

    /// Connects to the primary's Unix socket with brief retries, sends `launch`, and waits for ACK.
    fn send_to_primary(dir: &Path, launch: &IncomingLaunch) -> io::Result<()> {
        let sock_path = dir.join(SOCKET_FILE);
        for attempt in 0..CONNECT_RETRIES {
            let token = match read_token_file(dir) {
                Ok(token) => token,
                Err(_) if attempt + 1 < CONNECT_RETRIES => {
                    thread::sleep(CONNECT_RETRY_DELAY);
                    continue;
                }
                Err(err) => return Err(err),
            };
            match UnixStream::connect(&sock_path) {
                Ok(mut stream) => {
                    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                    let frame = encode_wire_message(launch, &token)?;
                    stream.write_all(&frame)?;
                    stream.flush()?;
                    let mut reply = [0u8; 8];
                    let n = stream.read(&mut reply)?;
                    if &reply[..n] == ACK_OK {
                        return Ok(());
                    }
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "primary rejected handoff"));
                }
                Err(_) if attempt + 1 < CONNECT_RETRIES => {
                    thread::sleep(CONNECT_RETRY_DELAY);
                }
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "timed out connecting to primary instance"))
    }
}

/// Windows implementation using a local named pipe scoped to user + profile and authenticated with
/// the per-profile token file.
///
/// Uses only safe `tokio::net::windows::named_pipe` APIs (no `unsafe` code). Because CI runs on
/// Linux only, live Windows behavior has not been exercised interactively.
#[cfg(target_os = "windows")]
mod windows {
    use tokio::io::AsyncWriteExt;
    use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

    use super::*;

    /// Computes the per-user, per-profile Windows named pipe path.
    fn pipe_name(dir: &Path) -> String {
        let mut hasher = Sha256::new();
        hasher.update(std::env::var("USERDOMAIN").unwrap_or_default().as_bytes());
        hasher.update(b"\\");
        hasher.update(std::env::var("USERNAME").unwrap_or_default().as_bytes());
        hasher.update(b"\0");
        hasher.update(profile_hash(dir).as_bytes());
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(24);
        for byte in &digest[..12] {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        format!(r"\\.\pipe\rivet-instance-{hex}")
    }

    /// Acquires the Windows named pipe or hands off `launch` to the running primary.
    pub(super) fn acquire_in(
        dir: &Path,
        launch: IncomingLaunch,
        on_launch: Arc<dyn Fn(IncomingLaunch) + Send + Sync>,
    ) -> io::Result<Acquire> {
        fs::create_dir_all(dir)?;
        let pipe = pipe_name(dir);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;

        // Try creating the first instance of the pipe; Windows guarantees atomicity and frees it
        // automatically if the owning process crashes.
        let first_server = {
            let _enter = rt.enter();
            ServerOptions::new().first_pipe_instance(true).reject_remote_clients(true).create(&pipe)
        };
        match first_server {
            Ok(server) => {
                let token = generate_token();
                write_token_file(dir, &token)?;
                let stop = Arc::new(AtomicBool::new(false));
                let worker_stop = Arc::clone(&stop);
                let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel();
                std::thread::Builder::new().name("rivet-instance".into()).spawn(move || {
                    rt.block_on(async move {
                        let mut current = server;
                        loop {
                            let connected = tokio::select! {
                                _ = &mut shutdown_rx => break,
                                res = current.connect() => res,
                            };
                            if worker_stop.load(Ordering::Acquire) {
                                break;
                            }
                            let next = ServerOptions::new().reject_remote_clients(true).create(&pipe);
                            if connected.is_ok() {
                                let mut stream = current;
                                if let Ok(Ok(line)) = tokio::time::timeout(IO_TIMEOUT, read_pipe_line(&mut stream)).await
                                    && let Some(payload) = decode_wire_message(&line, &token)
                                {
                                    let _ = stream.write_all(ACK_OK).await;
                                    on_launch(payload);
                                } else {
                                    let _ = stream.write_all(ACK_REJECT).await;
                                }
                            }
                            match next {
                                Ok(server) => current = server,
                                Err(_) => break,
                            }
                        }
                    });
                })?;
                Ok(Acquire::Primary(SingleInstance { stop, dir: dir.to_path_buf(), shutdown_tx: Some(shutdown_tx) }))
            }
            Err(_) => {
                // Another live instance owns the pipe; connect and hand off.
                rt.block_on(send_to_primary(dir, &pipe, &launch))?;
                Ok(Acquire::HandedOff)
            }
        }
    }

    /// Connects to the primary's Windows named pipe, sends `launch`, and waits for ACK.
    async fn send_to_primary(dir: &Path, pipe: &str, launch: &IncomingLaunch) -> io::Result<()> {
        for attempt in 0..CONNECT_RETRIES {
            let token = match read_token_file(dir) {
                Ok(token) => token,
                Err(_) if attempt + 1 < CONNECT_RETRIES => {
                    tokio::time::sleep(CONNECT_RETRY_DELAY).await;
                    continue;
                }
                Err(err) => return Err(err),
            };
            match ClientOptions::new().open(pipe) {
                Ok(mut client) => {
                    let frame = encode_wire_message(launch, &token)?;
                    tokio::time::timeout(IO_TIMEOUT, client.write_all(&frame))
                        .await
                        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "write timed out"))??;
                    let mut reply = [0u8; 8];
                    let n = tokio::time::timeout(IO_TIMEOUT, tokio::io::AsyncReadExt::read(&mut client, &mut reply))
                        .await
                        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "read timed out"))??;
                    if &reply[..n] == ACK_OK {
                        return Ok(());
                    }
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "primary rejected handoff"));
                }
                Err(_) if attempt + 1 < CONNECT_RETRIES => {
                    tokio::time::sleep(CONNECT_RETRY_DELAY).await;
                }
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "timed out connecting to primary instance"))
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for wire message validation, profile names, and single-instance handoff.

    use std::sync::mpsc;

    use rivet_core::links::RivetLink;
    use rivet_core::{ChannelId, WorkspaceId};

    use super::*;

    /// An unterminated pipe request consumes at most one byte past the limit.
    #[tokio::test]
    async fn async_pipe_read_is_bounded() {
        let bytes = vec![b'x'; MAX_IPC_BYTES * 3];
        let mut input = bytes.as_slice();
        assert!(read_pipe_line(&mut input).await.is_err());
        assert_eq!(input.len(), bytes.len() - MAX_IPC_BYTES - 1);
        let mut valid = &b"ok\n"[..];
        assert_eq!(read_pipe_line(&mut valid).await.unwrap(), b"ok\n");
    }

    /// Checks that valid wire messages round-trip and bad tokens, versions, or links are rejected.
    #[test]
    fn wire_messages_are_strictly_checked() {
        let token = generate_token();
        let link = RivetLink::Channel { workspace: WorkspaceId::new(), channel: ChannelId::new() };
        let launch = IncomingLaunch { link: Some(DesktopLink::Workspace(link)), activation_token: Some("token-123".into()) };
        let encoded = encode_wire_message(&launch, &token).unwrap();
        assert_eq!(decode_wire_message(&encoded, &token), Some(launch));

        // Wrong token is refused.
        assert_eq!(decode_wire_message(&encoded, &"0".repeat(64)), None);
        // Oversized payload is refused.
        let huge = vec![b'a'; MAX_IPC_BYTES + 1];
        assert_eq!(decode_wire_message(&huge, &token), None);
        // Embedded newline or control byte is refused.
        let ctrl = format!("{{\"v\":1,\"token\":\"{token}\",\"link\":\"rivet://bad\\n\"}}\n");
        assert_eq!(decode_wire_message(ctrl.as_bytes(), &token), None);
        // Invalid `rivet://` link is refused.
        let bad_link = format!("{{\"v\":1,\"token\":\"{token}\",\"link\":\"https://evil.example\"}}\n");
        assert_eq!(decode_wire_message(bad_link.as_bytes(), &token), None);
        // Unknown protocol version is refused.
        let bad_ver = format!("{{\"v\":2,\"token\":\"{token}\"}}\n");
        assert_eq!(decode_wire_message(bad_ver.as_bytes(), &token), None);
    }

    /// Checks handoff between two copies, stale socket recovery, and profile isolation in temp dirs.
    #[cfg(unix)]
    #[test]
    fn two_copies_hand_off_and_recover_from_stale_socket() {
        let dir = tempfile::tempdir().unwrap();
        let instance_dir = dir.path().join("profile-a");
        let (tx, rx) = mpsc::channel();

        let primary = match acquire_in(&instance_dir, IncomingLaunch { link: None, activation_token: None }, move |incoming| {
            let _ = tx.send(incoming);
        })
        .unwrap()
        {
            Acquire::Primary(handle) => handle,
            Acquire::HandedOff => panic!("first copy must become primary"),
        };

        // Second copy hands off a link and exits without becoming primary.
        let link = RivetLink::Workspace { workspace: WorkspaceId::new() };
        let second = acquire_in(
            &instance_dir,
            IncomingLaunch { link: Some(DesktopLink::Workspace(link)), activation_token: Some("xdg-tok".into()) },
            |_| {},
        )
        .unwrap();
        assert!(matches!(second, Acquire::HandedOff));

        let received = rx.recv_timeout(Duration::from_secs(2)).expect("primary received handoff");
        assert_eq!(received.link, Some(DesktopLink::Workspace(link)));
        assert_eq!(received.activation_token.as_deref(), Some("xdg-tok"));

        // Separate profile folder claims its own primary independently.
        let other_dir = dir.path().join("profile-b");
        let other = acquire_in(&other_dir, IncomingLaunch { link: None, activation_token: None }, |_| {}).unwrap();
        assert!(matches!(other, Acquire::Primary(_)));

        // Drop primary and leave a stale socket file behind to simulate a crash.
        drop(primary);
        let stale_sock = instance_dir.join(SOCKET_FILE);
        fs::write(&stale_sock, b"stale").unwrap();
        let recovered = acquire_in(&instance_dir, IncomingLaunch { link: None, activation_token: None }, |_| {}).unwrap();
        assert!(matches!(recovered, Acquire::Primary(_)));
    }
}
