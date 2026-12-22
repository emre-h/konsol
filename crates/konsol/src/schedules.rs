//! When scheduled tasks run. Times are the computer's local time.

use std::path::Path;

use chrono::{DateTime, Datelike, Duration, Local, NaiveDateTime, TimeZone, Weekday};
use serde::{Deserialize, Serialize};

/// A run that was due while Konsol was closed is made up for only this long.
const CATCH_UP_MINUTES: i64 = 60;
const HISTORY: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScheduleRun {
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Schedule {
    pub id: String,
    pub title: String,
    pub agent: String,
    pub prompt: String,
    pub cwd: String,
    /// `every 2h`, `daily 09:00`, `weekdays 09:00`, `mon,thu 18:30`,
    /// `once 2026-12-24 09:00` or five cron fields.
    pub when: String,
    #[serde(default)]
    pub worktree: bool,
    pub enabled: bool,
    /// Unix time of the next run; `None` once a `once` schedule ran.
    #[serde(default)]
    pub next_run: Option<i64>,
    #[serde(default)]
    pub history: Vec<ScheduleRun>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Due {
    No,
    Run,
    /// Too late to make up for; go on with the next time.
    Missed,
}

impl Schedule {
    pub fn due(&self, now: DateTime<Local>) -> Due {
        match self.next_run {
            Some(at) if self.enabled && at <= now.timestamp() => {
                if now.timestamp() - at <= CATCH_UP_MINUTES * 60 {
                    Due::Run
                } else {
                    Due::Missed
                }
            }
            _ => Due::No,
        }
    }

    /// Plan the next run after `now`. Runs that were skipped are not repeated.
    pub fn plan(&mut self, now: DateTime<Local>) {
        self.next_run = When::parse(&self.when)
            .ok()
            .and_then(|w| w.next_after(now))
            .map(|t| t.timestamp());
        if self.next_run.is_none() {
            self.enabled = false;
        }
    }

    pub fn record(&mut self, now: DateTime<Local>, task: Option<String>, note: &str) {
        self.history.push(ScheduleRun {
            at: now.format("%Y-%m-%d %H:%M").to_string(),
            task,
            note: note.to_string(),
        });
        let excess = self.history.len().saturating_sub(HISTORY);
        self.history.drain(..excess);
    }

    pub fn next_label(&self) -> String {
        match self
            .next_run
            .and_then(|t| Local.timestamp_opt(t, 0).single())
        {
            Some(at) if self.enabled => format!("next {}", at.format("%a %d %b %H:%M")),
            _ => "off".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum When {
    Every(Duration),
    Once(NaiveDateTime),
    Fields(Box<Cron>),
}

/// Allowed values of the five cron fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cron {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    /// With both day fields restricted, cron runs when either matches.
    either_day: bool,
}

impl When {
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim().to_ascii_lowercase();
        let words: Vec<&str> = text.split_whitespace().collect();
        let help = "Use: every 2h · daily 09:00 · weekdays 09:00 · mon,thu 18:30 · once 2026-12-24 09:00 · or 5 cron fields";
        match words[..] {
            ["every", span] => {
                let number = span.trim_end_matches(|c: char| !c.is_ascii_digit());
                let n: i64 = number.parse().map_err(|_| help.to_string())?;
                let span = match &span[number.len()..] {
                    "m" => Duration::try_minutes(n),
                    "h" => Duration::try_hours(n),
                    "d" => Duration::try_days(n),
                    _ => None,
                }
                .ok_or(help)?;
                if span < Duration::minutes(5) || span > Duration::days(366) {
                    return Err("Choose at least 5 minutes and at most a year".into());
                }
                Ok(Self::Every(span))
            }
            ["once", date, time] => {
                NaiveDateTime::parse_from_str(&format!("{date} {time}"), "%Y-%m-%d %H:%M")
                    .map(Self::Once)
                    .map_err(|_| help.to_string())
            }
            [days, time] => {
                let (hour, minute) = time
                    .split_once(':')
                    .and_then(|(h, m)| Some((h.parse::<u32>().ok()?, m.parse::<u32>().ok()?)))
                    .filter(|(h, m)| *h < 24 && *m < 60)
                    .ok_or(help)?;
                let days = match days {
                    "daily" => "*",
                    "weekdays" => "mon-fri",
                    other if other.starts_with(|c: char| c.is_ascii_alphabetic()) => other,
                    _ => return Err(help.into()),
                };
                Cron::parse([&minute.to_string(), &hour.to_string(), "*", "*", days])
                    .map(|c| Self::Fields(Box::new(c)))
            }
            [a, b, c, d, e] => Cron::parse([a, b, c, d, e]).map(|c| Self::Fields(Box::new(c))),
            _ => Err(help.into()),
        }
    }

    pub fn next_after(&self, now: DateTime<Local>) -> Option<DateTime<Local>> {
        match self {
            Self::Every(span) => now.checked_add_signed(*span),
            Self::Once(at) => Local
                .from_local_datetime(at)
                .earliest()
                .filter(|at| *at > now),
            Self::Fields(cron) => cron.next_after(now),
        }
    }
}

fn weekday_number(name: &str) -> Option<u32> {
    name.parse::<Weekday>()
        .ok()
        .map(|d| d.num_days_from_sunday())
}

fn field(text: &str, min: u32, max: u32, weekdays: bool) -> Result<u64, String> {
    let bad = || format!("'{text}' is not a valid time field");
    let value = |s: &str| -> Result<u32, String> {
        let n = match weekday_number(s).filter(|_| weekdays) {
            Some(n) => n,
            None => s.parse().map_err(|_| bad())?,
        };
        if (min..=max).contains(&n) {
            Ok(n)
        } else {
            Err(bad())
        }
    };
    let mut set = 0u64;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, step.parse::<usize>().map_err(|_| bad())?),
            None => (part, 1),
        };
        if step == 0 {
            return Err(bad());
        }
        let (from, to) = match range.split_once('-') {
            _ if range == "*" => (min, max),
            Some((a, b)) => (value(a)?, value(b)?),
            None if part.contains('/') => (value(range)?, max),
            None => (value(range)?, value(range)?),
        };
        if from > to {
            return Err(bad());
        }
        for n in (from..=to).step_by(step) {
            set |= 1 << n;
        }
    }
    Ok(set)
}

impl Cron {
    fn parse(fields: [&str; 5]) -> Result<Self, String> {
        let mut weekdays = field(fields[4], 0, 7, true)?;
        // 7 is another name for Sunday.
        weekdays |= weekdays >> 7 & 1;
        Ok(Self {
            minutes: field(fields[0], 0, 59, false)?,
            hours: field(fields[1], 0, 23, false)?,
            days: field(fields[2], 1, 31, false)?,
            months: field(fields[3], 1, 12, false)?,
            weekdays,
            either_day: !fields[2].starts_with('*') && !fields[4].starts_with('*'),
        })
    }

    fn next_after(&self, now: DateTime<Local>) -> Option<DateTime<Local>> {
        let has = |set: u64, n: u32| set >> n & 1 == 1;
        let mut date = now.date_naive();
        // Eight years reach every 29 February.
        for _ in 0..366 * 8 {
            let day = has(self.days, date.day());
            let weekday = has(self.weekdays, date.weekday().num_days_from_sunday());
            let fits = if self.either_day {
                day || weekday
            } else {
                day && weekday
            };
            if fits && has(self.months, date.month()) {
                for minute in 0..24 * 60 {
                    let (h, m) = (minute / 60, minute % 60);
                    if !has(self.hours, h) || !has(self.minutes, m) {
                        continue;
                    }
                    // A time that a clock change leaves out has no value here.
                    let at = date
                        .and_hms_opt(h, m, 0)
                        .and_then(|t| Local.from_local_datetime(&t).earliest());
                    if let Some(at) = at.filter(|at| *at > now) {
                        return Some(at);
                    }
                }
            }
            date = date.succ_opt()?;
        }
        None
    }
}

pub(crate) fn load(path: &Path) -> Vec<Schedule> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    if text.is_empty() {
        return Vec::new();
    }
    serde_json::from_str(&text).unwrap_or_else(|err| {
        tracing::warn!("cannot read {}: {err}", path.display());
        let _ = std::fs::rename(path, path.with_extension("json.unreadable"));
        Vec::new()
    })
}

/// Change the saved schedules. The lock file makes sure that two running
/// Konsol instances never start the same run.
pub(crate) fn update<T>(
    path: &Path,
    change: impl FnOnce(&mut Vec<Schedule>) -> T,
) -> std::io::Result<(T, Vec<Schedule>)> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let lock = path.with_extension("lock");
    let abandoned = std::fs::metadata(&lock)
        .and_then(|m| m.modified())
        .is_ok_and(|t| t.elapsed().is_ok_and(|age| age.as_secs() > 30));
    if abandoned {
        let _ = std::fs::remove_file(&lock);
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)?;
    let mut list = load(path);
    let result = change(&mut list);
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(&list).unwrap_or_default();
    let saved =
        crate::agent_link::write_private(&tmp, &text).and_then(|()| std::fs::rename(&tmp, path));
    let _ = std::fs::remove_file(&lock);
    saved.map(|()| (result, list))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Local> {
        let t = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap();
        Local.from_local_datetime(&t).earliest().unwrap()
    }

    fn next(when: &str, now: &str) -> String {
        When::parse(when)
            .unwrap()
            .next_after(at(now))
            .unwrap()
            .format("%Y-%m-%d %H:%M")
            .to_string()
    }

    #[test]
    fn next_times() {
        // 2026-12-22 is a Tuesday.
        let now = "2026-12-22 10:00";
        for (when, want) in [
            ("every 2h", "2026-12-22 12:00"),
            ("daily 09:00", "2026-12-23 09:00"),
            ("daily 10:01", "2026-12-22 10:01"),
            ("weekdays 09:30", "2026-12-23 09:30"),
            ("sat,sun 8:05", "2026-12-26 08:05"),
            ("once 2026-12-24 09:00", "2026-12-24 09:00"),
            ("*/15 * * * *", "2026-12-22 10:15"),
            ("0 0 1 * *", "2027-01-01 00:00"),
            ("0 9 * * 7", "2026-12-27 09:00"),
            ("0 9 25 * mon", "2026-12-25 09:00"),
            ("0 0 29 2 *", "2028-02-29 00:00"),
        ] {
            assert_eq!(next(when, now), want, "{when}");
        }
        // Friday evening goes on after the weekend.
        assert_eq!(
            next("weekdays 09:00", "2026-12-25 18:00"),
            "2026-12-28 09:00"
        );
        assert!(
            When::parse("once 2020-01-01 09:00")
                .unwrap()
                .next_after(at(now))
                .is_none()
        );
    }

    #[test]
    fn nonsense_is_refused() {
        for bad in [
            "",
            "every",
            "every x",
            "every 1m",
            "every 99999999999999h",
            "every ğ",
            "daily 25:00",
            "someday 09:00",
            "60 * * * *",
            "* * * *",
            "*/0 * * * *",
            "5-1 * * * *",
        ] {
            assert!(When::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn missed_runs_are_made_up_for_only_shortly() {
        let mut s = Schedule {
            id: "s".into(),
            title: "t".into(),
            agent: "claude".into(),
            prompt: "p".into(),
            cwd: "/".into(),
            when: "daily 09:00".into(),
            worktree: false,
            enabled: true,
            next_run: None,
            history: Vec::new(),
        };
        s.plan(at("2026-12-22 08:00"));
        assert_eq!(s.due(at("2026-12-22 08:59")), Due::No);
        assert_eq!(s.due(at("2026-12-22 09:30")), Due::Run);
        assert_eq!(s.due(at("2026-12-22 12:00")), Due::Missed);
        s.enabled = false;
        assert_eq!(s.due(at("2026-12-22 09:30")), Due::No);
        s.when = "once 2026-12-22 09:00".into();
        s.enabled = true;
        s.plan(at("2026-12-22 09:00"));
        assert!(!s.enabled && s.next_run.is_none());
        for i in 0..30 {
            s.record(at("2026-12-22 09:00"), None, &i.to_string());
        }
        assert_eq!(s.history.len(), HISTORY);
        assert_eq!(s.history.last().unwrap().note, "29");
    }
}
