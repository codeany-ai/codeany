//! Scheduled tasks: a prompt sent to an agent at a time, on an interval, or
//! on given days.
//!
//! A task lives on the device it was made on (`scheduled_tasks` in the
//! settings table) and that device's [`crate::hub::Hub`] runs it while
//! CodeAny is open; the agent itself may run on another device. Each run
//! either starts a thread or continues the one the task is bound to, by the
//! same path a typed message takes.
//!
//! A task belongs to the user or to a bot ([`Owner`]), so a bot's routines
//! are kept and listed apart from the user's own.

use std::path::PathBuf;

use chrono::{DateTime, Local, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::i18n::{t, tf};
use crate::threads::Thread;

/// Shorter intervals are raised to this.
pub const MIN_INTERVAL_SECS: u64 = 5 * 60;
/// A run found later than this was missed; the task's [`Missed`] says what then.
const MISSED_GRACE_SECS: i64 = 10 * 60;

/// The three ways to say when, as trig's jobs have them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A 5-field cron expression or a descriptor like `@daily`.
    Cron,
    /// One moment, RFC 3339.
    At,
    /// A fixed interval, as a Go duration (`30m`, `6h`), counted from the last run.
    Every,
}

/// When a task runs. The same shape as a trig job's schedule
/// (`{"kind", "expr", "timezone"}`), so a task can be registered there as it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    pub kind: Kind,
    pub expr: String,
    /// The IANA zone a cron expression is read in; empty is UTC.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub timezone: String,
}

/// What a schedule amounts to, for showing and editing it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Shape {
    /// At a time of day, on `weekdays` (0 is Monday); every day when empty.
    Daily { hour: u32, minute: u32, weekdays: Vec<u32> },
    Interval { every_secs: u64 },
    /// One time, at a Unix time in seconds.
    Once { at: i64 },
    /// Any other cron expression.
    Cron,
}

/// This device's time zone, by its IANA name.
pub fn local_timezone() -> String {
    iana_time_zone::get_timezone().unwrap_or_else(|_| "UTC".into())
}

fn cron_parser() -> croner::parser::CronParser {
    use croner::parser::{CronParser, Seconds, Year};
    CronParser::builder().seconds(Seconds::Disallowed).year(Year::Disallowed).build()
}

/// `90m` or `1h30m` as seconds: the hours, minutes and seconds of a Go duration.
fn parse_duration(text: &str) -> Option<u64> {
    let mut total = 0u64;
    let mut digits = String::new();
    let mut parts = 0;
    for c in text.trim().chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let unit = match c {
            'h' => 3600,
            'm' => 60,
            's' => 1,
            _ => return None,
        };
        total = total.checked_add(digits.parse::<u64>().ok()?.checked_mul(unit)?)?;
        digits.clear();
        parts += 1;
    }
    (digits.is_empty() && parts > 0).then_some(total)
}

impl Schedule {
    /// At `hour:minute` in this device's time zone, on `weekdays` (0 is
    /// Monday), or every day when there are none.
    pub fn daily(hour: u32, minute: u32, weekdays: &[u32]) -> Self {
        let mut days: Vec<u32> = weekdays.iter().copied().filter(|day| *day < 7).collect();
        days.sort_unstable();
        days.dedup();
        // Cron counts from Sunday.
        let days = match days.len() {
            0 | 7 => "*".to_string(),
            _ => days.iter().map(|day| ((day + 1) % 7).to_string()).collect::<Vec<_>>().join(","),
        };
        Self { kind: Kind::Cron, expr: format!("{minute} {hour} * * {days}"), timezone: local_timezone() }
    }

    pub fn every(secs: u64) -> Self {
        let expr = if secs % 3600 == 0 { format!("{}h", secs / 3600) } else { format!("{}m", (secs / 60).max(1)) };
        Self { kind: Kind::Every, expr, timezone: String::new() }
    }

    /// One time, at a Unix time in seconds.
    pub fn at(at: i64) -> Self {
        let expr = Local.timestamp_opt(at, 0).single().map(|time| time.to_rfc3339()).unwrap_or_default();
        Self { kind: Kind::At, expr, timezone: String::new() }
    }

    /// A cron expression, read in this device's time zone.
    pub fn cron(expr: &str) -> Self {
        Self { kind: Kind::Cron, expr: expr.trim().to_string(), timezone: local_timezone() }
    }

    /// Build and validate a schedule from user/agent input.
    ///
    /// - `every`: Go duration like `"5m"`, `"30m"`, `"2h"`, `"1h30m"` (minimum 5m).
    /// - `cron`: 5-field cron expression; empty/missing `timezone` defaults to local timezone.
    /// - `at`: RFC 3339 timestamp or local `"YYYY-MM-DD HH:MM"` / `"YYYY-MM-DD HH:MM:SS"`.
    pub fn parse(kind: Kind, expr: &str, timezone: Option<&str>) -> Result<Self, String> {
        let expr = expr.trim();
        if expr.is_empty() {
            return Err("schedule expression is required".into());
        }
        let schedule = match kind {
            Kind::Every => {
                let secs = parse_duration(expr)
                    .ok_or_else(|| "invalid interval (use a duration like 5m, 30m, 2h, 1h30m)".to_string())?;
                if secs < MIN_INTERVAL_SECS {
                    return Err(format!("minimum interval is {}m ({MIN_INTERVAL_SECS}s)", MIN_INTERVAL_SECS / 60));
                }
                Self { kind: Kind::Every, expr: expr.to_string(), timezone: String::new() }
            }
            Kind::Cron => {
                let tz = timezone
                    .map(str::trim)
                    .filter(|tz| !tz.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(local_timezone);
                Self { kind: Kind::Cron, expr: expr.to_string(), timezone: tz }
            }
            Kind::At => {
                if DateTime::parse_from_rfc3339(expr).is_ok() {
                    Self { kind: Kind::At, expr: expr.to_string(), timezone: String::new() }
                } else if let Some(ts) = parse_local_datetime(expr) {
                    Self::at(ts)
                } else {
                    return Err("invalid time (use RFC 3339 like 2026-12-03T09:00:00+08:00 or local YYYY-MM-DD HH:MM)".into());
                }
            }
        };
        if let Some(problem) = schedule.problem() {
            return Err(problem.to_string());
        }
        if kind == Kind::At && schedule.next_after(Local::now().timestamp()).is_none() {
            return Err("one-time schedule must be in the future".into());
        }
        Ok(schedule)
    }

    /// What is wrong with it, if anything.
    pub fn problem(&self) -> Option<&'static str> {
        match self.kind {
            Kind::Cron if cron_parser().parse(&self.expr).is_err() => Some("That is not a cron expression like 0 9 * * 1-5."),
            Kind::Cron if self.zone().is_none() => Some("The task's time zone is not known on this device."),
            Kind::At if DateTime::parse_from_rfc3339(&self.expr).is_err() => Some("Enter a date like 2026-12-01 and a time like 09:30."),
            Kind::Every if parse_duration(&self.expr).is_none() => Some("Enter how often as a whole number."),
            _ => None,
        }
    }

    fn zone(&self) -> Option<chrono_tz::Tz> {
        match self.timezone.trim() {
            "" => Some(chrono_tz::UTC),
            name => name.parse().ok(),
        }
    }

    /// The first run after `from`, both Unix times in seconds.
    pub fn next_after(&self, from: i64) -> Option<i64> {
        match self.kind {
            Kind::At => {
                let at = DateTime::parse_from_rfc3339(&self.expr).ok()?.timestamp();
                (at > from).then_some(at)
            }
            Kind::Every => Some(from + parse_duration(&self.expr)?.max(MIN_INTERVAL_SECS) as i64),
            Kind::Cron => {
                let from = Utc.timestamp_opt(from, 0).single()?.with_timezone(&self.zone()?);
                let next = cron_parser().parse(&self.expr).ok()?.find_next_occurrence(&from, false).ok()?;
                Some(next.timestamp())
            }
        }
    }

    pub fn shape(&self) -> Shape {
        match self.kind {
            Kind::At => match DateTime::parse_from_rfc3339(&self.expr) {
                Ok(at) => Shape::Once { at: at.timestamp() },
                Err(_) => Shape::Cron,
            },
            Kind::Every => Shape::Interval { every_secs: parse_duration(&self.expr).unwrap_or(MIN_INTERVAL_SECS) },
            Kind::Cron => {
                let fields: Vec<&str> = self.expr.split_whitespace().collect();
                let [minute, hour, "*", "*", days] = fields[..] else { return Shape::Cron };
                let (Ok(minute), Ok(hour)) = (minute.parse::<u32>(), hour.parse::<u32>()) else { return Shape::Cron };
                let weekdays: Option<Vec<u32>> = match days {
                    "*" => Some(Vec::new()),
                    // Back to Monday first; 0 and 7 are both Sunday.
                    list => list.split(',').map(|day| day.parse::<u32>().ok().filter(|d| *d <= 7).map(|d| (d + 6) % 7)).collect(),
                };
                match weekdays {
                    Some(mut weekdays) if hour < 24 && minute < 60 => {
                        weekdays.sort_unstable();
                        weekdays.dedup();
                        Shape::Daily { hour, minute, weekdays }
                    }
                    _ => Shape::Cron,
                }
            }
        }
    }

    /// "Daily at 02:30", "Mon, Thu at 15:00", "Every 2 hours", "Once on 2026-12-01 09:00".
    pub fn label(&self) -> String {
        match self.shape() {
            Shape::Cron => self.expr.clone(),
            Shape::Once { at } => match Local.timestamp_opt(at, 0).single() {
                Some(time) => tf("Once on {time}", &[("time", time.format("%Y-%m-%d %H:%M").to_string())]),
                None => t("Once").to_string(),
            },
            Shape::Interval { every_secs } => {
                let (n, unit) = interval_parts(every_secs);
                let key = match (unit, n == 1) {
                    (IntervalUnit::Minutes, _) => "Every {n} minutes",
                    (IntervalUnit::Hours, true) => "Every hour",
                    (IntervalUnit::Hours, false) => "Every {n} hours",
                    (IntervalUnit::Days, true) => "Every day",
                    (IntervalUnit::Days, false) => "Every {n} days",
                };
                tf(key, &[("n", n.to_string())])
            }
            Shape::Daily { hour, minute, weekdays } => {
                let time = format!("{hour:02}:{minute:02}");
                if weekdays.is_empty() || weekdays.len() == 7 {
                    tf("Daily at {time}", &[("time", time)])
                } else if weekdays == [0, 1, 2, 3, 4] {
                    tf("Weekdays at {time}", &[("time", time)])
                } else {
                    let names: Vec<&str> = weekdays.iter().map(|d| t(WEEKDAYS[*d as usize])).collect();
                    tf("{days} at {time}", &[("days", names.join(", ")), ("time", time)])
                }
            }
        }
    }
}

/// What happens to a run whose time passed while nothing was there to
/// start it; trig's `missed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Missed {
    /// It runs once, late.
    Once,
    /// It is skipped.
    Skip,
}

impl Missed {
    /// A time of day that has passed is not worth running late; a one-time
    /// run or an interval is.
    pub fn default_for(schedule: &Schedule) -> Self {
        match schedule.kind {
            Kind::Cron => Missed::Skip,
            Kind::At | Kind::Every => Missed::Once,
        }
    }
}

/// Short weekday names, Monday first.
pub const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntervalUnit {
    Minutes,
    Hours,
    Days,
}

impl IntervalUnit {
    pub const ALL: [IntervalUnit; 3] = [IntervalUnit::Minutes, IntervalUnit::Hours, IntervalUnit::Days];

    pub fn secs(self) -> u64 {
        match self {
            IntervalUnit::Minutes => 60,
            IntervalUnit::Hours => 3600,
            IntervalUnit::Days => 86_400,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            IntervalUnit::Minutes => "minutes",
            IntervalUnit::Hours => "hours",
            IntervalUnit::Days => "days",
        }
    }
}

/// An interval as a count of its largest whole unit.
pub fn interval_parts(every_secs: u64) -> (u64, IntervalUnit) {
    for unit in [IntervalUnit::Days, IntervalUnit::Hours] {
        if every_secs >= unit.secs() && every_secs % unit.secs() == 0 {
            return (every_secs / unit.secs(), unit);
        }
    }
    ((every_secs / 60).max(1), IntervalUnit::Minutes)
}

/// `"9:05"` or `"09:05"` as hour and minute.
pub fn parse_time(text: &str) -> Option<(u32, u32)> {
    let (hour, minute) = text.trim().split_once(':')?;
    if minute.len() != 2 {
        return None;
    }
    let (hour, minute) = (hour.parse::<u32>().ok()?, minute.parse::<u32>().ok()?);
    (hour < 24 && minute < 60).then_some((hour, minute))
}

/// A local `"2026-12-01"` date and `"09:00"` time as a Unix time.
pub fn parse_local(date: &str, time: &str) -> Option<i64> {
    let date = NaiveDate::parse_from_str(date.trim(), "%Y-%m-%d").ok()?;
    let (hour, minute) = parse_time(time)?;
    Local.from_local_datetime(&date.and_hms_opt(hour, minute, 0)?).earliest().map(|at| at.timestamp())
}

/// A local `"YYYY-MM-DD HH:MM"`, `"YYYY-MM-DDTHH:MM"`, or `"YYYY-MM-DD HH:MM:SS"` as a Unix time.
fn parse_local_datetime(text: &str) -> Option<i64> {
    let text = text.trim();
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(text, fmt) {
            return Local.from_local_datetime(&naive).earliest().map(|at| at.timestamp());
        }
    }
    None
}

/// Format a Unix timestamp in this device's local timezone as RFC 3339.
pub fn format_local_rfc3339(ts: i64) -> Option<String> {
    Local.timestamp_opt(ts, 0).single().map(|at| at.to_rfc3339())
}

/// Who a task belongs to.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum Owner {
    /// The person using this CodeAny.
    #[default]
    User,
    /// A bot, by its id: one of the routines it keeps for itself.
    Bot(String),
}

impl Owner {
    fn is_user(&self) -> bool {
        *self == Owner::User
    }
}

/// Where a run's prompt goes, and so where its work shows: in the thread,
/// or the chat, that it is sent to, as a message the task wrote.
/// (`thread` holds the id of where it goes, whatever kind.)
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "thread", rename_all = "snake_case")]
pub enum Target {
    /// A thread of its own for every run, as [`RunContext`] says.
    #[default]
    NewThread,
    /// The same thread every time, continuing its conversation (or, with
    /// [`ScheduledTask::fresh`], in a new session each run).
    Thread(u64),
    /// A bot's chat, by the bot's id: it answers there as it is now set up.
    Bot(String),
    /// A group's chat, by the group's id: its bots answer as its rules say.
    Group(String),
}

/// What a new thread of a task starts with: the choices under the composer.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RunContext {
    /// The device the agent runs on; `None` is this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default)]
    pub agent: String,
    #[serde(default)]
    pub access: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Work in a new worktree of the project, not in the project itself.
    #[serde(default)]
    pub worktree: bool,
    /// Work in this worktree every run, going on with what is there,
    /// instead of the project or a new one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reuse_worktree: Option<crate::threads::Worktree>,
    /// The branch the worktree starts from, or the project is switched to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_branch: Option<String>,
}

impl RunContext {
    /// A thread's own choices, for a task that continues it.
    pub fn of_thread(thread: &Thread) -> Self {
        Self {
            machine: thread.machine.clone(),
            machine_name: thread.machine_name.clone(),
            project: thread.project.clone(),
            workspace: thread.workspace.clone(),
            agent: thread.agent.clone(),
            access: thread.access.clone(),
            model: thread.model.clone(),
            effort: thread.effort.clone(),
            worktree: false,
            reuse_worktree: None,
            start_branch: None,
        }
    }
}

/// How a task's last run went.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    #[default]
    Never,
    Running,
    Succeeded,
    Failed,
    /// Skipped: CodeAny was not running at its time.
    Missed,
}

impl RunStatus {
    /// As it is written in a run's record.
    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Never => "never",
            RunStatus::Running => "running",
            RunStatus::Succeeded => "succeeded",
            RunStatus::Failed => "failed",
            RunStatus::Missed => "missed",
        }
    }

    pub fn label(self) -> Option<&'static str> {
        match self {
            RunStatus::Never => None,
            RunStatus::Running => Some("Running"),
            RunStatus::Succeeded => Some("Succeeded"),
            RunStatus::Failed => Some("Failed"),
            RunStatus::Missed => Some("Missed"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScheduledTask {
    pub id: String,
    pub title: String,
    pub prompt: String,
    pub enabled: bool,
    pub schedule: Schedule,
    pub missed: Missed,
    #[serde(default, skip_serializing_if = "Owner::is_user")]
    pub owner: Owner,
    #[serde(default)]
    pub target: Target,
    /// Each run starts afresh where it goes: a new session of the thread
    /// (shown in it, but not remembering it), a new topic of the bot's chat.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fresh: bool,
    #[serde(default)]
    pub context: RunContext,
    #[serde(default)]
    pub created_at: i64,
    /// The device that owns and schedules this task; `None` is this device.
    /// Mirrored remote tasks live only in memory while their device is connected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// The next run, while enabled and one is due some time.
    #[serde(default)]
    pub next_run_at: Option<i64>,
    #[serde(default)]
    pub last_run_at: Option<i64>,
    #[serde(default)]
    pub last_status: RunStatus,
    #[serde(default)]
    pub last_error: Option<String>,
    /// The thread of the last run.
    #[serde(default)]
    pub last_thread: Option<u64>,
    #[serde(default)]
    pub run_count: u64,
}

impl ScheduledTask {
    pub fn new(title: String, prompt: String, schedule: Schedule, target: Target, context: RunContext) -> Self {
        let fresh = matches!(target, Target::Bot(_));
        let mut task = Self {
            id: crate::ids::new(crate::ids::TASK),
            title,
            prompt,
            enabled: true,
            missed: Missed::default_for(&schedule),
            schedule,
            owner: Owner::User,
            target,
            fresh,
            context,
            created_at: Local::now().timestamp(),
            device: None,
            next_run_at: None,
            last_run_at: None,
            last_status: RunStatus::Never,
            last_error: None,
            last_thread: None,
            run_count: 0,
        };
        task.reschedule(Local::now().timestamp());
        task
    }

    /// Set the next run from `now`: none while paused or when a one-time
    /// task's time has passed.
    pub fn reschedule(&mut self, now: i64) {
        self.next_run_at = if self.enabled { self.schedule.next_after(now) } else { None };
    }

    /// Whether it shows among a thread's tasks: bound to it (or to its bot,
    /// or its group, when it is their chat), or the thread is one of its runs.
    pub fn concerns(&self, thread: &Thread) -> bool {
        let same_device = match (&self.device, &thread.machine) {
            (None, machine) => crate::threads::kept_here(machine.as_deref()),
            (Some(device), Some(machine)) => device == machine,
            (Some(_), None) => false,
        };
        if !same_device {
            return false;
        }
        let goes_there = match &self.target {
            Target::NewThread => false,
            Target::Thread(id) => *id == thread.id,
            Target::Bot(bot) => thread.is_bot_chat() && thread.bot.as_deref() == Some(bot.as_str()),
            Target::Group(group) => thread.is_group_chat() && thread.group.as_ref().and_then(|c| c.group.as_deref()) == Some(group.as_str()),
        };
        goes_there || thread.task.as_deref() == Some(self.id.as_str())
    }

    /// "Daily at 02:30 · Next run in 12h".
    pub fn summary(&self, now: i64) -> String {
        let schedule = self.schedule.label();
        match self.next_run_at {
            Some(next) if self.enabled => {
                format!("{schedule} · {}", tf("Next run {when}", &[("when", until(next - now))]))
            }
            _ if !self.enabled => format!("{schedule} · {}", t("Paused")),
            _ => schedule,
        }
    }

    /// JSON representation for CLI and MCP callers, with human-readable local times.
    pub fn view(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "title": self.title,
            "prompt": self.prompt,
            "enabled": self.enabled,
            "schedule": self.schedule,
            "schedule_label": self.schedule.label(),
            "missed": self.missed,
            "owner": self.owner,
            "target": self.target,
            "fresh": self.fresh,
            "context": self.context,
            "created_at": self.created_at,
            "next_run_at": self.next_run_at,
            "next_run_local": self.next_run_at.and_then(format_local_rfc3339),
            "last_run_at": self.last_run_at,
            "last_run_local": self.last_run_at.and_then(format_local_rfc3339),
            "last_status": self.last_status,
            "last_error": self.last_error,
            "last_thread": self.last_thread,
            "run_count": self.run_count,
        })
    }
}

/// "in 51m", "in 12h", "in 4d"; "soon" when due.
fn until(secs: i64) -> String {
    let n = |value: i64| value.to_string();
    if secs < 60 {
        t("soon").to_string()
    } else if secs < 3600 {
        tf("in {n}m", &[("n", n(secs / 60))])
    } else if secs < 48 * 3600 {
        tf("in {n}h", &[("n", n(secs / 3600))])
    } else {
        tf("in {n}d", &[("n", n(secs / 86_400))])
    }
}

/// What to do about a task at `now`.
#[derive(Debug, PartialEq, Eq)]
pub enum Due {
    No,
    Run,
    /// Its time passed while CodeAny was not running: skip to the next.
    Missed,
}

pub fn due(task: &ScheduledTask, now: i64) -> Due {
    let Some(next) = task.next_run_at.filter(|next| task.enabled && *next <= now) else {
        return Due::No;
    };
    if task.last_status == RunStatus::Running {
        // The run before is still going; this time is dealt with when it ends.
        Due::No
    } else if task.missed == Missed::Skip && now - next > MISSED_GRACE_SECS {
        Due::Missed
    } else {
        Due::Run
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_read_as_they_were_written_and_from_before() {
        for target in [Target::NewThread, Target::Thread(5), Target::Bot("bot_1".into()), Target::Group("grp_1".into())] {
            let json = serde_json::to_string(&target).unwrap();
            assert_eq!(serde_json::from_str::<Target>(&json).unwrap(), target);
        }
        // As tasks were saved before bots and groups.
        assert_eq!(serde_json::from_str::<Target>(r#"{"kind":"thread","thread":5}"#).unwrap(), Target::Thread(5));
        assert_eq!(serde_json::from_str::<Target>(r#"{"kind":"new_thread"}"#).unwrap(), Target::NewThread);
    }

    #[test]
    fn a_task_shows_in_the_chat_it_talks_to() {
        let context = RunContext { agent: "claude".into(), access: "edit".into(), ..Default::default() };
        let schedule = Schedule::daily(9, 0, &[]);
        let mut bot_chat = Thread::new(None, "claude".into(), "edit".into());
        bot_chat.bot = Some("bot_1".into());
        bot_chat.group = Some(crate::bots::Chat { bots: vec!["bot_1".into()], ..Default::default() });
        let mut group_chat = Thread::new(None, String::new(), "edit".into());
        group_chat.group = Some(crate::bots::Chat { group: Some("grp_1".into()), ..Default::default() });
        let to_bot = ScheduledTask::new("a".into(), "p".into(), schedule.clone(), Target::Bot("bot_1".into()), context.clone());
        let to_group = ScheduledTask::new("b".into(), "p".into(), schedule, Target::Group("grp_1".into()), context);
        assert!(to_bot.fresh, "bot tasks should default to starting a new topic each run");
        assert!(!to_group.fresh);
        assert!(to_bot.concerns(&bot_chat) && !to_bot.concerns(&group_chat));
        assert!(to_group.concerns(&group_chat) && !to_group.concerns(&bot_chat));
    }

    fn at(text: &str) -> i64 {
        DateTime::parse_from_rfc3339(text).unwrap().timestamp()
    }

    fn in_shanghai(mut schedule: Schedule) -> Schedule {
        schedule.timezone = "Asia/Shanghai".into();
        schedule
    }

    fn task(schedule: Schedule) -> ScheduledTask {
        ScheduledTask::new("t".into(), "p".into(), schedule, Target::NewThread, RunContext::default())
    }

    #[test]
    fn daily_runs_today_or_tomorrow() {
        let daily = in_shanghai(Schedule::daily(2, 30, &[]));
        assert_eq!(daily.expr, "30 2 * * *");
        // 2026-11-30 is a Monday.
        assert_eq!(daily.next_after(at("2026-11-30T01:00:00+08:00")), Some(at("2026-11-30T02:30:00+08:00")));
        assert_eq!(daily.next_after(at("2026-11-30T02:30:00+08:00")), Some(at("2026-12-01T02:30:00+08:00")));
    }

    #[test]
    fn weekdays_pick_the_next_listed_day() {
        // Thursdays; from a Monday, and from the Thursday after its time.
        let weekly = in_shanghai(Schedule::daily(15, 0, &[3]));
        assert_eq!(weekly.expr, "0 15 * * 4");
        assert_eq!(weekly.next_after(at("2026-11-30T16:00:00+08:00")), Some(at("2026-12-03T15:00:00+08:00")));
        assert_eq!(weekly.next_after(at("2026-12-03T15:00:01+08:00")), Some(at("2026-12-10T15:00:00+08:00")));
        // Sunday is cron's 0, and the editor reads it back as its last day.
        let weekend = Schedule::daily(9, 5, &[6, 5]);
        assert_eq!(weekend.expr, "5 9 * * 6,0");
        assert_eq!(weekend.shape(), Shape::Daily { hour: 9, minute: 5, weekdays: vec![5, 6] });
    }

    #[test]
    fn a_cron_expression_runs_in_its_time_zone() {
        // The first of the month at 09:00 in New York is 22:00 in Shanghai.
        let monthly = Schedule { kind: Kind::Cron, expr: "0 9 1 * *".into(), timezone: "America/New_York".into() };
        assert_eq!(monthly.problem(), None);
        assert_eq!(monthly.shape(), Shape::Cron);
        assert_eq!(monthly.next_after(at("2026-11-30T12:00:00+08:00")), Some(at("2026-12-01T22:00:00+08:00")));
        // Neither seconds nor nonsense is taken, and a zone must be one.
        assert!(Schedule::cron("* * * * * *").problem().is_some());
        assert!(Schedule::cron("every day").problem().is_some());
        assert!(Schedule { timezone: "Mars/Olympus".into(), ..monthly }.problem().is_some());
    }

    #[test]
    fn intervals_have_a_floor_and_once_ends() {
        let from = at("2026-11-30T00:00:00+00:00");
        assert_eq!(Schedule::every(7200).expr, "2h");
        assert_eq!(Schedule::every(5400).expr, "90m");
        assert_eq!(Schedule::every(7200).next_after(from), Some(from + 7200));
        assert_eq!(Schedule::every(60).next_after(from), Some(from + MIN_INTERVAL_SECS as i64));
        assert_eq!(Schedule { kind: Kind::Every, expr: "1h30m".into(), timezone: String::new() }.shape(), Shape::Interval { every_secs: 5400 });
        assert_eq!(Schedule::at(from + 60).next_after(from), Some(from + 60));
        assert_eq!(Schedule::at(from).next_after(from), None);
        assert_eq!(Schedule::at(from).shape(), Shape::Once { at: from });
    }

    #[test]
    fn a_missed_run_follows_the_policy() {
        let mut daily = task(Schedule::daily(9, 0, &[]));
        assert_eq!(daily.missed, Missed::Skip);
        daily.next_run_at = Some(1_000);
        assert_eq!(due(&daily, 999), Due::No);
        assert_eq!(due(&daily, 1_000 + 60), Due::Run);
        assert_eq!(due(&daily, 1_000 + MISSED_GRACE_SECS + 1), Due::Missed);
        daily.missed = Missed::Once;
        assert_eq!(due(&daily, 1_000 + MISSED_GRACE_SECS + 1), Due::Run);

        let mut once = task(Schedule::at(1_000));
        assert_eq!(once.missed, Missed::Once);
        once.next_run_at = Some(1_000);
        assert_eq!(due(&once, 1_000_000), Due::Run);

        // Neither a paused task nor one still running starts again.
        once.last_status = RunStatus::Running;
        assert_eq!(due(&once, 1_000_000), Due::No);
        daily.enabled = false;
        assert_eq!(due(&daily, 1_000 + 60), Due::No);
    }

    #[test]
    fn parses_what_the_editor_takes() {
        assert_eq!(parse_time("9:05"), Some((9, 5)));
        assert_eq!(parse_time("23:59"), Some((23, 59)));
        assert_eq!(parse_time("24:00"), None);
        assert_eq!(parse_time("9:5"), None);
        assert!(parse_local("2026-12-01", "09:00").is_some());
        assert!(parse_local("2026-13-01", "09:00").is_none());
        assert_eq!(interval_parts(7200), (2, IntervalUnit::Hours));
        assert_eq!(interval_parts(172_800), (2, IntervalUnit::Days));
        assert_eq!(interval_parts(5400), (90, IntervalUnit::Minutes));
    }

    #[test]
    fn a_task_is_written_as_trig_reads_a_job() {
        let mut bound = task(in_shanghai(Schedule::daily(9, 0, &[0, 4])));
        bound.target = Target::Thread(42);
        bound.owner = Owner::Bot("grok".into());
        let value = serde_json::to_value(&bound).unwrap();
        assert_eq!(value["schedule"], serde_json::json!({ "kind": "cron", "expr": "0 9 * * 1,5", "timezone": "Asia/Shanghai" }));
        assert_eq!(value["missed"], "skip");
        assert_eq!(serde_json::from_value::<ScheduledTask>(value).unwrap(), bound);
        // The user's own tasks say nothing about an owner.
        let own = serde_json::to_value(task(Schedule::every(600))).unwrap();
        assert_eq!(own["schedule"], serde_json::json!({ "kind": "every", "expr": "10m" }));
        assert!(own.get("owner").is_none());
        assert_eq!(serde_json::from_value::<ScheduledTask>(own).unwrap().owner, Owner::User);
    }

    #[test]
    fn schedule_parse_validates_and_normalizes_inputs() {
        let every = Schedule::parse(Kind::Every, "5m", None).unwrap();
        assert_eq!(every.expr, "5m");
        assert!(Schedule::parse(Kind::Every, "1m", None).is_err());
        assert!(Schedule::parse(Kind::Every, "nonsense", None).is_err());

        let cron = Schedule::parse(Kind::Cron, "0 9 * * 1-5", None).unwrap();
        assert_eq!(cron.expr, "0 9 * * 1-5");
        assert!(!cron.timezone.is_empty());

        let cron_tz = Schedule::parse(Kind::Cron, "0 9 * * *", Some("Asia/Shanghai")).unwrap();
        assert_eq!(cron_tz.timezone, "Asia/Shanghai");
        assert!(Schedule::parse(Kind::Cron, "bad cron", None).is_err());

        let future = Local::now() + chrono::Duration::hours(2);
        let at_local = Schedule::parse(Kind::At, &future.format("%Y-%m-%d %H:%M").to_string(), None).unwrap();
        assert_eq!(at_local.kind, Kind::At);
        assert!(Schedule::parse(Kind::At, "2020-01-01 09:00", None).is_err());
    }

    #[test]
    fn remote_task_views_deserialize_and_match_only_their_devices_threads() {
        // Simulates an older remote device's `tasks.list` response that omits `context` and `created_at`.
        let legacy_view = serde_json::json!({
            "id": "task_remote_1",
            "title": "Tell a joke every 5m",
            "prompt": "Tell me a joke",
            "enabled": true,
            "schedule": { "kind": "every", "expr": "5m" },
            "missed": "once",
            "target": { "kind": "thread", "thread": 77 },
            "fresh": false,
            "next_run_at": 1_800_000_000i64,
            "last_status": "never",
            "run_count": 0
        });
        let mut remote_task: ScheduledTask = serde_json::from_value(legacy_view).unwrap();
        remote_task.device = Some("mini".into());
        remote_task.context.machine = Some("mini".into());

        let mut mini_thread = Thread::new(None, "antigravity".into(), "full".into());
        mini_thread.id = 77;
        mini_thread.machine = Some("mini".into());
        assert!(remote_task.concerns(&mini_thread));

        // Same numeric thread id on local or another device must not match.
        let mut local_thread = Thread::new(None, "antigravity".into(), "full".into());
        local_thread.id = 77;
        assert!(!remote_task.concerns(&local_thread));

        let mut alius_thread = Thread::new(None, "antigravity".into(), "full".into());
        alius_thread.id = 77;
        alius_thread.machine = Some("alius".into());
        assert!(!remote_task.concerns(&alius_thread));
    }
}
