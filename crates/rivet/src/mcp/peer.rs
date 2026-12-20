//! Identify the local process from the socket. The client cannot supply a path.

use std::path::Path;
use std::sync::Arc;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

use super::{
    Dispatch, Wait,
    policy::{Agent, plain},
};

/// Whether the program at `path` is the bridge of this app, whose own program is at `own`.
///
/// An AppImage mounts its files in a new folder at each start, such as `/tmp/.mount_RivetAbC123`. So the
/// bridge and the window can be the same program at two paths. `mount` is the folder of the window.
///
/// A program that imitates the path gains nothing. It could also start the real bridge.
fn is_bridge(path: &Path, own: &Path, mount: Option<&Path>) -> bool {
    path == own || mount.is_some_and(|mount| same_in_other_mount(path, own, mount).unwrap_or(false))
}

/// Compares two paths below their mount folders. `None` means that one of them is outside.
fn same_in_other_mount(path: &Path, own: &Path, mount: &Path) -> Option<bool> {
    let inside = own.strip_prefix(mount).ok()?;
    let other = path.ancestors().nth(inside.components().count())?;
    let name = other.file_name()?.to_str()?;
    Some(path.strip_prefix(other).ok()? == inside && other.parent() == mount.parent() && name.starts_with(".mount_"))
}

/// Look up the program that started the bridge, or the direct socket client itself.
pub(super) fn program(pid: u32) -> Option<String> {
    let mut system = System::new().ok()?;
    let pid = Pid::from_u32(pid);
    let refresh = ProcessRefreshKind::nothing().with_exe(UpdateKind::Always);
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, refresh);
    let process = system.process(pid)?;
    let path = process.exe()?;
    // The AppImage runtime sets both variables. `APPDIR` alone can come from somewhere else.
    let mount = std::env::var_os("APPIMAGE").and_then(|_| std::env::var_os("APPDIR"));
    let path = if is_bridge(path, &std::env::current_exe().ok()?, mount.as_deref().map(Path::new)) {
        let parent = process.parent()?;
        system.refresh_processes_specifics(ProcessesToUpdate::Some(&[parent]), true, refresh);
        system.process(parent)?.exe()?
    } else {
        path
    };
    let name = path.to_str()?;
    (path.is_absolute() && plain(name, 512)).then(|| name.to_owned())
}

/// The socket owns the strong reference. A queued request cannot extend its lifetime.
#[derive(Clone)]
pub(super) struct Peer {
    /// Remember decisions for this exact label and executable.
    pub agent: Agent,
    /// A weak reference distinguishes two connections from the same program.
    pub stream: std::sync::Weak<Wait>,
}

impl Dispatch {
    /// Bind the first label to this socket. Reject long or ambiguous names.
    pub(super) fn peer(&self, name: &str) -> Option<Peer> {
        if !plain(name, 80) {
            return None;
        }
        Some(Peer { agent: Agent { name: name.to_owned(), program: self.program.clone() }, stream: Arc::downgrade(&self.stream) })
    }
}

#[cfg(test)]
mod tests {
    //! A wrong match would give one program the permissions of another.
    use super::*;

    /// Only the same file in another mount of the image is the bridge.
    #[test]
    fn finds_the_bridge_of_an_appimage() {
        let mount = Path::new("/tmp/.mount_RivetAAAAAA");
        let own = mount.join("usr/bin/rivet");
        for (path, expected) in [
            ("/tmp/.mount_RivetAAAAAA/usr/bin/rivet", true),
            ("/tmp/.mount_RivetBBBBBB/usr/bin/rivet", true),
            ("/tmp/.mount_RivetBBBBBB/usr/bin/other", false),
            ("/tmp/.mount_RivetBBBBBB/x/usr/bin/rivet", false),
            ("/tmp/elsewhere/usr/bin/rivet", false),
            ("/home/.mount_RivetBBBBBB/usr/bin/rivet", false),
            ("/usr/bin/rivet", false),
            ("/rivet", false),
        ] {
            assert_eq!(is_bridge(Path::new(path), &own, Some(mount)), expected, "{path}");
        }
        assert!(!is_bridge(Path::new("/tmp/.mount_RivetBBBBBB/usr/bin/rivet"), &own, None));
    }
}
