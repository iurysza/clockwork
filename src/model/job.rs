use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::action::Action;
use super::run_record::{LastRun, Trigger};
use super::schedule::JobSchedule;

/// Job status lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Active,
    Paused,
    Completed,
    Archived,
}

impl std::fmt::Display for JobStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Active => write!(f, "active"),
            Self::Paused => write!(f, "paused"),
            Self::Completed => write!(f, "completed"),
            Self::Archived => write!(f, "archived"),
        }
    }
}

impl std::str::FromStr for JobStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "active" => Ok(Self::Active),
            "paused" => Ok(Self::Paused),
            "completed" => Ok(Self::Completed),
            "archived" => Ok(Self::Archived),
            other => Err(format!("unknown status: {other}")),
        }
    }
}

pub const CURRENT_SCHEMA_VERSION: u32 = 2;

/// A durable reservation for an invocation.
/// This does not prove that action execution has started.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledClaim {
    pub run_id: String,
    pub scheduled_for: DateTime<Utc>,
    pub claimed_at: DateTime<Utc>,
    #[serde(default = "scheduled_trigger")]
    pub trigger: Trigger,
}

fn scheduled_trigger() -> Trigger {
    Trigger::Scheduled
}

/// When a job stops by itself and which late runs it drops.
/// The default keeps a job until the user disables or deletes it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifecyclePolicy {
    /// Delete the job, instead of only stopping it, when it ends: after a
    /// one-time run, at `max_runs` or `expires_at`, or on exit code 42.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delete_after_run: bool,
    /// End the job after this many runs. Deferred runs do not count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_runs: Option<u64>,
    /// End the job at this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    /// Skip an occurrence that would start later than this after its due time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_after_seconds: Option<u64>,
    /// Give a command's exit codes 42 (end the job) and 75 (retry this
    /// occurrence later) their reserved meaning instead of recording a failure.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lifecycle_exit_codes: bool,
}

impl LifecyclePolicy {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// An occurrence whose action asked to be retried later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeferredRun {
    /// Original due time. It never changes between retries.
    pub scheduled_for: DateTime<Utc>,
    pub retry_at: DateTime<Utc>,
}

/// A scheduled job definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub name: Option<String>,
    pub status: JobStatus,
    pub schedule_input: String,
    pub schedule: JobSchedule,
    pub action: Action,
    pub timeout_seconds: u64,
    #[serde(default)]
    pub tags: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_scheduled_at: Option<DateTime<Utc>>,
    pub last_run: Option<LastRun>,
    #[serde(default)]
    pub run_count: u64,
    /// Number of upcoming scheduled runs to skip (decremented by dispatcher).
    #[serde(default)]
    pub skip_remaining: u32,
    #[serde(default)]
    pub in_flight: Option<ScheduledClaim>,
    /// Command to run when this job fails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_failure: Option<String>,
    /// Use shell execution for the failure command.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub on_failure_shell: bool,
    /// When a one-shot job completed (used for archive countdown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime<Utc>>,
    /// Number of consecutive `failed/timeout/internal_error` runs since last success.
    #[serde(default)]
    pub consecutive_failures: u32,
    /// Managed lifecycle marker. Managed jobs are created only through
    /// `clockwork job`; legacy unmarked runtime entries remain read-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_by: Option<String>,
    /// Revision of the managed source this runtime job was built from.
    /// `None` for legacy jobs that predate managed sources.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<String>,
    /// Runtime generation. Bumped when a completed one-time job receives
    /// a new schedule, so history stays stable under the public job name.
    #[serde(default)]
    pub generation: u32,
    #[serde(default, skip_serializing_if = "LifecyclePolicy::is_default")]
    pub lifecycle: LifecyclePolicy,
    /// Set while an occurrence waits for a retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred: Option<DeferredRun>,
}

impl Job {
    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }

    pub fn is_one_shot(&self) -> bool {
        self.schedule.is_one_shot()
    }
}

/// Top-level state file schema.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobState {
    pub schema_version: u32,
    pub jobs: std::collections::BTreeMap<String, Job>,
}

impl Default for JobState {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            jobs: std::collections::BTreeMap::new(),
        }
    }
}
