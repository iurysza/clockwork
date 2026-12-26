//! Wake hook for a running scheduler daemon.

/// Tell a running daemon that job state changed.
///
/// Best-effort: never blocks, never fails, and does nothing when no daemon is
/// listening. Call it after the change is durable and all locks are released.
pub fn notify() {}
