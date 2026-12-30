//! POSIX crontab schedules and slot ticks.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};
use tracing::warn;

pub const BEGIN: &str = "# BEGIN XMESHD MANAGED";
pub const END: &str = "# END XMESHD MANAGED";
pub const STATUSES: [&str; 4] = ["dispatched", "skipped_busy", "disabled", "error"];

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CronSchedule {
    pub schedule_id: String,
    pub actor_id: String,
    pub channel_id: String,
    pub seat: Option<String>,
    pub cron_expr: String,
    pub prompt_text: String,
    pub require_quiet: bool,
    pub enabled: bool,
    pub created_at_utc: i64,
    pub updated_at_utc: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CronRun {
    pub schedule_id: String,
    pub slot: String,
    pub status: String,
    pub thread_id: Option<String>,
    pub executed_at_utc: i64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ScheduleBody {
    #[serde(default)]
    pub schedule_id: String,
    pub channel_id: String,
    #[serde(default)]
    pub seat: Option<String>,
    pub cron_expr: String,
    pub prompt_text: String,
    #[serde(default)]
    pub require_quiet: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize)]
pub struct TickBody {
    pub schedule_id: String,
    pub slot: String,
}

pub fn valid_status(status: &str) -> bool {
    STATUSES.contains(&status)
}

pub fn valid_seat(seat: &str) -> bool {
    crate::roles::parse_role(seat).is_some()
}

pub fn crontab_line(schedule: &CronSchedule) -> String {
    format!(
        "{} /usr/local/bin/xmeshd cron-tick --schedule-id {} --slot \"$(date -u +\\%Y-\\%m-\\%dT\\%H:\\%MZ)\"",
        schedule.cron_expr.trim(),
        schedule.schedule_id
    )
}

pub fn managed_block(schedules: &[CronSchedule]) -> String {
    let mut lines = vec![BEGIN.to_string()];
    for schedule in schedules.iter().filter(|row| row.enabled) {
        lines.push(crontab_line(schedule));
    }
    lines.push(END.to_string());
    lines.join("\n")
}

pub fn splice_crontab(existing: &str, block: &str) -> String {
    let mut out = Vec::new();
    let mut skipping = false;
    for line in existing.lines() {
        if line.trim() == BEGIN {
            skipping = true;
            continue;
        }
        if line.trim() == END {
            skipping = false;
            continue;
        }
        if !skipping {
            out.push(line.to_string());
        }
    }
    if !out.is_empty() && !out.last().is_some_and(|line| line.is_empty()) {
        out.push(String::new());
    }
    out.push(block.to_string());
    out.push(String::new());
    out.join("\n")
}

pub fn five_fields(expr: &str) -> bool {
    expr.split_whitespace().count() == 5
}

pub fn validate_expr(expr: &str) -> Result<()> {
    if !five_fields(expr) {
        bail!("cron_expr must have five fields");
    }
    let sample = format!("{expr} /usr/bin/true\n");
    let dir = std::env::temp_dir();
    let path = dir.join(format!("xmeshd-cron-{}.tab", crate::usage::fresh_id()));
    fs::write(&path, sample.as_bytes())?;
    let tested = Command::new("crontab").arg("-T").arg(&path).output();
    let _ = fs::remove_file(&path);
    match tested {
        Ok(out) if out.status.success() => Ok(()),
        Ok(_) => bail!("crontab rejected cron_expr"),
        Err(_) => {
            warn!("crontab is unavailable; accepted a five-field cron_expr");
            Ok(())
        }
    }
}

fn crontab_unusable(stderr: &str) -> bool {
    let text = stderr.to_ascii_lowercase();
    text.contains("not a directory")
        || text.contains("permission denied")
        || text.contains("must be privileged")
        || text.contains("fopen")
}

pub fn read_crontab() -> Result<String> {
    let out = Command::new("crontab").arg("-l").output();
    match out {
        Ok(done) if done.status.success() => Ok(String::from_utf8_lossy(&done.stdout).into_owned()),
        Ok(done) => {
            let err = String::from_utf8_lossy(&done.stderr);
            if crontab_unusable(&err) {
                warn!("crontab spool is not usable by this account; skip managed rewrite");
            }
            Ok(String::new())
        }
        Err(err) => {
            warn!("crontab is unavailable: {err}");
            Ok(String::new())
        }
    }
}

fn crontab_ready() -> bool {
    match Command::new("crontab").arg("-l").output() {
        Ok(done) if done.status.success() => true,
        Ok(done) => {
            let err = String::from_utf8_lossy(&done.stderr);
            if err.to_ascii_lowercase().contains("no crontab") {
                return true;
            }
            if crontab_unusable(&err) {
                warn!("crontab spool is not usable by this account; skip managed rewrite");
                return false;
            }
            true
        }
        Err(err) => {
            warn!("crontab is unavailable: {err}");
            false
        }
    }
}

pub fn install_crontab(text: &str) -> Result<()> {
    let mut child = Command::new("crontab")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("crontab")?;
    if let Some(stdin) = child.stdin.as_mut() {
        stdin.write_all(text.as_bytes())?;
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        bail!("crontab install failed: {}", err.trim());
    }
    Ok(())
}

pub fn rewrite_managed(schedules: &[CronSchedule]) -> Result<()> {
    if !crontab_ready() {
        return Ok(());
    }
    let existing = match read_crontab() {
        Ok(text) => text,
        Err(err) => {
            warn!("crontab read failed: {err}");
            return Ok(());
        }
    };
    let next = splice_crontab(&existing, &managed_block(schedules));
    if let Err(err) = install_crontab(&next) {
        warn!("crontab rewrite failed: {err}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> CronSchedule {
        CronSchedule {
            schedule_id: "abc".into(),
            actor_id: "node-a".into(),
            channel_id: "general".into(),
            seat: None,
            cron_expr: "0 3 * * *".into(),
            prompt_text: "audit".into(),
            require_quiet: false,
            enabled: true,
            created_at_utc: 1,
            updated_at_utc: 1,
        }
    }

    #[test]
    fn managed_line_names_the_schedule_and_utc_slot() {
        let line = crontab_line(&sample());
        assert!(line.starts_with("0 3 * * * /usr/local/bin/xmeshd cron-tick --schedule-id abc"));
        assert!(line.contains("--slot"));
        assert!(!line.contains("USER="));
    }

    #[test]
    fn splice_keeps_unmanaged_lines() {
        let existing = "MAILTO=root\n# BEGIN XMESHD MANAGED\nold\n# END XMESHD MANAGED\n";
        let next = splice_crontab(existing, &managed_block(&[sample()]));
        assert!(next.contains("MAILTO=root"));
        assert!(next.contains("--schedule-id abc"));
        assert!(!next.contains("\nold\n"));
    }

    #[test]
    fn spool_errors_are_unusable() {
        assert!(crontab_unusable(
            "'/var/spool/cron/crontabs' is not a directory, bailing out."
        ));
        assert!(!crontab_unusable("no crontab for xmeshd"));
    }

    #[test]
    fn status_and_seat_are_closed_sets() {
        assert!(valid_status("skipped_busy"));
        assert!(!valid_status("caught_up"));
        assert!(valid_seat("coder"));
        assert!(!valid_seat("planner"));
        assert!(five_fields("* * * * *"));
        assert!(!five_fields("* * *"));
    }
}
