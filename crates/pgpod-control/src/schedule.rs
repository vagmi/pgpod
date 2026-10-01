//! Scheduled backups, as `systemd --user` timers (ADR 08 §3).
//!
//! pgpod is not in the hot path of a scheduled backup. `apply` writes the
//! units and enables a timer; from then on systemd runs
//! `pgpod backup <cluster> --scheduled` on the calendar, whether or not
//! `pgpod daemon` is up. A backup needs the podman socket and the registry,
//! and nothing else.
//!
//! The layout under `$XDG_CONFIG_HOME/systemd/user/`:
//!
//! ```text
//! pgpod-backup@.service                       template, same for every cluster
//! pgpod-backup@.timer                         template, same for every cluster
//! pgpod-backup@<cluster>.timer.d/pgpod.conf   OnCalendar= for this cluster
//! pgpod-backup@<cluster>.service.d/pgpod.conf ExecStart= and environment
//! ```
//!
//! The per-cluster service drop-in carries the binary that ran `apply` and
//! the handful of variables that decide where pgpod's state lives. Without
//! them, an `apply` run with `PGPOD_HOME` set — every test and dev setup —
//! would install a timer that looks for the cluster in a different
//! registry and fails every night with "no such cluster".
//!
//! Every write is idempotent, and nothing touches systemd unless a file
//! actually changed or a schedule is actually being removed, so `apply`
//! on a host without a user manager works exactly as before for every
//! cluster that has no schedule.

use std::path::{Path, PathBuf};

use pgpod_core::{BackupSchedule, ClusterId};

use crate::{Error, Result};

/// The template's name, without the instance or suffix.
const UNIT_PREFIX: &str = "pgpod-backup@";

/// The drop-in file name inside each `.d` directory.
const DROPIN_FILE: &str = "pgpod.conf";

/// How long a scheduled backup may run before systemd stops it. Generous:
/// a first full of a large database over a slow link is the case that
/// matters, and a backup killed at its deadline is a backup that never
/// happened.
const BACKUP_WAIT_SECS: u64 = 6 * 3600;

/// The timer's `RandomizedDelaySec=`, so a host's clusters do not all
/// start a backup in the same second.
const RANDOMIZED_DELAY_SECS: u64 = 15 * 60;

// Longer than the full-backup slack and a weekly full slips a day each week.
const _: () = assert!(RANDOMIZED_DELAY_SECS < pgpod_backup::SCHEDULE_SLACK_SECS);

/// Environment that decides where pgpod finds its state and podman.
/// Copied from `apply` into the unit, when set, so the timer sees the same
/// host `apply` did.
const PROPAGATED_ENV: &[&str] = &[
    "PGPOD_HOME",
    pgpod_runtime::PODMAN_SOCKET_ENV,
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
];

/// What `apply` installed, for its report.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ScheduleSummary {
    pub timer: String,
    pub calendar: String,
    /// When systemd will next run it, as `systemd-analyze calendar`
    /// prints it. `None` if it printed nothing parseable.
    pub next_run: Option<String>,
}

/// The unit files for scheduled backups, and the commands that drive them.
#[derive(Debug, Clone)]
pub struct ScheduleUnits {
    unit_dir: PathBuf,
    exe: PathBuf,
    env: Vec<(String, String)>,
}

impl ScheduleUnits {
    pub fn new(unit_dir: PathBuf, exe: PathBuf, env: Vec<(String, String)>) -> Self {
        Self { unit_dir, exe, env }
    }

    /// The user manager's unit directory, this binary, and the propagated
    /// environment.
    pub fn from_env() -> Result<Self> {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .ok_or_else(|| {
                Error::Schedule("neither XDG_CONFIG_HOME nor HOME is set".to_string())
            })?;
        let exe = std::env::current_exe()
            .map_err(|e| Error::Schedule(format!("could not find the pgpod binary: {e}")))?;
        let env = PROPAGATED_ENV
            .iter()
            .filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v)))
            .collect();
        Ok(Self::new(config.join("systemd/user"), exe, env))
    }

    pub fn timer_name(cluster: &ClusterId) -> String {
        format!("{UNIT_PREFIX}{cluster}.timer")
    }

    fn service_name(cluster: &ClusterId) -> String {
        format!("{UNIT_PREFIX}{cluster}.service")
    }

    fn timer_dropin(&self, cluster: &ClusterId) -> PathBuf {
        self.unit_dir
            .join(format!("{}.d", Self::timer_name(cluster)))
            .join(DROPIN_FILE)
    }

    fn service_dropin(&self, cluster: &ClusterId) -> PathBuf {
        self.unit_dir
            .join(format!("{}.d", Self::service_name(cluster)))
            .join(DROPIN_FILE)
    }

    /// Whether this cluster has a schedule installed.
    pub fn is_installed(&self, cluster: &ClusterId) -> bool {
        self.timer_dropin(cluster).exists()
    }

    /// Everything `install` needs, checked before `apply` creates anything.
    ///
    /// A calendar systemd cannot parse would otherwise leave a timer that
    /// never fires — the failure this whole ADR is about, discovered when
    /// the disk fills. Returns when the schedule would next fire.
    pub async fn preflight(&self, schedule: &BackupSchedule) -> Result<Option<String>> {
        let out = run("systemd-analyze", &["calendar", schedule.calendar.trim()]).await?;
        if !out.success {
            return Err(Error::Schedule(format!(
                "systemd does not accept calendar {:?}: {}",
                schedule.calendar,
                out.stderr.trim()
            )));
        }
        // Reached here before anything is written, so "no user manager"
        // is a refusal at apply time rather than a schedule that was never
        // installed. Linger is what keeps the manager up between logins
        // (ADR 07); `pgpod doctor` checks it.
        let bus = run("systemctl", &["--user", "show-environment"]).await?;
        if !bus.success {
            return Err(Error::Schedule(format!(
                "cannot reach the systemd user manager, which runs scheduled \
                 backups: {}\nIs linger enabled (`loginctl enable-linger`), and \
                 are XDG_RUNTIME_DIR and DBUS_SESSION_BUS_ADDRESS set?",
                bus.stderr.trim()
            )));
        }
        Ok(next_elapse(&out.stdout))
    }

    /// Write the units and (re)start the cluster's timer.
    pub async fn install(&self, cluster: &ClusterId, schedule: &BackupSchedule) -> Result<()> {
        let mut changed = false;
        changed |= write_if_changed(
            &self.unit_dir.join(format!("{UNIT_PREFIX}.service")),
            &render_service_template(),
        )?;
        changed |= write_if_changed(
            &self.unit_dir.join(format!("{UNIT_PREFIX}.timer")),
            &render_timer_template(),
        )?;
        changed |= write_if_changed(
            &self.service_dropin(cluster),
            &render_service_dropin(&self.exe, &self.env),
        )?;
        changed |= write_if_changed(&self.timer_dropin(cluster), &render_timer_dropin(schedule))?;

        let timer = Self::timer_name(cluster);
        if changed {
            systemctl(&["daemon-reload"]).await?;
        }
        systemctl(&["enable", &timer]).await?;
        // `restart` rather than `start`: an already-active timer keeps the
        // elapse it computed from the old calendar until it is restarted.
        if changed {
            systemctl(&["restart", &timer]).await?;
        } else {
            systemctl(&["start", &timer]).await?;
        }
        Ok(())
    }

    /// Stop and remove the cluster's timer. The templates stay: other
    /// clusters use them, and an unused template costs nothing.
    ///
    /// Returns whether there was anything to remove.
    pub async fn remove(&self, cluster: &ClusterId) -> Result<bool> {
        if !self.is_installed(cluster) && !self.service_dropin(cluster).exists() {
            return Ok(false);
        }
        // Tolerated: the timer may never have been enabled if an earlier
        // install failed halfway, and the files still need to go.
        let _ = systemctl(&["disable", "--now", &Self::timer_name(cluster)]).await;
        for dropin in [self.timer_dropin(cluster), self.service_dropin(cluster)] {
            if let Some(dir) = dropin.parent()
                && dir.exists()
            {
                std::fs::remove_dir_all(dir).map_err(|e| {
                    Error::Schedule(format!("could not remove {}: {e}", dir.display()))
                })?;
            }
        }
        systemctl(&["daemon-reload"]).await?;
        Ok(true)
    }
}

fn render_service_template() -> String {
    format!(
        "# Managed by pgpod (ADR 08). Rewritten by `pgpod apply`; edits are lost.\n\
         #\n\
         # One template for every cluster. Each cluster's drop-in in\n\
         # pgpod-backup@<cluster>.service.d/ supplies ExecStart= and the\n\
         # environment, so this unit does nothing on its own.\n\
         \n\
         [Unit]\n\
         Description=pgpod scheduled backup of %i\n\
         Documentation=https://github.com/vagmi/pgpod/blob/main/adrs/08-disk-safety-and-scheduled-backups.md\n\
         Wants=podman.socket\n\
         After=podman.socket\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         Environment=PGPOD_LOG=info\n\
         # Past the backup's own deadline, so pgpod reports the timeout\n\
         # rather than being killed mid-sentence.\n\
         TimeoutStartSec={}\n\
         # The backup itself runs in a podman container outside this unit's\n\
         # cgroup, so these only keep the CLI waiting on it out of the way.\n\
         Nice=10\n\
         IOSchedulingClass=idle\n",
        BACKUP_WAIT_SECS + 600
    )
}

fn render_timer_template() -> String {
    format!(
        "# Managed by pgpod (ADR 08). Rewritten by `pgpod apply`; edits are lost.\n\
         #\n\
         # OnCalendar= comes from pgpod-backup@<cluster>.timer.d/, written from\n\
         # spec.backup.schedule.calendar.\n\
         \n\
         [Unit]\n\
         Description=pgpod scheduled backup of %i\n\
         \n\
         [Timer]\n\
         # A run missed while the host was down happens at the next boot.\n\
         Persistent=true\n\
         # So a host's clusters do not all start a backup in the same second.\n\
         RandomizedDelaySec={RANDOMIZED_DELAY_SECS}\n\
         \n\
         [Install]\n\
         WantedBy=timers.target\n"
    )
}

fn render_timer_dropin(schedule: &BackupSchedule) -> String {
    format!(
        "# Managed by pgpod from spec.backup.schedule. Edits are lost.\n\
         [Timer]\n\
         OnCalendar=\n\
         OnCalendar={}\n",
        escape_specifiers(schedule.calendar.trim())
    )
}

fn render_service_dropin(exe: &Path, env: &[(String, String)]) -> String {
    let mut out = String::from(
        "# Managed by pgpod: the binary and environment of the last `apply`.\n\
         [Service]\n",
    );
    for (k, v) in env {
        out.push_str(&format!("Environment={}\n", quote(&format!("{k}={v}"))));
    }
    out.push_str(&format!(
        "ExecStart=\nExecStart={} backup %i --scheduled --wait {BACKUP_WAIT_SECS}\n",
        quote(&exe.display().to_string())
    ));
    out
}

/// systemd expands `%` specifiers in most settings, so a literal one must
/// be doubled.
fn escape_specifiers(s: &str) -> String {
    s.replace('%', "%%")
}

/// A double-quoted unit-file word, with specifiers escaped.
fn quote(s: &str) -> String {
    format!(
        "\"{}\"",
        escape_specifiers(s)
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    )
}

fn write_if_changed(path: &Path, contents: &str) -> Result<bool> {
    if std::fs::read_to_string(path).is_ok_and(|c| c == contents) {
        return Ok(false);
    }
    let fail =
        |e: std::io::Error| Error::Schedule(format!("could not write {}: {e}", path.display()));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(fail)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, contents).map_err(fail)?;
    std::fs::rename(&tmp, path).map_err(fail)?;
    Ok(true)
}

/// `Next elapse: Thu 2026-10-02 02:00:00 UTC` from `systemd-analyze calendar`.
fn next_elapse(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .find_map(|l| l.trim().strip_prefix("Next elapse:"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

struct Output {
    success: bool,
    stdout: String,
    stderr: String,
}

async fn run(program: &str, args: &[&str]) -> Result<Output> {
    let out = tokio::process::Command::new(program)
        .args(args)
        .output()
        .await
        .map_err(|e| Error::Schedule(format!("could not run {program}: {e}")))?;
    Ok(Output {
        success: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

async fn systemctl(args: &[&str]) -> Result<()> {
    let mut argv = vec!["--user"];
    argv.extend_from_slice(args);
    let out = run("systemctl", &argv).await?;
    if !out.success {
        return Err(Error::Schedule(format!(
            "systemctl {} failed: {}",
            argv.join(" "),
            out.stderr.trim()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schedule(calendar: &str) -> BackupSchedule {
        BackupSchedule {
            calendar: calendar.to_string(),
            full_every: pgpod_core::HumanDuration::from_secs(7 * 24 * 3600),
        }
    }

    #[test]
    fn the_timer_dropin_resets_before_it_sets() {
        // Without the empty assignment a calendar change *adds* a second
        // OnCalendar= to the template's, and the old schedule keeps firing.
        let d = render_timer_dropin(&schedule("*-*-* 02:00:00"));
        assert!(
            d.contains("OnCalendar=\nOnCalendar=*-*-* 02:00:00\n"),
            "{d}"
        );
    }

    #[test]
    fn the_service_runs_the_binary_that_applied_it_with_its_environment() {
        let d = render_service_dropin(
            Path::new("/home/pg/bin/pgpod"),
            &[("PGPOD_HOME".into(), "/srv/pg 100%".into())],
        );
        assert!(
            d.contains("Environment=\"PGPOD_HOME=/srv/pg 100%%\"\n"),
            "spaces quoted and specifiers escaped: {d}"
        );
        assert!(
            d.contains("ExecStart=\nExecStart=\"/home/pg/bin/pgpod\" backup %i --scheduled --wait"),
            "{d}"
        );
    }

    #[test]
    fn the_templates_are_persistent_and_jittered_under_the_slack() {
        let t = render_timer_template();
        assert!(t.contains("Persistent=true"));
        assert!(t.contains("WantedBy=timers.target"));
        assert!(t.contains("RandomizedDelaySec=900\n"), "{t}");

        let s = render_service_template();
        assert!(s.contains("Type=oneshot"));
        assert!(
            !s.lines().any(|l| l.starts_with("ExecStart=")),
            "only the drop-in names a binary"
        );
    }

    #[test]
    fn next_elapse_is_read_from_systemd_analyze() {
        let out = "  Original form: daily\n\
                   Normalized form: *-*-* 00:00:00\n    \
                   Next elapse: Fri 2026-10-02 00:00:00 UTC\n       \
                   From now: 16h left\n";
        assert_eq!(
            next_elapse(out).as_deref(),
            Some("Fri 2026-10-02 00:00:00 UTC")
        );
        assert_eq!(next_elapse(""), None);
    }

    #[test]
    fn writes_report_whether_anything_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b.conf");
        assert!(write_if_changed(&path, "x").unwrap());
        assert!(!write_if_changed(&path, "x").unwrap());
        assert!(write_if_changed(&path, "y").unwrap());
    }

    #[test]
    fn units_are_named_by_cluster() {
        let units = ScheduleUnits::new("/u".into(), "/pgpod".into(), vec![]);
        let c = ClusterId::new("my-db".to_string()).unwrap();
        assert_eq!(ScheduleUnits::timer_name(&c), "pgpod-backup@my-db.timer");
        assert_eq!(
            units.timer_dropin(&c),
            Path::new("/u/pgpod-backup@my-db.timer.d/pgpod.conf")
        );
        assert!(!units.is_installed(&c));
    }
}
