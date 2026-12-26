#![cfg(unix)]

mod helpers;

use std::collections::HashSet;
use std::fs;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use helpers::TestEnv;
use serde_json::Value;

/// Long enough that only a wake or a due job can explain a prompt run.
const NEVER_POLL: &str = "3600";

struct Daemon(Child);

impl Daemon {
    fn spawn(env: &TestEnv) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_clockwork"))
            .args(["daemon", "--interval", NEVER_POLL])
            .env("CLOCKWORK_HOME", env.home())
            .env("CLOCKWORK_JOBS_ROOT", env.jobs_dir())
            .env("CLOCKWORK_BACKEND", "none")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start daemon");
        Self(child)
    }

    fn start(env: &TestEnv) -> Self {
        let daemon = Self::spawn(env);
        let pid = daemon.0.id().to_string();
        wait_until("daemon to listen", || {
            env.home().join("daemon.sock").exists()
                && fs::read_to_string(env.home().join("daemon.pid")).is_ok_and(|p| p == pid)
        });
        daemon
    }

    fn terminate(mut self) {
        let pid = self.0.id().to_string();
        assert!(
            Command::new("kill")
                .args(["-TERM", &pid])
                .status()
                .unwrap()
                .success()
        );
        wait_until("daemon to stop", || self.0.try_wait().unwrap().is_some());
        assert!(self.0.wait().unwrap().success());
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(25));
    }
}

fn json(env: &TestEnv, args: &[&str]) -> Value {
    let output = env.cmd().args(args).output().expect("run clockwork");
    assert!(
        output.status.success(),
        "command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("one JSON document")
}

fn apply(env: &TestEnv, base: &[&str]) {
    let preview = json(env, &[base, &["--dry-run", "--json"]].concat());
    let revision = preview["revision"].as_str().unwrap();
    json(
        env,
        &[base, &["--yes", "--if-revision", revision, "--json"]].concat(),
    );
}

fn create_and_enable(env: &TestEnv, name: &str, schedule: &str) {
    apply(
        env,
        &[
            "job",
            "create",
            name,
            "--schedule",
            schedule,
            "--command",
            "true",
        ],
    );
    apply(env, &["job", "enable", name]);
}

fn runs(env: &TestEnv, name: &str) -> Vec<Value> {
    json(env, &["job", "history", name, "--json"])["runs"]
        .as_array()
        .unwrap()
        .clone()
}

fn assert_no_duplicates(runs: &[Value]) {
    let mut seen = HashSet::new();
    for run in runs {
        assert!(
            seen.insert(run["scheduled_for"].to_string()),
            "occurrence ran twice: {run}"
        );
    }
}

#[test]
fn a_job_change_wakes_a_sleeping_daemon() {
    let env = TestEnv::new();
    let daemon = Daemon::start(&env);
    // Let the first pass finish, so the daemon is in its hour-long sleep.
    thread::sleep(Duration::from_millis(600));

    create_and_enable(&env, "woken", "every 1s");
    wait_until("two runs", || runs(&env, "woken").len() >= 2);
    daemon.terminate();
}

#[test]
fn stopping_cleans_up_and_allows_a_restart() {
    let env = TestEnv::new();
    Daemon::start(&env).terminate();
    assert!(!env.home().join("daemon.sock").exists());
    assert!(!env.home().join("daemon.pid").exists());
    Daemon::start(&env).terminate();
}

#[test]
fn a_second_daemon_is_refused() {
    let env = TestEnv::new();
    let first = Daemon::start(&env);
    let mut second = Daemon::spawn(&env);
    wait_until("second daemon to exit", || {
        second.0.try_wait().unwrap().is_some()
    });
    assert!(!second.0.wait().unwrap().success());
    // The refused daemon must not remove the first one's files.
    assert!(env.home().join("daemon.sock").exists());
    first.terminate();
}

#[test]
fn a_reused_pid_does_not_block_startup() {
    let env = TestEnv::new();
    // This test process is alive but is not a daemon.
    fs::write(
        env.home().join("daemon.pid"),
        std::process::id().to_string(),
    )
    .unwrap();
    Daemon::start(&env).terminate();
}

#[test]
fn a_killed_daemon_resumes_without_repeating_runs() {
    let env = TestEnv::new();
    create_and_enable(&env, "resumed", "every 1s");
    let mut first = Daemon::start(&env);
    wait_until("a first run", || !runs(&env, "resumed").is_empty());
    first.0.kill().unwrap();
    first.0.wait().unwrap();
    assert!(env.home().join("daemon.sock").exists());

    let before = runs(&env, "resumed").len();
    let second = Daemon::start(&env);
    wait_until("a run after the restart", || {
        runs(&env, "resumed").len() > before
    });
    second.terminate();
    assert_no_duplicates(&runs(&env, "resumed"));
}

#[test]
fn a_competing_timer_does_not_duplicate_runs() {
    let env = TestEnv::new();
    create_and_enable(&env, "shared", "every 1s");
    let daemon = Daemon::start(&env);
    wait_until("three runs", || {
        env.cmd().args(["_internal", "dispatch"]).assert().success();
        runs(&env, "shared").len() >= 3
    });
    daemon.terminate();
    assert_no_duplicates(&runs(&env, "shared"));
}

#[test]
fn finished_executors_do_not_become_zombies() {
    let env = TestEnv::new();
    create_and_enable(&env, "reaped", "every 1s");
    let daemon = Daemon::start(&env);
    let pid = daemon.0.id().to_string();
    wait_until("three runs", || runs(&env, "reaped").len() >= 3);

    let output = Command::new("ps")
        .args(["-axo", "ppid=,stat="])
        .output()
        .unwrap();
    let zombies = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| {
            let mut fields = line.split_whitespace();
            fields.next() == Some(pid.as_str()) && fields.next().is_some_and(|s| s.contains('Z'))
        })
        .count();
    // The latest executor may have exited since the last pass.
    assert!(zombies <= 1, "{zombies} zombie executors");
    daemon.terminate();
}

/// Run a command against the launchd backend with a temporary home and a stub
/// `launchctl`, so the real launchd is never contacted.
fn with_stub_launchd(env: &TestEnv, args: &[&str]) -> String {
    use std::os::unix::fs::PermissionsExt;

    let bin = env.home().join("stub-bin");
    fs::create_dir_all(&bin).unwrap();
    let stub = bin.join("launchctl");
    // `list` fails, which is how launchctl reports a service that is not loaded.
    fs::write(
        &stub,
        "#!/bin/sh\necho \"$1\" >> \"$HOME/launchctl.log\"\n[ \"$1\" != list ]\n",
    )
    .unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();

    let output = env
        .cmd()
        .args(args)
        .env("HOME", env.home())
        .env("CLOCKWORK_BACKEND", "launchd")
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .output()
        .unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn installing_the_launchd_service_is_refused_while_another_daemon_runs() {
    let env = TestEnv::new();
    let plist = env
        .home()
        .join("Library/LaunchAgents/com.clockwork.dispatcher.plist");
    let daemon = Daemon::start(&env);

    for args in [&["repair"][..], &["setup-backend", "launchd"][..]] {
        let output = with_stub_launchd(&env, args);
        assert!(output.contains("another clockwork daemon"), "{output}");
        assert!(!plist.exists());
    }
    let calls = fs::read_to_string(env.home().join("launchctl.log")).unwrap();
    assert!(calls.lines().all(|call| call == "list"), "{calls}");
    daemon.terminate();

    with_stub_launchd(&env, &["setup-backend", "launchd"]);
    let installed = fs::read_to_string(&plist).unwrap();
    assert!(installed.contains("<key>KeepAlive</key>"));
    assert!(installed.contains(&format!("{}/.local/bin", env.home().display())));
}

#[test]
fn installing_the_launchd_service_is_refused_while_the_optional_service_is_stopped() {
    let env = TestEnv::new();
    let agents = env.home().join("Library/LaunchAgents");
    let builtin = agents.join("com.clockwork.dispatcher.plist");
    let optional = agents.join("custom.label.plist");
    fs::create_dir_all(&agents).unwrap();
    let template =
        include_str!("../services/clockwork/templates/dev.iurysouza.clockwork.plist.tpl");
    let render = |state: &str| template.replace("{{STATE_DIR}}", state);

    fs::write(&optional, render(&env.home().to_string_lossy())).unwrap();
    for args in [&["repair"][..], &["setup-backend", "launchd"][..]] {
        let output = with_stub_launchd(&env, args);
        assert!(output.contains("custom.label.plist"), "{output}");
        assert!(!builtin.exists());
    }
    let calls = fs::read_to_string(env.home().join("launchctl.log")).unwrap();
    assert!(calls.lines().all(|call| call == "list"), "{calls}");

    // A service for a different Clockwork home is not a conflict.
    fs::write(&optional, render("/some/other/state")).unwrap();
    with_stub_launchd(&env, &["setup-backend", "launchd"]);
    assert!(builtin.exists());
}
