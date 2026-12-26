use chrono::{DateTime, Duration, Utc};

use crate::model::action::Action;
use crate::model::invocation::{Invocation, RunAttempt};
use crate::model::job::{DeferredRun, Job, JobStatus, ScheduledClaim};
use crate::model::run_record::{LastRun, RunRecord, RunStatus};
use crate::schedule::occurrence::{OccurrenceError, due_after, latest_due, next_after};

/// Exit code of a command that ends its job. Requires `lifecycle_exit_codes`.
const EXIT_RETIRE: i32 = 42;
/// Exit code of a command that asks for a retry. Requires `lifecycle_exit_codes`.
const EXIT_DEFER: i32 = 75;
/// Wait between retries of a deferred occurrence.
const DEFER_RETRY_SECONDS: i64 = 20;
/// Retry limit for an occurrence of a job without `stale_after_seconds`.
const DEFER_LIMIT_SECONDS: u64 = 24 * 60 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionAvailability {
    Available,
    Busy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoreReason {
    InactiveJob,
    StaleOrDuplicateClaim,
    ClaimedLockBusy,
}

#[derive(Debug, Clone)]
pub enum RunDecision {
    Start(RunAttempt),
    Ignore(IgnoreReason),
}

pub fn decide_run(
    job: &Job,
    invocation: &Invocation,
    availability: ExecutionAvailability,
    _observed_at: DateTime<Utc>,
) -> RunDecision {
    if job.status != JobStatus::Active {
        return RunDecision::Ignore(IgnoreReason::InactiveJob);
    }

    let claim_matches = job.in_flight.as_ref().is_some_and(|claim| {
        claim.run_id == invocation.run_id
            && claim.scheduled_for == invocation.recorded_for()
            && claim.trigger == invocation.source.trigger()
    });
    if !claim_matches {
        return RunDecision::Ignore(IgnoreReason::StaleOrDuplicateClaim);
    }

    if availability == ExecutionAvailability::Busy {
        return RunDecision::Ignore(IgnoreReason::ClaimedLockBusy);
    }

    RunDecision::Start(RunAttempt::from(invocation))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimedExecution {
    NotRunning,
    Running,
}

#[derive(Debug, Clone)]
pub enum DispatchEffect {
    Launch(Invocation),
    RecordSkippedOverlap { scheduled_for: DateTime<Utc> },
    RecordSkippedStale { scheduled_for: DateTime<Utc> },
}

#[derive(Debug, Clone)]
pub struct DispatchPlan {
    pub job: Job,
    pub changed: bool,
    /// The job ended and its policy asks for deletion.
    pub delete: bool,
    pub effects: Vec<DispatchEffect>,
}

/// Whether the job reached its expiry time or run limit.
fn has_ended(job: &Job, now: DateTime<Utc>) -> bool {
    job.lifecycle.expires_at.is_some_and(|at| at <= now) || runs_exhausted(job)
}

pub fn runs_exhausted(job: &Job) -> bool {
    job.lifecycle
        .max_runs
        .is_some_and(|max| job.run_count >= max)
}

/// Stop future runs of a job that ended. Returns true if it must be deleted.
fn retire(job: &mut Job, now: DateTime<Utc>) -> bool {
    if job.status == JobStatus::Active {
        job.status = JobStatus::Paused;
    }
    job.deferred = None;
    job.updated_at = now;
    job.lifecycle.delete_after_run
}

/// Apply the lifecycle policy to a job whose run was just recorded.
/// Returns true if the job must be deleted.
pub fn finish_lifecycle(job: &mut Job, status: RunStatus, now: DateTime<Utc>) -> bool {
    let ended = match status {
        RunStatus::Deferred => false,
        RunStatus::Retired => true,
        _ => runs_exhausted(job) || (job.is_one_shot() && job.lifecycle.delete_after_run),
    };
    ended && retire(job, now)
}

/// Keep an occurrence for a later retry. Its due time stays the original one.
pub fn defer(scheduled_for: DateTime<Utc>, now: DateTime<Utc>) -> DeferredRun {
    DeferredRun {
        scheduled_for,
        retry_at: now + Duration::seconds(DEFER_RETRY_SECONDS),
    }
}

fn is_older_than(scheduled_for: DateTime<Utc>, now: DateTime<Utc>, limit: Option<u64>) -> bool {
    let age = u64::try_from((now - scheduled_for).num_seconds()).unwrap_or(0);
    limit.is_some_and(|limit| age > limit)
}

fn unchanged(job: &Job) -> DispatchPlan {
    DispatchPlan {
        job: job.clone(),
        changed: false,
        delete: false,
        effects: Vec::new(),
    }
}

/// Record a stale occurrence without launching it. A one-time job ends here.
fn skip_stale(job: &Job, scheduled_for: DateTime<Utc>, now: DateTime<Utc>) -> DispatchPlan {
    let mut planned = job.clone();
    planned.last_scheduled_at = Some(scheduled_for);
    planned.deferred = None;
    planned.updated_at = now;
    let mut delete = false;
    if job.is_one_shot() {
        planned.status = JobStatus::Completed;
        planned.completed_at = Some(now);
        delete = retire(&mut planned, now);
    }
    DispatchPlan {
        job: planned,
        changed: true,
        delete,
        effects: vec![DispatchEffect::RecordSkippedStale { scheduled_for }],
    }
}

pub fn plan_dispatch(
    job: &Job,
    now: DateTime<Utc>,
    claimed_execution: ClaimedExecution,
    proposed_run_id: String,
) -> Result<DispatchPlan, OccurrenceError> {
    let mut planned = job.clone();
    let mut changed = false;
    let mut effects = Vec::new();

    if job.status != JobStatus::Active {
        return Ok(unchanged(job));
    }

    if let Some(claim) = &job.in_flight {
        // A running attempt may still ask for a retry. Leave later occurrences
        // due so that the newest one runs next instead of being skipped.
        if claimed_execution == ClaimedExecution::NotRunning || job.lifecycle.lifecycle_exit_codes {
            return Ok(unchanged(job));
        }

        let anchor = job
            .last_scheduled_at
            .unwrap_or(job.created_at)
            .max(claim.scheduled_for);
        for scheduled_for in due_after(&job.schedule, anchor, now)? {
            if planned.skip_remaining > 0 {
                planned.skip_remaining -= 1;
            } else {
                effects.push(DispatchEffect::RecordSkippedOverlap { scheduled_for });
            }
            planned.last_scheduled_at = Some(scheduled_for);
            planned.updated_at = now;
            changed = true;
        }

        return Ok(DispatchPlan {
            job: planned,
            changed,
            delete: false,
            effects,
        });
    }

    if has_ended(job, now) {
        let delete = retire(&mut planned, now);
        return Ok(DispatchPlan {
            job: planned,
            changed: true,
            delete,
            effects,
        });
    }

    let due = if job.is_one_shot() && job.last_scheduled_at.is_some() {
        None
    } else {
        let anchor = job.last_scheduled_at.unwrap_or(job.created_at);
        latest_due(&job.schedule, anchor, now)?
    };
    // A newer occurrence always replaces an older one that is still deferred.
    let stale_after = job.lifecycle.stale_after_seconds;
    let (scheduled_for, stale_after) = match (due, &job.deferred) {
        (Some(due), _) => (due, stale_after),
        (None, Some(deferred)) if deferred.retry_at <= now => (
            deferred.scheduled_for,
            stale_after.or(Some(DEFER_LIMIT_SECONDS)),
        ),
        (None, _) => {
            return Ok(unchanged(job));
        }
    };

    if is_older_than(scheduled_for, now, stale_after) {
        return Ok(skip_stale(job, scheduled_for, now));
    }

    if planned.skip_remaining > 0 {
        planned.skip_remaining -= 1;
        planned.last_scheduled_at = Some(scheduled_for);
        planned.updated_at = now;
        changed = true;
    } else {
        planned.in_flight = Some(ScheduledClaim {
            run_id: proposed_run_id.clone(),
            scheduled_for,
            claimed_at: now,
            trigger: crate::model::run_record::Trigger::Scheduled,
        });
        planned.updated_at = now;
        changed = true;
        effects.push(DispatchEffect::Launch(Invocation::scheduled(
            job.id.clone(),
            proposed_run_id,
            scheduled_for,
        )));
    }

    Ok(DispatchPlan {
        job: planned,
        changed,
        delete: false,
        effects,
    })
}

/// Return the next instant at which a dispatch pass can move this job forward.
/// A past instant means the job is still due.
pub fn next_job_wake(
    job: &Job,
    now: DateTime<Utc>,
    claimed_execution: ClaimedExecution,
    grace: Duration,
) -> Result<Option<DateTime<Utc>>, OccurrenceError> {
    let active = job.status == JobStatus::Active;

    if let Some(claim) = &job.in_flight {
        let recover_at = claim.claimed_at + grace;
        if now >= recover_at && claimed_execution == ClaimedExecution::NotRunning {
            return Ok(Some(recover_at));
        }
        let overlap = if active && !job.lifecycle.lifecycle_exit_codes {
            let anchor = job
                .last_scheduled_at
                .unwrap_or(job.created_at)
                .max(claim.scheduled_for);
            next_after(&job.schedule, anchor)?
        } else {
            None
        };
        // Until the grace period ends, the executor may still be starting.
        let recovery = (now < recover_at).then_some(recover_at);
        return Ok(overlap.into_iter().chain(recovery).min());
    }

    if !active {
        return Ok(None);
    }
    if has_ended(job, now) {
        return Ok(Some(now));
    }
    let occurrence = if job.is_one_shot() && job.last_scheduled_at.is_some() {
        None
    } else {
        next_after(
            &job.schedule,
            job.last_scheduled_at.unwrap_or(job.created_at),
        )?
    };
    let retry = job.deferred.as_ref().map(|deferred| deferred.retry_at);
    Ok([occurrence, retry, job.lifecycle.expires_at]
        .into_iter()
        .flatten()
        .min())
}

#[derive(Debug, Clone)]
pub enum ClaimRecovery {
    Keep,
    Recover { job: Box<Job>, record: RunRecord },
}

pub fn recover_claim(
    job: &Job,
    now: DateTime<Utc>,
    claimed_execution: ClaimedExecution,
    grace: Duration,
    log_path: String,
) -> ClaimRecovery {
    let Some(claim) = &job.in_flight else {
        return ClaimRecovery::Keep;
    };

    if now - claim.claimed_at < grace || claimed_execution == ClaimedExecution::Running {
        return ClaimRecovery::Keep;
    }

    let record = RunRecord {
        run_id: claim.run_id.clone(),
        job_id: job.id.clone(),
        trigger: claim.trigger,
        scheduled_for: claim.scheduled_for,
        started_at: claim.claimed_at,
        finished_at: now,
        status: RunStatus::InternalError,
        exit_code: None,
        log_path,
        failed_run_id: None,
        error_message: None,
    };
    let mut recovered = job.clone();
    recovered.in_flight = None;
    recovered.updated_at = now;
    recovered.last_run = Some(last_run_from_record(&record));

    ClaimRecovery::Recover {
        job: Box::new(recovered),
        record,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionExit {
    Exited { code: Option<i32> },
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    Success { exit_code: i32 },
    Failed { exit_code: Option<i32> },
    Timeout,
    Deferred,
    Retired,
    InternalError { safe_message: String },
}

impl RunOutcome {
    pub fn status(&self) -> RunStatus {
        match self {
            Self::Success { .. } => RunStatus::Success,
            Self::Failed { .. } => RunStatus::Failed,
            Self::Timeout => RunStatus::Timeout,
            Self::Deferred => RunStatus::Deferred,
            Self::Retired => RunStatus::Retired,
            Self::InternalError { .. } => RunStatus::InternalError,
        }
    }

    pub fn exit_code(&self) -> Option<i32> {
        match self {
            Self::Success { exit_code } => Some(*exit_code),
            Self::Failed { exit_code } => *exit_code,
            Self::Deferred => Some(EXIT_DEFER),
            Self::Retired => Some(EXIT_RETIRE),
            Self::Timeout | Self::InternalError { .. } => None,
        }
    }

    pub fn error_message(&self) -> Option<String> {
        match self {
            Self::InternalError { safe_message } => Some(safe_message.clone()),
            Self::Success { .. }
            | Self::Failed { .. }
            | Self::Timeout
            | Self::Deferred
            | Self::Retired => None,
        }
    }
}

/// Classify a finished action of `job`. Exit codes 42 and 75 are ordinary
/// failures unless a command job opted in to their reserved meaning.
pub fn classify_job_outcome(job: &Job, result: Result<ActionExit, String>) -> RunOutcome {
    let reserved = job.lifecycle.lifecycle_exit_codes && matches!(job.action, Action::Run { .. });
    match result {
        Ok(ActionExit::Exited {
            code: Some(EXIT_RETIRE),
        }) if reserved => RunOutcome::Retired,
        Ok(ActionExit::Exited {
            code: Some(EXIT_DEFER),
        }) if reserved => RunOutcome::Deferred,
        other => classify_outcome(other),
    }
}

fn classify_outcome(result: Result<ActionExit, String>) -> RunOutcome {
    match result {
        Ok(ActionExit::Exited { code: Some(0) }) => RunOutcome::Success { exit_code: 0 },
        Ok(ActionExit::Exited { code }) => RunOutcome::Failed { exit_code: code },
        Ok(ActionExit::TimedOut) => RunOutcome::Timeout,
        Err(safe_message) => RunOutcome::InternalError { safe_message },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunTimes {
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct FailureRequest {
    pub job_id: String,
    pub failed_run_id: String,
    pub status: RunStatus,
    pub exit_code: Option<i32>,
    pub log_path: String,
    pub recorded_for: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct CompletionPlan {
    pub record: RunRecord,
    pub failure: Option<FailureRequest>,
}

/// Build the history record and fallback request for a finished attempt.
/// The runtime store's `CompleteRun` mutation clears the claim, updates counters,
/// and marks finished one-time jobs as completed.
pub fn complete_run(
    attempt: &RunAttempt,
    outcome: &RunOutcome,
    times: RunTimes,
    log_path: String,
) -> CompletionPlan {
    let status = outcome.status();
    let exit_code = outcome.exit_code();
    let error_message = outcome.error_message();
    let recorded_for = attempt.recorded_for();

    let record = RunRecord {
        run_id: attempt.run_id.clone(),
        job_id: attempt.job_id.clone(),
        trigger: attempt.trigger(),
        scheduled_for: recorded_for,
        started_at: times.started_at,
        finished_at: times.finished_at,
        status,
        exit_code,
        log_path: log_path.clone(),
        failed_run_id: None,
        error_message,
    };
    let failure = status.should_trigger_fallback().then(|| FailureRequest {
        job_id: attempt.job_id.clone(),
        failed_run_id: attempt.run_id.clone(),
        status,
        exit_code,
        log_path,
        recorded_for,
    });
    CompletionPlan { record, failure }
}

#[derive(Debug, Clone)]
pub enum ExecutionDisposition {
    Completed(RunOutcome),
    Ignored(IgnoreReason),
}

impl ExecutionDisposition {
    pub fn process_succeeded(&self) -> bool {
        match self {
            Self::Completed(RunOutcome::InternalError { .. }) => false,
            Self::Completed(_) => true,
            Self::Ignored(reason) => matches!(
                reason,
                IgnoreReason::InactiveJob
                    | IgnoreReason::StaleOrDuplicateClaim
                    | IgnoreReason::ClaimedLockBusy
            ),
        }
    }
}

fn last_run_from_record(record: &RunRecord) -> LastRun {
    LastRun {
        run_id: record.run_id.clone(),
        started_at: record.started_at,
        finished_at: record.finished_at,
        status: record.status,
        exit_code: record.exit_code,
        log_path: record.log_path.clone(),
        error_message: record.error_message.clone(),
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::model::job::LifecyclePolicy;
    use crate::model::schedule::JobSchedule;

    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 11, 22, 0, 0).unwrap() + Duration::seconds(seconds)
    }

    fn job(schedule: JobSchedule) -> Job {
        Job {
            id: "job".to_string(),
            name: Some("job".to_string()),
            status: JobStatus::Active,
            schedule_input: "schedule".to_string(),
            schedule,
            action: Action::Run {
                command: "true".to_string(),
                shell: false,
                workdir: None,
            },
            timeout_seconds: 30,
            tags: Vec::new(),
            created_at: at(0),
            updated_at: at(0),
            last_scheduled_at: None,
            last_run: None,
            run_count: 0,
            skip_remaining: 0,
            in_flight: None,
            on_failure: None,
            on_failure_shell: false,
            completed_at: None,
            consecutive_failures: 0,
            managed_by: None,
            source_revision: None,
            generation: 0,
            lifecycle: LifecyclePolicy::default(),
            deferred: None,
        }
    }

    #[test]
    fn matching_scheduled_claim_starts() {
        let mut job = job(JobSchedule::RecurringInterval { every_seconds: 10 });
        job.in_flight = Some(ScheduledClaim {
            run_id: "run".to_string(),
            scheduled_for: at(10),
            claimed_at: at(10),
            trigger: crate::model::run_record::Trigger::Scheduled,
        });
        let invocation = Invocation::scheduled("job", "run", at(10));

        assert!(matches!(
            decide_run(&job, &invocation, ExecutionAvailability::Available, at(11)),
            RunDecision::Start(_)
        ));
    }

    #[test]
    fn inactive_job_is_ignored() {
        let mut job = job(JobSchedule::RecurringInterval { every_seconds: 10 });
        job.status = JobStatus::Paused;
        let invocation = Invocation::manual("job", "manual", at(10));

        assert!(matches!(
            decide_run(&job, &invocation, ExecutionAvailability::Available, at(11)),
            RunDecision::Ignore(IgnoreReason::InactiveJob)
        ));
    }

    #[test]
    fn stale_scheduled_claim_is_ignored() {
        let job = job(JobSchedule::RecurringInterval { every_seconds: 10 });
        let invocation = Invocation::scheduled("job", "stale", at(10));

        assert!(matches!(
            decide_run(&job, &invocation, ExecutionAvailability::Available, at(11)),
            RunDecision::Ignore(IgnoreReason::StaleOrDuplicateClaim)
        ));
    }

    #[test]
    fn busy_scheduled_run_keeps_its_claim() {
        let mut job = job(JobSchedule::RecurringInterval { every_seconds: 10 });
        job.in_flight = Some(ScheduledClaim {
            run_id: "run".to_string(),
            scheduled_for: at(10),
            claimed_at: at(10),
            trigger: crate::model::run_record::Trigger::Scheduled,
        });
        let invocation = Invocation::scheduled("job", "run", at(10));

        assert!(matches!(
            decide_run(&job, &invocation, ExecutionAvailability::Busy, at(11)),
            RunDecision::Ignore(IgnoreReason::ClaimedLockBusy)
        ));
    }

    #[test]
    fn busy_manual_run_does_not_duplicate_history() {
        let mut job = job(JobSchedule::RecurringInterval { every_seconds: 10 });
        job.in_flight = Some(ScheduledClaim {
            run_id: "manual".to_string(),
            scheduled_for: at(11),
            claimed_at: at(11),
            trigger: crate::model::run_record::Trigger::Manual,
        });
        let invocation = Invocation::manual("job", "manual", at(11));

        assert!(matches!(
            decide_run(&job, &invocation, ExecutionAvailability::Busy, at(12)),
            RunDecision::Ignore(IgnoreReason::ClaimedLockBusy)
        ));
    }

    #[test]
    fn stale_manual_claim_is_ignored() {
        let mut job = job(JobSchedule::RecurringInterval { every_seconds: 10 });
        let invocation = Invocation::manual("job", "manual", at(11));
        assert!(matches!(
            decide_run(&job, &invocation, ExecutionAvailability::Available, at(12)),
            RunDecision::Ignore(IgnoreReason::StaleOrDuplicateClaim)
        ));
        job.in_flight = Some(ScheduledClaim {
            run_id: "another-run".to_string(),
            scheduled_for: at(11),
            claimed_at: at(11),
            trigger: crate::model::run_record::Trigger::Scheduled,
        });
        assert!(matches!(
            decide_run(&job, &invocation, ExecutionAvailability::Available, at(12)),
            RunDecision::Ignore(IgnoreReason::StaleOrDuplicateClaim)
        ));
        job.in_flight.as_mut().unwrap().run_id = "manual".to_string();
        assert!(matches!(
            decide_run(&job, &invocation, ExecutionAvailability::Available, at(12)),
            RunDecision::Ignore(IgnoreReason::StaleOrDuplicateClaim)
        ));
    }

    #[test]
    fn old_claims_default_to_scheduled() {
        let claim: ScheduledClaim = serde_json::from_value(serde_json::json!({
            "run_id": "old-run",
            "scheduled_for": at(10),
            "claimed_at": at(10),
        }))
        .unwrap();
        assert_eq!(claim.trigger, crate::model::run_record::Trigger::Scheduled);
    }

    #[test]
    fn matching_manual_claim_starts() {
        let mut job = job(JobSchedule::RecurringInterval { every_seconds: 10 });
        job.in_flight = Some(ScheduledClaim {
            run_id: "manual".to_string(),
            scheduled_for: at(11),
            claimed_at: at(11),
            trigger: crate::model::run_record::Trigger::Manual,
        });
        let invocation = Invocation::manual("job", "manual", at(11));
        assert!(matches!(
            decide_run(&job, &invocation, ExecutionAvailability::Available, at(12)),
            RunDecision::Start(_)
        ));
    }

    #[test]
    fn due_job_is_claimed_for_launch() {
        let job = job(JobSchedule::RecurringInterval { every_seconds: 10 });
        let plan = plan_dispatch(
            &job,
            at(15),
            ClaimedExecution::NotRunning,
            "run".to_string(),
        )
        .unwrap();

        assert!(plan.changed);
        assert_eq!(plan.job.in_flight.as_ref().unwrap().run_id, "run");
        assert!(matches!(
            plan.effects.as_slice(),
            [DispatchEffect::Launch(_)]
        ));
    }

    #[test]
    fn running_claim_records_each_missed_overlap() {
        let mut job = job(JobSchedule::RecurringInterval { every_seconds: 10 });
        job.in_flight = Some(ScheduledClaim {
            run_id: "run".to_string(),
            scheduled_for: at(10),
            claimed_at: at(10),
            trigger: crate::model::run_record::Trigger::Scheduled,
        });
        let plan = plan_dispatch(
            &job,
            at(35),
            ClaimedExecution::Running,
            "unused".to_string(),
        )
        .unwrap();

        assert_eq!(plan.effects.len(), 2);
        assert_eq!(plan.job.last_scheduled_at, Some(at(30)));
    }

    #[test]
    fn stale_claim_recovery_does_not_increment_run_count() {
        let mut job = job(JobSchedule::RecurringInterval { every_seconds: 10 });
        job.in_flight = Some(ScheduledClaim {
            run_id: "run".to_string(),
            scheduled_for: at(10),
            claimed_at: at(10),
            trigger: crate::model::run_record::Trigger::Scheduled,
        });

        let ClaimRecovery::Recover { job, record } = recover_claim(
            &job,
            at(21),
            ClaimedExecution::NotRunning,
            Duration::seconds(10),
            String::new(),
        ) else {
            panic!("expected claim recovery");
        };
        assert_eq!(record.status, RunStatus::InternalError);
        assert_eq!(job.run_count, 0);
        assert!(job.in_flight.is_none());
    }

    #[test]
    fn action_timeout_is_classified_without_an_exit_code() {
        assert_eq!(
            classify_outcome(Ok(ActionExit::TimedOut)),
            RunOutcome::Timeout
        );
    }

    #[test]
    fn successful_one_shot_completion_builds_a_success_record() {
        let attempt = RunAttempt::from(&Invocation::scheduled("job", "run", at(10)));
        let plan = complete_run(
            &attempt,
            &RunOutcome::Success { exit_code: 0 },
            RunTimes {
                started_at: at(11),
                finished_at: at(12),
            },
            "logs/job/run.log".to_string(),
        );

        assert_eq!(plan.record.status, RunStatus::Success);
        assert_eq!(plan.record.run_id, "run");
        assert!(plan.failure.is_none());
    }

    #[test]
    fn internal_error_builds_an_internal_error_record_and_requests_fallback() {
        let attempt = RunAttempt::from(&Invocation::scheduled("job", "run", at(10)));
        let plan = complete_run(
            &attempt,
            &RunOutcome::InternalError {
                safe_message: "process could not start".to_string(),
            },
            RunTimes {
                started_at: at(11),
                finished_at: at(12),
            },
            "logs/job/run.log".to_string(),
        );

        assert_eq!(plan.record.status, RunStatus::InternalError);
        assert!(plan.failure.is_some());
    }

    #[test]
    fn failed_completion_requests_fallback() {
        let attempt = RunAttempt::from(&Invocation::manual("job", "run", at(10)));
        let plan = complete_run(
            &attempt,
            &RunOutcome::Failed { exit_code: Some(1) },
            RunTimes {
                started_at: at(11),
                finished_at: at(12),
            },
            "logs/job/run.log".to_string(),
        );

        assert_eq!(plan.record.status, RunStatus::Failed);
        assert!(plan.failure.is_some());
    }

    fn claimed(mut job: Job, scheduled_for: i64) -> Job {
        job.in_flight = Some(ScheduledClaim {
            run_id: "run".to_string(),
            scheduled_for: at(scheduled_for),
            claimed_at: at(scheduled_for),
            trigger: crate::model::run_record::Trigger::Scheduled,
        });
        job
    }

    fn wake(job: &Job, now: i64, execution: ClaimedExecution) -> Option<DateTime<Utc>> {
        next_job_wake(job, at(now), execution, Duration::seconds(10)).unwrap()
    }

    #[test]
    fn idle_jobs_wake_at_their_next_occurrence() {
        let every_minute = job(JobSchedule::RecurringInterval { every_seconds: 60 });
        assert_eq!(
            wake(&every_minute, 5, ClaimedExecution::NotRunning),
            Some(at(60))
        );
        // Still due: the past occurrence is reported, not the one after it.
        assert_eq!(
            wake(&every_minute, 70, ClaimedExecution::NotRunning),
            Some(at(60))
        );
    }

    #[test]
    fn inactive_and_already_scheduled_one_shot_jobs_never_wake() {
        let mut paused = job(JobSchedule::RecurringInterval { every_seconds: 60 });
        paused.status = JobStatus::Paused;
        assert_eq!(wake(&paused, 5, ClaimedExecution::NotRunning), None);

        let mut fired = job(JobSchedule::OneShot { fire_at: at(60) });
        fired.last_scheduled_at = Some(at(60));
        assert_eq!(wake(&fired, 70, ClaimedExecution::NotRunning), None);
    }

    #[test]
    fn claimed_jobs_wake_for_recovery_or_the_next_overlap() {
        let running = claimed(
            job(JobSchedule::RecurringInterval { every_seconds: 60 }),
            60,
        );
        assert_eq!(
            wake(&running, 61, ClaimedExecution::NotRunning),
            Some(at(70))
        );
        assert_eq!(wake(&running, 80, ClaimedExecution::Running), Some(at(120)));
        assert_eq!(
            wake(&running, 80, ClaimedExecution::NotRunning),
            Some(at(70))
        );

        let one_shot = claimed(job(JobSchedule::OneShot { fire_at: at(60) }), 60);
        assert_eq!(wake(&one_shot, 80, ClaimedExecution::Running), None);
    }
}
