//! Wake hook for a running scheduler daemon.
//!
//! The daemon binds a private Unix datagram socket in the Clockwork home. Any
//! process that changes job state sends one byte to it. Datagrams queue in the
//! kernel, so a wake sent while the daemon is busy is still there when it next
//! waits. Platforms without Unix sockets fall back to the daemon's polling cap.

/// Tell a running daemon that job state changed.
///
/// Best-effort: never blocks, never fails, and does nothing when no daemon is
/// listening. Call it after the change is durable.
pub fn notify() {
    #[cfg(unix)]
    if let Ok(path) = unix::socket_path() {
        unix::notify_at(&path);
    }
}

#[cfg(unix)]
pub use unix::{Listener, Wake};

#[cfg(unix)]
mod unix {
    use std::fs;
    use std::io;
    use std::os::fd::{AsRawFd, BorrowedFd};
    use std::os::unix::net::UnixDatagram;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use anyhow::{Context, Result};

    use crate::store::paths;

    const SOCKET_FILE: &str = "daemon.sock";

    /// Upper bound on datagrams read in one drain, so a flood of senders
    /// cannot keep the daemon from doing its work.
    const MAX_DRAIN: usize = 4096;

    pub(super) fn socket_path() -> Result<PathBuf> {
        Ok(paths::clockwork_home()?.join(SOCKET_FILE))
    }

    pub(super) fn notify_at(path: &Path) {
        // Every failure is safe to ignore. A missing or refused socket means no
        // daemon is listening, and a full queue means a wake is already pending.
        let Ok(socket) = UnixDatagram::unbound() else {
            return;
        };
        if socket.set_nonblocking(true).is_ok() {
            let _ = socket.send_to(&[1], path);
        }
    }

    /// Why [`Listener::wait`] returned.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Wake {
        Notified,
        Stopped,
        TimedOut,
    }

    /// The daemon's end of the wake socket. Removes the socket file on drop.
    pub struct Listener {
        socket: UnixDatagram,
        path: PathBuf,
    }

    impl Listener {
        /// Bind the wake socket, replacing one left by a crashed daemon.
        /// The caller must hold the daemon lock.
        pub fn bind() -> Result<Self> {
            Self::bind_at(socket_path()?)
        }

        pub(super) fn bind_at(path: PathBuf) -> Result<Self> {
            match fs::remove_file(&path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    return Err(error).with_context(|| {
                        format!("failed to remove stale wake socket: {}", path.display())
                    });
                }
                _ => {}
            }
            let socket = UnixDatagram::bind(&path)
                .with_context(|| format!("failed to bind wake socket: {}", path.display()))?;
            let listener = Self { socket, path };
            paths::set_file_permissions(&listener.path)?;
            listener
                .socket
                .set_nonblocking(true)
                .context("failed to configure wake socket")?;
            Ok(listener)
        }

        /// Discard queued wakes. Call this before reading job state: a change
        /// made after the drain queues a new wake, so it cannot be missed.
        pub fn drain(&self) {
            let mut buffer = [0u8; 1];
            for _ in 0..MAX_DRAIN {
                if self.socket.recv(&mut buffer).is_err() {
                    break;
                }
            }
        }

        /// Wait for a wake, a stop request, or the timeout.
        pub fn wait(
            listener: Option<&Self>,
            stop: BorrowedFd<'_>,
            timeout: Duration,
        ) -> io::Result<Wake> {
            // poll ignores entries with a negative descriptor.
            let socket_fd = listener.map_or(-1, |listener| listener.socket.as_raw_fd());
            let mut fds = [stop.as_raw_fd(), socket_fd].map(|fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
            // Round up so a sub-millisecond remainder does not become a busy loop.
            let millis = timeout.as_nanos().div_ceil(1_000_000);
            let millis = libc::c_int::try_from(millis).unwrap_or(libc::c_int::MAX);

            // SAFETY: `fds` is a valid array of two initialized entries for the call.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, millis) };
            if ready < 0 {
                let error = io::Error::last_os_error();
                // The caller rechecks the clock and waits again.
                return if error.kind() == io::ErrorKind::Interrupted {
                    Ok(Wake::TimedOut)
                } else {
                    Err(error)
                };
            }
            Ok(if fds[0].revents != 0 {
                Wake::Stopped
            } else if fds[1].revents != 0 {
                Wake::Notified
            } else {
                Wake::TimedOut
            })
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::Write as _;
    use std::os::fd::AsFd;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use super::unix::{Listener, Wake, notify_at};

    const SHORT: Duration = Duration::from_millis(20);
    const LONG: Duration = Duration::from_secs(5);

    fn wait(listener: &Listener, stop: &UnixStream, timeout: Duration) -> Wake {
        Listener::wait(Some(listener), stop.as_fd(), timeout).unwrap()
    }

    #[test]
    fn a_wake_sent_before_the_wait_is_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        let listener = Listener::bind_at(path.clone()).unwrap();
        let (stop, _stop_writer) = UnixStream::pair().unwrap();

        listener.drain();
        notify_at(&path);
        assert_eq!(wait(&listener, &stop, LONG), Wake::Notified);

        listener.drain();
        assert_eq!(wait(&listener, &stop, SHORT), Wake::TimedOut);
    }

    #[test]
    fn notifying_never_blocks_without_a_reader() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        notify_at(&path);

        let listener = Listener::bind_at(path.clone()).unwrap();
        // Far more than the socket queue holds.
        for _ in 0..10_000 {
            notify_at(&path);
        }
        let (stop, _stop_writer) = UnixStream::pair().unwrap();
        assert_eq!(wait(&listener, &stop, LONG), Wake::Notified);
    }

    #[test]
    fn binding_replaces_a_stale_socket_and_keeps_it_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        // A crash leaves the file behind without running Drop.
        drop(std::os::unix::net::UnixDatagram::bind(&path).unwrap());
        assert!(path.exists());

        let listener = Listener::bind_at(path.clone()).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        drop(listener);
        assert!(!path.exists());
    }

    #[test]
    fn a_stop_request_wins_over_a_wake() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        let listener = Listener::bind_at(path.clone()).unwrap();
        let (stop, mut stop_writer) = UnixStream::pair().unwrap();

        notify_at(&path);
        stop_writer.write_all(&[1]).unwrap();
        assert_eq!(wait(&listener, &stop, LONG), Wake::Stopped);
    }
}
