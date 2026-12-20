//! Identify the local process from the socket. The client cannot supply a path.

use std::sync::Arc;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

use super::{
    Dispatch, Wait,
    policy::{Agent, plain},
};

/// Look up the program that started the bridge, or the direct socket client itself.
pub(super) fn program(pid: u32) -> Option<String> {
    let mut system = System::new().ok()?;
    let pid = Pid::from_u32(pid);
    let refresh = ProcessRefreshKind::nothing().with_exe(UpdateKind::Always);
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, refresh);
    let process = system.process(pid)?;
    let path = process.exe()?;
    let path = if path == std::env::current_exe().ok()? {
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
