//! Read-only observation of the running system, behind a trait so the stage
//! logic is testable without a live daemon.
use std::path::PathBuf;

pub trait Probe {
    /// Whether the flazsh daemon accepts connections on its socket.
    fn daemon_reachable(&self) -> bool;
}

pub struct SystemProbe;

impl Probe for SystemProbe {
    fn daemon_reachable(&self) -> bool {
        let tmpdir = std::env::var_os("TMPDIR").unwrap_or_else(|| "/tmp".into());
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        let socket = PathBuf::from(tmpdir).join(format!("flazsh-{uid}.sock"));
        std::os::unix::net::UnixStream::connect(socket).is_ok()
    }
}
