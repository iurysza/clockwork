# Scheduler and job lifecycle

For user-facing behavior, see [Schedules and run results](../docs/scheduling.md).

## Waking

- `dispatcher::next_wake` returns the earliest time a dispatch pass can move any job forward. It covers due times, retries, expiry and claim recovery. The rules per job are in `policy::next_job_wake`.
- The daemon (`src/commands/daemon.rs`) sleeps until that time, up to its idle limit. It rereads the clock every 10 seconds because poll timers stop while the machine sleeps.
- `engine::wake::notify` wakes the daemon through a Unix datagram socket. Call it after a durable write and outside all locks. It is best effort, so correctness must not depend on it.

A new reason to dispatch a job must be added to both `plan_dispatch` and `next_job_wake`. If only the first has it, the job starts late. If only the second has it, the daemon wakes for work it cannot do.

## Lifecycle

`LifecyclePolicy` in `src/model/job.rs` is stored in both the source and the runtime job. It is left out of the JSON when it is the default, so revisions of existing jobs do not change.

- `policy::plan_dispatch` ends expired jobs and skips stale occurrences.
- `runtime` completion records a run, then ends the job if its policy says so, in one state update.
- Deleting an ended job removes the runtime job first and its source second, under the state lock. A crash between them leaves a `draft`. A source edited in the meantime is also kept as a `draft`.

## Deferred runs

`Job.deferred` keeps the original due time and the next retry time. The due time never moves, so staleness and `CLOCKWORK_SCHEDULED_FOR` stay the same across retries.

Jobs with `lifecycle_exit_codes` do not record `skipped_overlap`. The running attempt may still defer, and consuming the next occurrence then would lose it.
