use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};

use crate::engine::dispatcher;
use crate::engine::lock::FileLock;
use crate::store::paths;

/// Longest time between dispatch passes when nothing is due and no wake arrives.
/// This bounds how long an out-of-band state change can go unnoticed.
const DEFAULT_MAX_SLEEP: Duration = Duration::from_secs(60);

/// How often a sleeping daemon rereads the wall clock. Poll timers stop while
/// the machine sleeps, so this bounds how late a job starts after it resumes.
/// It is also the polling interval when the wake socket is unavailable.
const CLOCK_CHECK: Duration = Duration::from_secs(10);

/// Smallest gap between passes. A burst of wakes becomes one pass.
const MIN_PASS_GAP: Duration = Duration::from_millis(250);

/// How long to wait for a previous daemon to finish shutting down.
const HANDOVER_WAIT: Duration = Duration::from_secs(2);

pub fn execute(interval: Option<u64>) -> Result<()> {
    paths::ensure_dirs()?;

    if interval == Some(0) {
        bail!("Error: Interval must be greater than zero.");
    }
    let max_sleep = interval.map_or(DEFAULT_MAX_SLEEP, Duration::from_secs);

    let _owner = claim_ownership()?;
    let pid_path = pid_path()?;
    let our_pid = std::process::id();
    std::fs::write(&pid_path, our_pid.to_string()).context("failed to write daemon PID file")?;

    let waiter = platform::Waiter::new()?;
    eprintln!(
        "clockwork daemon started (pid {our_pid}, idle check every {}s). Press Ctrl-C to stop.",
        max_sleep.as_secs()
    );
    run(&waiter, max_sleep);
    eprintln!("clockwork daemon stopped.");

    std::fs::remove_file(&pid_path).ok();
    Ok(())
}

fn run(waiter: &platform::Waiter, max_sleep: Duration) {
    let max_sleep = if waiter.can_be_woken() {
        max_sleep
    } else {
        max_sleep.min(CLOCK_CHECK)
    };
    let mut overdue_passes = 0;

    while !waiter.stopped() {
        // Drain before reading state. A change made from here on queues a new
        // wake, which ends the wait below at once.
        waiter.drain();
        if let Err(e) = dispatcher::dispatch(Utc::now()) {
            eprintln!("dispatch error: {e:#}");
        }
        waiter.reap_children();

        let next = dispatcher::next_wake(Utc::now()).unwrap_or_else(|e| {
            eprintln!("could not find the next due job: {e:#}");
            // Retry like an overdue job instead of trusting an unknown schedule.
            Some(DateTime::<Utc>::MIN_UTC)
        });
        let now = Utc::now();
        overdue_passes = match next {
            Some(due) if due <= now => overdue_passes + 1,
            _ => 0,
        };
        let sleep = sleep_for(next, now, overdue_passes, max_sleep);

        std::thread::sleep(MIN_PASS_GAP);
        sleep_until(waiter, now, sleep);
    }
}

/// How long to sleep after a pass. Work that is still due after the pass that
/// should have started it is retried with backoff, never in a tight loop.
fn sleep_for(
    next: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    overdue_passes: u32,
    max_sleep: Duration,
) -> Duration {
    let Some(due) = next else {
        return max_sleep;
    };
    match (due - now).to_std() {
        Ok(wait) if !wait.is_zero() => wait.min(max_sleep),
        _ => {
            let exponent = overdue_passes.saturating_sub(1).min(8);
            Duration::from_secs(1 << exponent)
                .min(CLOCK_CHECK)
                .min(max_sleep)
        }
    }
}

/// Sleep until `start + duration` on the wall clock, a wake, or a stop request.
/// The monotonic limit keeps a clock set backwards from extending the sleep.
fn sleep_until(waiter: &platform::Waiter, start: DateTime<Utc>, duration: Duration) {
    let started = Instant::now();
    loop {
        let on_wall_clock = (Utc::now() - start).to_std().unwrap_or_default();
        let elapsed = on_wall_clock.max(started.elapsed());
        let Some(remaining) = duration.checked_sub(elapsed).filter(|left| !left.is_zero()) else {
            return;
        };
        if waiter.wait(remaining.min(CLOCK_CHECK)) {
            return;
        }
        waiter.reap_children();
    }
}

fn pid_path() -> Result<PathBuf> {
    Ok(paths::clockwork_home()?.join("daemon.pid"))
}

fn try_daemon_lock() -> Result<Option<FileLock>> {
    FileLock::acquire_non_blocking_path(&paths::locks_dir()?.join("daemon.lock"))
}

/// Become the only daemon for this Clockwork home. The OS drops the lock when
/// the process dies, so a crash or reboot never blocks the next start.
fn claim_ownership() -> Result<FileLock> {
    let started = Instant::now();
    loop {
        let lock = try_daemon_lock()?;
        let recorded = recorded_daemon()?;
        match (lock, recorded) {
            (Some(lock), None) => return Ok(lock),
            (_, recorded) if started.elapsed() >= HANDOVER_WAIT => {
                let pid = recorded.map_or_else(|| "unknown".to_string(), |pid| pid.to_string());
                bail!(
                    "Error: Another clockwork daemon is already running (pid {pid}).\n\
                     Stop it before starting a new one."
                );
            }
            _ => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// The PID of the daemon serving this Clockwork home, if it is still running.
///
/// Reads the PID file instead of probing the lock, which also finds daemons
/// from releases that predate the lock.
pub(crate) fn recorded_daemon() -> Result<Option<u32>> {
    let Ok(contents) = std::fs::read_to_string(pid_path()?) else {
        return Ok(None);
    };
    let Ok(pid) = contents.trim().parse::<u32>() else {
        return Ok(None);
    };
    Ok((pid != std::process::id() && is_daemon_process(pid)).then_some(pid))
}

/// PIDs are reused after a crash or reboot, so check what the process is.
fn is_daemon_process(pid: u32) -> bool {
    Command::new("ps")
        .args(["-ww", "-o", "args=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains("clockwork daemon"))
}

#[cfg(unix)]
mod platform {
    use std::io;
    use std::os::fd::{AsFd, IntoRawFd};
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use std::time::Duration;

    use anyhow::{Context, Result};

    use crate::engine::wake::{Listener, Wake};

    static STOPPED: AtomicBool = AtomicBool::new(false);
    static STOP_FD: AtomicI32 = AtomicI32::new(-1);

    /// Runs inside a signal handler, so it only uses async-signal-safe calls.
    fn request_stop() {
        STOPPED.store(true, Ordering::SeqCst);
        let fd = STOP_FD.load(Ordering::SeqCst);
        // SAFETY: the descriptor is never closed, and the buffer is one valid byte.
        unsafe {
            libc::write(fd, [1u8].as_ptr().cast(), 1);
        }
    }

    extern "C" fn on_sigterm(_signal: libc::c_int) {
        request_stop();
    }

    pub struct Waiter {
        listener: Option<Listener>,
        stop: UnixStream,
    }

    impl Waiter {
        pub fn new() -> Result<Self> {
            let (stop, stop_writer) =
                UnixStream::pair().context("failed to create the daemon stop channel")?;
            stop_writer
                .set_nonblocking(true)
                .context("failed to configure the daemon stop channel")?;
            STOP_FD.store(stop_writer.into_raw_fd(), Ordering::SeqCst);

            let handler: extern "C" fn(libc::c_int) = on_sigterm;
            // SAFETY: the handler only performs async-signal-safe operations.
            unsafe {
                libc::signal(libc::SIGTERM, handler as libc::sighandler_t);
            }
            ctrlc::set_handler(request_stop).context("failed to set Ctrl-C handler")?;

            let listener = Listener::bind()
                .inspect_err(|e| eprintln!("wake socket unavailable, polling instead: {e:#}"))
                .ok();
            Ok(Self { listener, stop })
        }

        pub fn can_be_woken(&self) -> bool {
            self.listener.is_some()
        }

        #[allow(clippy::unused_self)]
        pub fn stopped(&self) -> bool {
            STOPPED.load(Ordering::SeqCst)
        }

        pub fn drain(&self) {
            if let Some(listener) = &self.listener {
                listener.drain();
            }
        }

        /// Wait up to `timeout`. Returns true on a wake or a stop request.
        pub fn wait(&self, timeout: Duration) -> bool {
            match Listener::wait(self.listener.as_ref(), self.stop.as_fd(), timeout) {
                Ok(wake) => wake != Wake::TimedOut,
                Err(error) => {
                    eprintln!("daemon wait error: {error}");
                    std::thread::sleep(timeout);
                    false
                }
            }
        }

        /// Collect finished executors. The dispatcher starts them without
        /// waiting, so a long-lived daemon would otherwise gather zombies.
        /// Only call this between passes, when no child is being waited on.
        #[allow(clippy::unused_self)]
        pub fn reap_children(&self) {
            loop {
                // SAFETY: a null status pointer is allowed; WNOHANG never blocks.
                let pid = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
                let interrupted =
                    pid < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted;
                if pid <= 0 && !interrupted {
                    return;
                }
            }
        }
    }
}

/// Platforms without Unix sockets poll, as every platform did before.
#[cfg(not(unix))]
#[allow(clippy::unused_self)]
mod platform {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use anyhow::{Context, Result};

    pub struct Waiter {
        stopped: Arc<AtomicBool>,
    }

    impl Waiter {
        pub fn new() -> Result<Self> {
            let stopped = Arc::new(AtomicBool::new(false));
            let flag = stopped.clone();
            ctrlc::set_handler(move || flag.store(true, Ordering::SeqCst))
                .context("failed to set Ctrl-C handler")?;
            Ok(Self { stopped })
        }

        pub fn can_be_woken(&self) -> bool {
            false
        }

        pub fn stopped(&self) -> bool {
            self.stopped.load(Ordering::SeqCst)
        }

        pub fn drain(&self) {}

        pub fn wait(&self, timeout: Duration) -> bool {
            std::thread::sleep(timeout.min(Duration::from_millis(500)));
            self.stopped()
        }

        pub fn reap_children(&self) {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX: Duration = Duration::from_secs(60);

    fn after(now: DateTime<Utc>, millis: i64) -> DateTime<Utc> {
        now + chrono::Duration::milliseconds(millis)
    }

    #[test]
    fn sleeps_exactly_until_the_next_due_job() {
        let now = Utc::now();
        assert_eq!(
            sleep_for(Some(after(now, 1500)), now, 0, MAX),
            Duration::from_millis(1500)
        );
    }

    #[test]
    fn caps_the_sleep_when_nothing_is_due_soon() {
        let now = Utc::now();
        assert_eq!(sleep_for(None, now, 0, MAX), MAX);
        assert_eq!(sleep_for(Some(after(now, 86_400_000)), now, 0, MAX), MAX);
    }

    #[test]
    fn overdue_work_backs_off_instead_of_spinning() {
        let now = Utc::now();
        let waits: Vec<u64> = (1..=6)
            .map(|passes| sleep_for(Some(after(now, -1)), now, passes, MAX).as_secs())
            .collect();
        assert_eq!(waits, [1, 2, 4, 8, 10, 10]);
        assert_eq!(sleep_for(Some(now), now, 1, MAX), Duration::from_secs(1));
        assert_eq!(
            sleep_for(Some(DateTime::<Utc>::MIN_UTC), now, u32::MAX, MAX),
            CLOCK_CHECK
        );
    }

    #[test]
    fn an_unrelated_process_is_not_a_daemon() {
        assert!(!is_daemon_process(std::process::id()));
    }
}
