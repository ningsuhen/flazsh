//! Read-only observation of the running system, behind a trait so the stage
//! logic is testable without a live daemon.
use std::{ffi::OsString, path::PathBuf};

pub trait Probe {
    /// Whether the flazsh daemon accepts connections on its socket.
    fn daemon_reachable(&self) -> bool;
}

pub struct SystemProbe;

/// The daemon socket, by the rule the daemon, `flazsh-ctl` and the module follow
/// (`flazsh::transport::socket_path`): `$FLAZSH_SOCKET` when set and non-empty,
/// else `$TMPDIR/flazsh-$UID.sock`.
fn socket_path(socket: Option<OsString>, tmpdir: Option<OsString>, uid: u32) -> PathBuf {
    match socket.filter(|value| !value.is_empty()) {
        Some(path) => path.into(),
        None => PathBuf::from(tmpdir.unwrap_or_else(|| "/tmp".into()))
            .join(format!("flazsh-{uid}.sock")),
    }
}

impl Probe for SystemProbe {
    fn daemon_reachable(&self) -> bool {
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        let socket = socket_path(
            std::env::var_os("FLAZSH_SOCKET"),
            std::env::var_os("TMPDIR"),
            uid,
        );
        std::os::unix::net::UnixStream::connect(socket).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::{UnixListener, UnixStream};

    #[test]
    fn socket_override_is_followed_and_the_default_kept() {
        let directory = std::env::temp_dir().join(format!("fz-retire-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let moved = directory.join("moved.sock");
        let _listener = UnixListener::bind(&moved).unwrap();
        // A daemon on FLAZSH_SOCKET is the one probed, wherever TMPDIR points.
        let path = socket_path(Some(moved.clone().into()), Some("/nonexistent".into()), 501);
        assert_eq!(path, moved);
        assert!(UnixStream::connect(&path).is_ok());
        // Unset or empty: the default path, where nothing listens here.
        for unset in [None, Some(OsString::new())] {
            let path = socket_path(unset, Some(directory.clone().into()), 501);
            assert_eq!(path, directory.join("flazsh-501.sock"));
            assert!(UnixStream::connect(&path).is_err());
        }
        assert_eq!(
            socket_path(None, None, 7),
            PathBuf::from("/tmp/flazsh-7.sock")
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
