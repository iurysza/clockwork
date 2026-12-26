//! Lifecycle policy: expiry, run limits, staleness, deletion and the opt-in
//! exit codes, driven through the public CLI and real dispatch passes.

mod helpers;

use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use helpers::TestEnv;
use serde_json::{Value, json};

fn run_json(env: &TestEnv, args: &[&str]) -> Value {
    let output = env.cmd().args(args).output().expect("run clockwork");
    assert!(
        output.status.success(),
        "command failed: args={args:?} stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("one JSON document")
}

fn apply(env: &TestEnv, base: &[&str]) -> Value {
    let preview = run_json(env, &[base, &["--dry-run", "--json"]].concat());
    let revision = preview["revision"].as_str().unwrap();
    run_json(
        env,
        &[base, &["--yes", "--if-revision", revision, "--json"]].concat(),
    )
}

fn create(env: &TestEnv, name: &str, schedule: &str, command: &str, flags: &[&str]) {
    let base = [
        "job",
        "create",
        name,
        "--schedule",
        schedule,
        "--command",
        command,
        "--shell",
        "--enable",
    ];
    apply(env, &[&base, flags].concat());
}

fn status(env: &TestEnv, name: &str) -> Value {
    run_json(env, &["job", "status", name, "--json"])
}

fn state_path(env: &TestEnv) -> PathBuf {
    env.home().join("jobs.json")
}

fn stored_job(env: &TestEnv, name: &str) -> Value {
    let state: Value = serde_json::from_slice(&fs::read(state_path(env)).unwrap()).unwrap();
    state["jobs"][name].clone()
}

fn last_status(env: &TestEnv, name: &str) -> Value {
    stored_job(env, name)["last_run"]["status"].clone()
}

fn edit_job(env: &TestEnv, name: &str, edit: impl FnOnce(&mut Value)) {
    let mut state: Value = serde_json::from_slice(&fs::read(state_path(env)).unwrap()).unwrap();
    edit(&mut state["jobs"][name]);
    fs::write(state_path(env), serde_json::to_vec(&state).unwrap()).unwrap();
}

/// Make an `every 90m` job (an interval, not cron) due `seconds` ago.
fn make_due(env: &TestEnv, name: &str, seconds: i64) {
    let last = Utc::now() - ChronoDuration::seconds(5400 + seconds);
    edit_job(env, name, |job| job["last_scheduled_at"] = json!(last));
}

fn make_retry_due(env: &TestEnv, name: &str) {
    let past = Utc::now() - ChronoDuration::seconds(1);
    edit_job(env, name, |job| job["deferred"]["retry_at"] = json!(past));
}

/// Run one dispatch pass and wait for the detached executor.
fn dispatch(env: &TestEnv, name: &str) {
    env.cmd().args(["_internal", "dispatch"]).assert().success();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !stored_job(env, name)["in_flight"].is_null() {
        assert!(Instant::now() < deadline, "the run did not finish");
        thread::sleep(Duration::from_millis(25));
    }
}

/// The source file is removed just after the runtime state, so allow a moment.
fn is_gone(env: &TestEnv, name: &str) -> bool {
    let source = env.jobs_dir().join(name).join("clockwork.yaml");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if stored_job(env, name).is_null() && !source.exists() {
            return true;
        }
        thread::sleep(Duration::from_millis(25));
    }
    false
}

fn lines(path: &PathBuf) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn retries_keep_the_occurrence_and_the_next_tick_gets_its_own() {
    let env = TestEnv::new();
    let seen = env.home().join("seen.txt");
    let command = format!(
        "echo \"$CLOCKWORK_SCHEDULED_FOR\" >> {}; exit 75",
        seen.display()
    );
    create(
        &env,
        "defer",
        "every 90m",
        &command,
        &["--lifecycle-exit-codes"],
    );

    make_due(&env, "defer", 100);
    dispatch(&env, "defer");
    // Not retried before the backoff ends.
    dispatch(&env, "defer");
    assert_eq!(lines(&seen).len(), 1);
    for _ in 0..2 {
        make_retry_due(&env, "defer");
        dispatch(&env, "defer");
    }
    let first = lines(&seen);
    assert_eq!(first.len(), 3);
    assert!(first.iter().all(|value| value == &first[0]), "{first:?}");
    // Whole-second UTC: 2026-12-26T15:56:00Z
    assert_eq!(first[0].len(), 20);
    assert!(first[0].ends_with('Z'));
    let due = DateTime::parse_from_rfc3339(&first[0]).unwrap();
    let age = (Utc::now() - due.with_timezone(&Utc)).num_seconds();
    assert!((95..=130).contains(&age), "due time moved: {age}s old");

    let view = status(&env, "defer");
    assert_eq!(last_status(&env, "defer"), "deferred");
    assert!(!view["deferred"].is_null());
    assert_eq!(stored_job(&env, "defer")["run_count"], 0);
    assert!(!env.home().join("failures.log").exists());

    // The newer tick replaces the deferred one.
    make_due(&env, "defer", 40);
    dispatch(&env, "defer");
    let all = lines(&seen);
    assert_eq!(all.len(), 4);
    assert_ne!(all[3], all[0]);
}

#[test]
fn a_tick_that_comes_due_during_a_deferring_run_still_runs() {
    let env = TestEnv::new();
    let seen = env.home().join("seen.txt");
    let command = format!(
        "echo \"$CLOCKWORK_SCHEDULED_FOR\" >> {}; sleep 2; exit 75",
        seen.display()
    );
    create(
        &env,
        "slow",
        "every 1s",
        &command,
        &["--lifecycle-exit-codes"],
    );
    thread::sleep(Duration::from_millis(1200));
    env.cmd().args(["_internal", "dispatch"]).assert().success();
    thread::sleep(Duration::from_millis(1300));
    dispatch(&env, "slow");
    dispatch(&env, "slow");
    let seen = lines(&seen);
    assert_eq!(seen.len(), 2);
    assert_ne!(seen[0], seen[1]);
}

#[test]
fn a_deferred_retry_stops_when_the_occurrence_is_stale() {
    let env = TestEnv::new();
    let seen = env.home().join("seen.txt");
    let command = format!("echo run >> {}; exit 75", seen.display());
    create(
        &env,
        "stale-retry",
        "every 90m",
        &command,
        &["--lifecycle-exit-codes", "--stale-after", "5m"],
    );
    make_due(&env, "stale-retry", 100);
    dispatch(&env, "stale-retry");
    let old = Utc::now() - ChronoDuration::minutes(6);
    edit_job(&env, "stale-retry", |job| {
        job["deferred"]["scheduled_for"] = json!(old);
        job["last_scheduled_at"] = json!(old);
    });
    make_retry_due(&env, "stale-retry");
    dispatch(&env, "stale-retry");

    assert_eq!(lines(&seen).len(), 1);
    assert!(stored_job(&env, "stale-retry")["deferred"].is_null());
    let history = run_json(&env, &["job", "history", "stale-retry", "--json"]);
    assert!(
        history["runs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|run| run["status"] == "skipped_stale")
    );
}

#[test]
fn reserved_exit_codes_are_ordinary_failures_without_opt_in() {
    for code in ["42", "75"] {
        let env = TestEnv::new();
        let marker = env.home().join("fallback.txt");
        let fallback = format!("touch {}", marker.display());
        env.cmd()
            .args(["config", "on_failure", &fallback])
            .assert()
            .success();
        env.cmd()
            .args(["config", "on_failure_shell", "true"])
            .assert()
            .success();
        create(&env, "plain", "every 90m", &format!("exit {code}"), &[]);
        make_due(&env, "plain", 10);
        dispatch(&env, "plain");

        let view = status(&env, "plain");
        assert_eq!(last_status(&env, "plain"), "failed");
        assert_eq!(view["state"]["type"], "scheduled");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !marker.exists() {
            assert!(
                Instant::now() < deadline,
                "on_failure did not fire for {code}"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }
}

#[test]
fn exit_42_ends_the_job_without_a_failure() {
    let env = TestEnv::new();
    create(
        &env,
        "keep",
        "every 90m",
        "exit 42",
        &["--lifecycle-exit-codes"],
    );
    make_due(&env, "keep", 10);
    dispatch(&env, "keep");
    let view = status(&env, "keep");
    assert_eq!(last_status(&env, "keep"), "retired");
    assert_eq!(view["state"]["type"], "disabled");

    create(
        &env,
        "remove",
        "every 90m",
        "exit 42",
        &["--lifecycle-exit-codes", "--delete-after-run"],
    );
    make_due(&env, "remove", 10);
    dispatch(&env, "remove");
    assert!(is_gone(&env, "remove"));
    assert!(!env.home().join("failures.log").exists());
}

#[test]
fn a_one_shot_is_deleted_after_it_runs_or_goes_stale() {
    let env = TestEnv::new();
    let seen = env.home().join("seen.txt");
    let command = format!("echo run >> {}", seen.display());
    let soon = || (Utc::now() + ChronoDuration::seconds(2)).to_rfc3339();

    create(&env, "once", &soon(), &command, &["--delete-after-run"]);
    thread::sleep(Duration::from_millis(2200));
    dispatch(&env, "once");
    assert!(is_gone(&env, "once"));
    assert_eq!(lines(&seen).len(), 1);

    let flags = ["--delete-after-run", "--stale-after", "1s"];
    create(&env, "late", &soon(), &command, &flags);
    thread::sleep(Duration::from_millis(4300));
    // A due run that waits for dispatch does not break inspection.
    assert_eq!(status(&env, "late")["state"]["type"], "scheduled");
    dispatch(&env, "late");
    assert!(is_gone(&env, "late"));
    assert_eq!(lines(&seen).len(), 1);
    // The name is free again.
    create(&env, "late", "every 90m", "true", &[]);
}

#[test]
fn run_limit_and_expiry_end_recurring_jobs() {
    let env = TestEnv::new();
    create(&env, "limited", "every 90m", "true", &["--max-runs", "2"]);
    for expected in ["scheduled", "disabled"] {
        make_due(&env, "limited", 10);
        dispatch(&env, "limited");
        assert_eq!(status(&env, "limited")["state"]["type"], expected);
    }

    create(
        &env,
        "expired",
        "every 1s for 2s",
        "true",
        &["--delete-after-run"],
    );
    thread::sleep(Duration::from_millis(2200));
    dispatch(&env, "expired");
    assert!(is_gone(&env, "expired"));
}

#[test]
fn update_keeps_omitted_settings_and_none_clears_them() {
    let env = TestEnv::new();
    create(
        &env,
        "snooze",
        "every 15m for 4h",
        "true",
        &[
            "--delete-after-run",
            "--lifecycle-exit-codes",
            "--max-runs",
            "3",
            "--stale-after",
            "30m",
        ],
    );
    let before = status(&env, "snooze");
    assert_eq!(before["delete_after_run"], true);
    assert_eq!(before["lifecycle_exit_codes"], true);
    assert_eq!(before["max_runs"], 3);
    assert_eq!(before["stale_after_seconds"], 1800);
    assert!(before["expires_at"].is_string());

    let later = (Utc::now() + ChronoDuration::minutes(15)).to_rfc3339();
    apply(&env, &["job", "update", "snooze", "--schedule", &later]);
    let after = status(&env, "snooze");
    for key in [
        "delete_after_run",
        "lifecycle_exit_codes",
        "max_runs",
        "stale_after_seconds",
        "expires_at",
    ] {
        assert_eq!(after[key], before[key], "{key}");
    }
    assert_eq!(after["state"]["type"], "scheduled");

    apply(
        &env,
        &[
            "job",
            "update",
            "snooze",
            "--expires",
            "none",
            "--max-runs",
            "none",
            "--delete-after-run=false",
        ],
    );
    let cleared = status(&env, "snooze");
    assert!(cleared["expires_at"].is_null());
    assert!(cleared["max_runs"].is_null());
    assert_eq!(cleared["delete_after_run"], false);
    assert_eq!(cleared["lifecycle_exit_codes"], true);
}

#[test]
fn list_filters_by_tag() {
    let env = TestEnv::new();
    create(&env, "one", "every 90m", "true", &["--tag", "reminder"]);
    create(
        &env,
        "two",
        "every 90m",
        "true",
        &["--tag", "reminder", "--tag", "quiet"],
    );
    create(&env, "three", "every 90m", "true", &[]);
    let names = |flags: &[&str]| -> Vec<String> {
        let list = run_json(&env, &[&["job", "list", "--json"], flags].concat());
        list["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|job| job["job"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(names(&["--tag", "reminder"]), ["one", "two"]);
    assert_eq!(names(&["--exclude-tag", "reminder"]), ["three"]);
    assert_eq!(
        names(&["--tag", "reminder", "--exclude-tag", "quiet"]),
        ["one"]
    );
}

struct Daemon(std::process::Child);

impl Daemon {
    fn start(env: &TestEnv) -> Self {
        let child = std::process::Command::new(env!("CARGO_BIN_EXE_clockwork"))
            .arg("daemon")
            .env("CLOCKWORK_HOME", env.home())
            .env("CLOCKWORK_JOBS_ROOT", env.jobs_dir())
            .env("CLOCKWORK_BACKEND", "none")
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        Self(child)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

#[test]
fn the_daemon_retries_once_per_backoff_and_ends_expired_jobs() {
    let env = TestEnv::new();
    let seen = env.home().join("seen.txt");
    let command = format!(
        "echo \"$CLOCKWORK_SCHEDULED_FOR\" >> {}; exit 75",
        seen.display()
    );
    create(
        &env,
        "retry",
        "every 90m",
        &command,
        &["--lifecycle-exit-codes"],
    );
    make_due(&env, "retry", 10);
    dispatch(&env, "retry");
    let soon = Utc::now() + ChronoDuration::seconds(2);
    edit_job(&env, "retry", |job| {
        job["deferred"]["retry_at"] = json!(soon);
    });

    let _daemon = Daemon::start(&env);
    // Created while the daemon sleeps, so it also depends on the wake signal.
    create(
        &env,
        "expiring",
        "every 90m",
        "true",
        &["--expires", "3s", "--delete-after-run"],
    );
    thread::sleep(Duration::from_secs(6));
    assert!(is_gone(&env, "expiring"));
    let runs = lines(&seen);
    assert_eq!(runs.len(), 2, "one retry before the next backoff ends");
    assert_eq!(runs[0], runs[1]);
}

#[test]
fn create_responses_report_the_exit_code_setting() {
    let env = TestEnv::new();
    for (name, flags, expected) in [
        ("on", &["--lifecycle-exit-codes"][..], true),
        ("off", &["--lifecycle-exit-codes=false"][..], false),
        ("omitted", &[][..], false),
    ] {
        for enable in [&["--enable"][..], &[][..]] {
            let name = format!("{name}-{}", enable.len());
            let base = [
                &["job", "create", &name, "--schedule", "every 90m"][..],
                &["--command", "true"],
                flags,
                enable,
            ]
            .concat();
            let preview = run_json(&env, &[&base[..], &["--dry-run", "--json"]].concat());
            let applied = apply(&env, &base);
            for response in [preview, applied, status(&env, &name)] {
                assert_eq!(response["lifecycle_exit_codes"], json!(expected), "{name}");
            }
        }
    }
}
