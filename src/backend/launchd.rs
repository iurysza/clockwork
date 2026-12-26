use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use super::{Backend, BackendHealth};
use crate::commands::daemon::recorded_daemon;

const PLIST_LABEL: &str = "com.clockwork.dispatcher";

pub struct LaunchdBackend {
    plist_path: PathBuf,
}

impl LaunchdBackend {
    pub fn new() -> Result<Self> {
        let plist_path = launchd_plist_path()?;
        Ok(Self { plist_path })
    }

    /// Check if launchd is available (macOS only).
    pub fn is_available() -> bool {
        Command::new("launchctl").arg("version").output().is_ok()
    }

    fn clockwork_binary_path() -> Result<PathBuf> {
        // Try the well-known install location first, then fall back to current_exe
        let well_known = dirs::home_dir().map(|h| h.join(".local/bin/clockwork"));

        if let Some(ref p) = well_known {
            if p.exists() {
                return Ok(p.clone());
            }
        }

        std::env::current_exe().context("could not determine clockwork binary path")
    }

    fn write_plist(&self) -> Result<()> {
        let clockwork_bin = Self::clockwork_binary_path()?;

        // Ensure the LaunchAgents directory exists
        if let Some(parent) = self.plist_path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create LaunchAgents directory: {}",
                    parent.display()
                )
            })?;
        }

        let log_dir = crate::store::paths::clockwork_home()?;
        let stdout_log = log_dir.join("daemon-stdout.log");
        let stderr_log = log_dir.join("daemon-stderr.log");

        let home = dirs::home_dir().context("could not determine home directory")?;
        let plist_content = render_plist(&PlistSpec {
            binary: &clockwork_bin,
            stdout: &stdout_log,
            stderr: &stderr_log,
            environment: service_environment(&home, |key| std::env::var(key).ok()),
        });

        fs::write(&self.plist_path, plist_content)
            .with_context(|| format!("failed to write plist: {}", self.plist_path.display()))?;

        Ok(())
    }

    /// Find another scheduler for the same Clockwork home. An installed service
    /// counts even while stopped, because launchd starts it at the next login.
    fn rival(&self, service: Service) -> Result<Option<Rival>> {
        let ours = match service {
            Service::Loaded { pid } => pid,
            Service::NotLoaded => None,
        };
        if let Some(pid) = recorded_daemon()?.filter(|pid| Some(*pid) != ours) {
            return Ok(Some(Rival::Daemon(pid)));
        }
        let home = crate::store::paths::clockwork_home()?;
        Ok(self
            .plist_path
            .parent()
            .and_then(|agents| installed_service(agents, &self.plist_path, &home))
            .map(Rival::Service))
    }

    fn load_plist(&self) -> Result<()> {
        // Unload first if already loaded (best-effort)
        let _ = Command::new("launchctl")
            .args(["unload", "-w"])
            .arg(&self.plist_path)
            .output();

        let output = Command::new("launchctl")
            .args(["load", "-w"])
            .arg(&self.plist_path)
            .output()
            .context("failed to run launchctl load")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("launchctl load failed: {}", stderr.trim());
        }

        Ok(())
    }
}

impl Backend for LaunchdBackend {
    fn ensure_dispatcher(&self) -> Result<()> {
        // Check before changing anything, so a refusal leaves the system as it was.
        if let Some(rival) = self.rival(loaded_service()?)? {
            bail!(
                "could not install the built-in launchd service: {rival} already \
                 schedules these jobs. Nothing was changed.\n\
                 Keep one scheduler. To switch, stop and remove the other one first."
            );
        }
        self.write_plist()?;
        self.load_plist()?;
        Ok(())
    }

    fn remove_dispatcher(&self) -> Result<()> {
        // Best-effort: unload and remove plist
        let _ = Command::new("launchctl")
            .args(["unload", "-w"])
            .arg(&self.plist_path)
            .output();
        let _ = fs::remove_file(&self.plist_path);
        Ok(())
    }

    fn check_health(&self) -> Result<BackendHealth> {
        let plist = fs::read_to_string(&self.plist_path).ok();
        let service = match loaded_service() {
            Ok(service) => service,
            Err(error) => {
                return Ok(BackendHealth {
                    healthy: false,
                    messages: vec![format!("Could not check launchctl status: {error:#}")],
                });
            }
        };
        Ok(assess(
            &self.plist_path,
            plist.as_deref(),
            service,
            self.rival(service)?.as_ref(),
        ))
    }

    fn name(&self) -> &'static str {
        "launchd"
    }
}

/// What launchd reports for the built-in service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Service {
    NotLoaded,
    Loaded { pid: Option<u32> },
}

fn loaded_service() -> Result<Service> {
    let output = Command::new("launchctl")
        .args(["list", PLIST_LABEL])
        .output()
        .context("failed to run launchctl list")?;
    Ok(if output.status.success() {
        Service::Loaded {
            pid: parse_pid(&String::from_utf8_lossy(&output.stdout)),
        }
    } else {
        Service::NotLoaded
    })
}

/// Read the PID from `launchctl list <label>` output: `"PID" = 123;`.
fn parse_pid(listing: &str) -> Option<u32> {
    listing.lines().find_map(|line| {
        line.trim()
            .strip_prefix("\"PID\" = ")?
            .trim_end_matches(';')
            .parse()
            .ok()
    })
}

/// Another scheduler that serves the same Clockwork home.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Rival {
    Daemon(u32),
    Service(PathBuf),
}

impl fmt::Display for Rival {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Daemon(pid) => write!(f, "another clockwork daemon (pid {pid})"),
            Self::Service(path) => write!(f, "the Clockwork service at {}", path.display()),
        }
    }
}

/// Find a plist rendered from `services/clockwork` for this Clockwork home.
/// Its label is configurable, so match the state directory it passes on.
fn installed_service(agents: &Path, own_plist: &Path, home: &Path) -> Option<PathBuf> {
    let home = home.to_string_lossy();
    let values = [
        format!("<string>{home}</string>"),
        format!("<string>{}</string>", xml_escape(&home)),
    ];
    fs::read_dir(agents)
        .ok()?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path != own_plist && path.extension().is_some_and(|e| e == "plist"))
        .find(|path| {
            fs::read_to_string(path).is_ok_and(|plist| {
                plist.contains("<key>CLOCKWORK_STATE_DIR</key>")
                    && values.iter().any(|value| plist.contains(value))
            })
        })
}

fn assess(
    plist_path: &Path,
    plist: Option<&str>,
    service: Service,
    rival: Option<&Rival>,
) -> BackendHealth {
    let (healthy, message) = match (service, rival) {
        (Service::NotLoaded, Some(rival @ Rival::Daemon(_))) => {
            (true, format!("These jobs are run by {rival}"))
        }
        (Service::NotLoaded, Some(rival @ Rival::Service(_))) => (
            false,
            format!("These jobs belong to {rival}, but it is not running. Start that service"),
        ),
        (Service::Loaded { .. }, Some(rival)) => (
            false,
            format!(
                "Two schedulers share these jobs: {PLIST_LABEL} and {rival}. \
                 Keep one. To remove the built-in service, run: launchctl unload -w '{}'",
                plist_path.display()
            ),
        ),
        (Service::NotLoaded, None) => (
            false,
            "Dispatcher is not loaded. Run: clockwork repair".to_string(),
        ),
        (Service::Loaded { pid: Some(pid) }, None) => (
            true,
            format!("Dispatcher is loaded and running (pid {pid})"),
        ),
        // Services installed by earlier releases run once a minute.
        (Service::Loaded { pid: None }, None)
            if plist.is_some_and(|plist| plist.contains("<key>StartInterval</key>")) =>
        {
            (
                true,
                "Dispatcher is loaded as a 60-second timer. \
                 Run: clockwork repair to switch to the event-driven daemon"
                    .to_string(),
            )
        }
        (Service::Loaded { pid: None }, None) => (
            false,
            "Dispatcher is loaded but not running. Check daemon-stderr.log in the Clockwork home"
                .to_string(),
        ),
    };

    let mut health = BackendHealth {
        healthy,
        messages: vec![message],
    };
    if plist.is_some() {
        health
            .messages
            .insert(0, format!("Plist: {}", plist_path.display()));
    } else if rival.is_none() {
        health.healthy = false;
        health
            .messages
            .insert(0, "Plist file missing. Run: clockwork repair".to_string());
    }
    health
}

struct PlistSpec<'a> {
    binary: &'a Path,
    stdout: &'a Path,
    stderr: &'a Path,
    environment: Vec<(&'static str, String)>,
}

/// Environment for the service and the jobs it starts.
///
/// New `PATH` entries go last so existing jobs keep resolving the same tools.
/// State overrides are carried over so the service uses the same jobs as the
/// command that installed it.
fn service_environment(
    home: &Path,
    lookup: impl Fn(&str) -> Option<String>,
) -> Vec<(&'static str, String)> {
    let mut environment = vec![(
        "PATH",
        format!(
            "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:{}:/opt/homebrew/bin",
            home.join(".local/bin").display()
        ),
    )];
    for key in ["CLOCKWORK_HOME", "CLOCKWORK_JOBS_ROOT"] {
        if let Some(value) = lookup(key) {
            environment.push((key, value));
        }
    }
    environment
}

/// `KeepAlive` restarts the daemon after a crash. `ThrottleInterval` limits
/// restarts when it cannot start, for example because another daemon is running.
fn render_plist(spec: &PlistSpec<'_>) -> String {
    let environment = spec
        .environment
        .iter()
        .map(|(key, value)| {
            format!(
                "        <key>{key}</key>\n        <string>{}</string>",
                xml_escape(value)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{PLIST_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{binary}</string>
        <string>daemon</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>30</integer>
    <key>StandardOutPath</key>
    <string>{stdout}</string>
    <key>StandardErrorPath</key>
    <string>{stderr}</string>
    <key>EnvironmentVariables</key>
    <dict>
{environment}
    </dict>
</dict>
</plist>
"#,
        binary = xml_escape(&spec.binary.to_string_lossy()),
        stdout = xml_escape(&spec.stdout.to_string_lossy()),
        stderr = xml_escape(&spec.stderr.to_string_lossy()),
    )
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn launchd_plist_path() -> Result<PathBuf> {
    let home = dirs::home_dir().context("could not determine home directory")?;
    Ok(home
        .join("Library/LaunchAgents")
        .join(format!("{PLIST_LABEL}.plist")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUNNING: Service = Service::Loaded { pid: Some(7) };
    const IDLE: Service = Service::Loaded { pid: None };

    fn sample(home: &str) -> String {
        let overrides = |key: &str| (key == "CLOCKWORK_HOME").then(|| "/state & more".to_string());
        render_plist(&PlistSpec {
            binary: &Path::new(home).join(".local/bin/clockwork"),
            stdout: Path::new("/state & more/daemon-stdout.log"),
            stderr: Path::new("/state & more/daemon-stderr.log"),
            environment: service_environment(Path::new(home), overrides),
        })
    }

    fn healthy(plist: Option<&str>, service: Service, rival: Option<&Rival>) -> bool {
        assess(Path::new("/p.plist"), plist, service, rival).healthy
    }

    #[test]
    fn plist_keeps_the_daemon_alive() {
        let plist = sample("/home/someone");
        assert!(plist.contains("<string>daemon</string>"));
        assert!(plist.contains("<key>KeepAlive</key>\n    <true/>"));
        assert!(!plist.contains("StartInterval"));
        assert!(!plist.contains("_internal"));
    }

    #[test]
    fn plist_environment_follows_the_home_and_state_overrides() {
        let plist = sample("/home/someone");
        assert!(plist.contains(
            "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:/home/someone/.local/bin:/opt/homebrew/bin"
        ));
        assert!(plist.contains("<key>CLOCKWORK_HOME</key>"));
        assert!(plist.contains("/state &amp; more"));
        assert!(!plist.contains("CLOCKWORK_JOBS_ROOT"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn plist_is_accepted_by_plutil() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("service.plist");
        fs::write(&path, sample("/home/someone")).unwrap();
        let output = Command::new("plutil")
            .arg("-lint")
            .arg(&path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    #[test]
    fn pid_is_read_from_launchctl_output() {
        assert_eq!(
            parse_pid("{\n\t\"LastExitStatus\" = 0;\n\t\"PID\" = 123;\n};"),
            Some(123)
        );
        assert_eq!(parse_pid("{\n\t\"LastExitStatus\" = 0;\n};"), None);
    }

    #[test]
    fn health_reflects_who_runs_the_jobs() {
        let keep_alive = sample("/home/someone");
        let timer = "<key>StartInterval</key>";
        assert!(healthy(Some(&keep_alive), RUNNING, None));
        assert!(!healthy(Some(&keep_alive), IDLE, None));
        assert!(healthy(Some(timer), IDLE, None));
        let daemon = Rival::Daemon(9);
        let stopped = Rival::Service(PathBuf::from("/other.plist"));
        assert!(!healthy(Some(timer), IDLE, Some(&daemon)));
        assert!(!healthy(Some(&keep_alive), RUNNING, Some(&stopped)));
        assert!(healthy(None, Service::NotLoaded, Some(&daemon)));
        assert!(!healthy(None, Service::NotLoaded, Some(&stopped)));
        assert!(!healthy(None, Service::NotLoaded, None));
    }
}
