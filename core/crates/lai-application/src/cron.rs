//! Standard 5-field cron expressions (`minute hour day-of-month month day-of-week`) and the next
//! occurrence of a task trigger, evaluated in an IANA time zone (`chrono-tz`).
//!
//! Fields support `*`, single values, ranges (`1-5`), lists (`1,15,30`) and steps (`*/15`,
//! `0-30/10`). Day-of-week is `0..=7` with both 0 and 7 meaning Sunday. When both day-of-month
//! and day-of-week are restricted (neither starts with `*`), a day matches if **either** matches
//! (the usual cron rule); otherwise both must match.

use chrono::{Datelike, Duration as ChronoDuration, NaiveDate, NaiveDateTime, TimeZone, Timelike};
use chrono_tz::Tz;

use lai_contracts::base::Timestamp;
use lai_contracts::components::scheduler::TaskTrigger;

/// How far ahead the next occurrence is searched (5 years covers leap-year patterns).
const MAX_SEARCH_DAYS: i64 = 366 * 5;

#[derive(Clone, Debug, PartialEq)]
pub struct CronSchedule {
    /// Sorted, unique.
    pub minutes: Vec<u8>,
    pub hours: Vec<u8>,
    pub days_of_month: Vec<u8>,
    pub months: Vec<u8>,
    /// 0 = Sunday .. 6 = Saturday.
    pub days_of_week: Vec<u8>,
    pub dom_wildcard: bool,
    pub dow_wildcard: bool,
}

fn parse_field(
    text: &str,
    min: u32,
    max: u32,
    names: Option<&[&str]>,
    sunday_as_seven: bool,
) -> Result<Vec<u8>, String> {
    if text.is_empty() {
        return Err("empty cron field".into());
    }
    let mut values: Vec<u8> = Vec::new();
    for item in text.split(',') {
        if item.is_empty() {
            return Err(format!("empty item in cron field {text:?}"));
        }
        let (range_part, step_part) = match item.split_once('/') {
            Some((r, s)) => (r, Some(s)),
            None => (item, None),
        };
        let step: u32 = match step_part {
            Some(s) => s
                .parse::<u32>()
                .map_err(|_| format!("invalid cron step {s:?}"))?,
            None => 1,
        };
        if step == 0 {
            return Err("cron step must be greater than 0".into());
        }
        let parse_value = |v: &str| -> Result<u32, String> {
            if let Ok(n) = v.parse::<u32>() {
                return Ok(n);
            }
            if let Some(table) = names {
                let upper = v.to_ascii_uppercase();
                if let Some(i) = table.iter().position(|n| *n == upper) {
                    return Ok(min + i as u32);
                }
            }
            Err(format!("invalid cron value {v:?}"))
        };
        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let a = parse_value(a)?;
            let b = parse_value(b)?;
            if a > b {
                return Err(format!("cron range {range_part:?} runs backwards"));
            }
            (a, b)
        } else {
            let v = parse_value(range_part)?;
            if step_part.is_some() {
                // `5/15` means from 5 to max by 15 (Vixie cron).
                (v, max)
            } else {
                (v, v)
            }
        };
        if start < min || end > max {
            return Err(format!(
                "cron value out of range ({min}..={max}) in {item:?}"
            ));
        }
        let mut v = start;
        while v <= end {
            let normalized = if sunday_as_seven && v == 7 {
                0
            } else {
                v as u8
            };
            if !values.contains(&normalized) {
                values.push(normalized);
            }
            v += step;
        }
    }
    values.sort_unstable();
    if values.is_empty() {
        return Err(format!("empty cron field {text:?}"));
    }
    Ok(values)
}

const MONTH_NAMES: &[&str] = &[
    "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
];
const WEEKDAY_NAMES: &[&str] = &["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];

/// Parse a standard 5-field cron expression.
pub fn parse_cron(expr: &str) -> Result<CronSchedule, String> {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!(
            "a cron expression needs 5 fields, got {}",
            fields.len()
        ));
    }
    let minutes = parse_field(fields[0], 0, 59, None, false)?;
    let hours = parse_field(fields[1], 0, 23, None, false)?;
    let days_of_month = parse_field(fields[2], 1, 31, None, false)?;
    let months = parse_field(fields[3], 1, 12, Some(MONTH_NAMES), false)?;
    // Day-of-week: 0..=7 where 7 is Sunday too.
    let days_of_week = parse_field(fields[4], 0, 7, Some(WEEKDAY_NAMES), true)?;
    Ok(CronSchedule {
        minutes,
        hours,
        days_of_month,
        months,
        days_of_week,
        dom_wildcard: fields[2].starts_with('*'),
        dow_wildcard: fields[4].starts_with('*'),
    })
}

impl CronSchedule {
    /// Whether the local date-time matches every field.
    pub fn matches(&self, local: &NaiveDateTime) -> bool {
        if !self.minutes.contains(&(local.minute() as u8)) {
            return false;
        }
        if !self.hours.contains(&(local.hour() as u8)) {
            return false;
        }
        if !self.months.contains(&(local.month() as u8)) {
            return false;
        }
        let dom_ok = self.days_of_month.contains(&(local.day() as u8));
        let dow = local.weekday().num_days_from_sunday() as u8;
        let dow_ok = self.days_of_week.contains(&dow);
        if self.dom_wildcard || self.dow_wildcard {
            dom_ok && dow_ok
        } else {
            dom_ok || dow_ok
        }
    }

    /// The first matching instant strictly after `after`, in `tz`.
    pub fn next_after(&self, after: Timestamp, tz: Tz) -> Option<Timestamp> {
        let local = after.inner().with_timezone(&tz).naive_local();
        let start_minute = local.with_second(0)?.with_nanosecond(0)? + ChronoDuration::minutes(1);
        let start_date: NaiveDate = start_minute.date();
        for offset in 0..=MAX_SEARCH_DAYS {
            let date = start_date + ChronoDuration::days(offset);
            if !self.months.contains(&(date.month() as u8)) {
                continue;
            }
            let dom_ok = self.days_of_month.contains(&(date.day() as u8));
            let dow = date.weekday().num_days_from_sunday() as u8;
            let dow_ok = self.days_of_week.contains(&dow);
            let day_ok = if self.dom_wildcard || self.dow_wildcard {
                dom_ok && dow_ok
            } else {
                dom_ok || dow_ok
            };
            if !day_ok {
                continue;
            }
            let mut best: Option<Timestamp> = None;
            for hour in &self.hours {
                for minute in &self.minutes {
                    let naive = date.and_hms_opt(*hour as u32, *minute as u32, 0)?;
                    if naive < start_minute {
                        continue;
                    }
                    let candidates = match tz.from_local_datetime(&naive) {
                        chrono::LocalResult::Single(dt) => vec![dt],
                        chrono::LocalResult::Ambiguous(a, b) => vec![a, b],
                        chrono::LocalResult::None => continue, // spring-forward gap
                    };
                    for dt in candidates {
                        let ts = Timestamp::from(dt.with_timezone(&chrono::Utc));
                        if ts > after && best.is_none_or(|b| ts < b) {
                            best = Some(ts);
                        }
                    }
                }
            }
            if best.is_some() {
                return best;
            }
        }
        None
    }
}

/// The next scheduled instant strictly after `after` for a trigger (creation or resume).
///
/// * `run_at`: that instant if it is still in the future;
/// * `interval_seconds`: `after + interval`;
/// * `cron`: the next matching local time in the trigger's time zone.
pub fn next_occurrence(trigger: &TaskTrigger, after: Timestamp) -> Option<Timestamp> {
    if let Some(run_at) = trigger.run_at {
        return (run_at > after).then_some(run_at);
    }
    if let Some(interval) = trigger.interval_seconds {
        if interval > 0 {
            return Some(Timestamp::from(
                after.inner() + ChronoDuration::seconds(interval),
            ));
        }
        return None;
    }
    let expr = trigger.cron.as_deref()?;
    let schedule = parse_cron(expr).ok()?;
    let tz: Tz = trigger.timezone.parse().ok()?;
    schedule.next_after(after, tz)
}

/// The next occurrence after the slot `slot` finished at `now`. Missed recurring slots are not
/// replayed: the result is always strictly after `now`.
pub fn next_after_slot(
    trigger: &TaskTrigger,
    slot: Timestamp,
    now: Timestamp,
) -> Option<Timestamp> {
    if trigger.run_at.is_some() {
        return None;
    }
    if let Some(interval) = trigger.interval_seconds {
        if interval <= 0 {
            return None;
        }
        // Fixed cadence from the slot: 09:00, 10:00, ... -> the next after 12:30 is 13:00.
        let base = slot;
        let mut next = base.inner() + ChronoDuration::seconds(interval);
        if next.with_timezone(&chrono::Utc) <= now.inner() {
            let gap = now.seconds_since(&Timestamp::from(next)).max(0.0);
            let steps = (gap / interval as f64).floor() as i64 + 1;
            next += ChronoDuration::seconds(interval * steps);
        }
        return Some(Timestamp::from(next));
    }
    let expr = trigger.cron.as_deref()?;
    let schedule = parse_cron(expr).ok()?;
    let tz: Tz = trigger.timezone.parse().ok()?;
    let base = if slot > now { slot } else { now };
    schedule.next_after(base, tz)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ts(text: &str) -> Timestamp {
        Timestamp::parse(text).unwrap()
    }

    fn cron(expr: &str) -> CronSchedule {
        parse_cron(expr).unwrap()
    }

    #[test]
    fn parses_fields_lists_ranges_steps_and_names() {
        let c = cron("*/15 9-17 1,15 * MON-FRI");
        assert_eq!(c.minutes, vec![0, 15, 30, 45]);
        assert_eq!(c.hours, vec![9, 10, 11, 12, 13, 14, 15, 16, 17]);
        assert_eq!(c.days_of_month, vec![1, 15]);
        assert_eq!(c.months, (1..=12).collect::<Vec<u8>>());
        assert_eq!(c.days_of_week, vec![1, 2, 3, 4, 5]);
        let c = cron("0 0 * * 7");
        assert_eq!(c.days_of_week, vec![0]);
        let c = cron("0 0 * JAN,DEC *");
        assert_eq!(c.months, vec![1, 12]);
        let c = cron("5/20 * * * *");
        assert_eq!(c.minutes, vec![5, 25, 45]);
    }

    #[test]
    fn rejects_malformed_expressions() {
        for bad in [
            "",
            "0 9 * *",
            "0 9 * * * *",
            "60 9 * * *",
            "0 24 * * *",
            "0 9 0 * *",
            "0 9 32 * *",
            "0 9 * 13 *",
            "0 9 * * 8",
            "0 9 * * MON-",
            "*/0 * * * *",
            "5-1 * * * *",
            "0 9 * * MON,",
            "abc * * * *",
        ] {
            assert!(parse_cron(bad).is_err(), "{bad:?} should fail");
        }
    }

    #[test]
    fn boundaries_are_accepted() {
        let c = cron("0 0 1 1 0");
        assert!(matches_naive(&c, "2026-01-01T00:00"));
        assert!(matches_naive(&c, "2026-01-01T00:00"));
        assert!(cron("59 23 31 12 6").matches(
            &NaiveDate::from_ymd_opt(2026, 12, 31)
                .unwrap()
                .and_hms_opt(23, 59, 0)
                .unwrap()
        ));
    }

    fn matches_naive(c: &CronSchedule, text: &str) -> bool {
        let dt = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M").unwrap();
        c.matches(&dt)
    }

    #[test]
    fn next_occurrence_in_timezone() {
        let c = cron("0 9 * * *");
        let tz: Tz = "Asia/Seoul".parse().unwrap();
        // 2026-12-21 08:30 KST -> 09:00 KST the same day
        let next = c.next_after(ts("2026-12-20T23:30:00Z"), tz).unwrap();
        assert_eq!(next.to_wire(), "2026-12-21T00:00:00Z");
        // exactly at a matching time: strictly after
        let next = c.next_after(ts("2026-12-21T00:00:00Z"), tz).unwrap();
        assert_eq!(next.to_wire(), "2026-12-22T00:00:00Z");
        // in another zone the same UTC instant is 10:00 KST: next is the next day
        let next = c
            .next_after(ts("2026-12-21T00:00:00Z"), "UTC".parse().unwrap())
            .unwrap();
        assert_eq!(next.to_wire(), "2026-12-21T09:00:00Z");
    }

    #[test]
    fn dom_and_dow_rule() {
        // 13th OR Friday: 2026-12-13 is a Sunday, and the 13th matches day-of-month.
        let c = cron("0 0 13 * FRI");
        let tz: Tz = "UTC".parse().unwrap();
        let next = c.next_after(ts("2026-12-12T00:00:00Z"), tz).unwrap();
        assert_eq!(next.to_wire(), "2026-12-13T00:00:00Z");
        // From after the 13th, the next match is Friday the 18th.
        let next = c.next_after(ts("2026-12-13T00:00:00Z"), tz).unwrap();
        assert_eq!(next.to_wire(), "2026-12-18T00:00:00Z");
        // with a wildcard day-of-month only day-of-week counts
        let c = cron("0 0 * * MON");
        let next = c.next_after(ts("2026-12-21T00:00:00Z"), tz).unwrap(); // Monday 00:00 is not after itself
        assert_eq!(next.to_wire(), "2026-12-28T00:00:00Z");
    }

    #[test]
    fn monthly_and_yearly_gaps() {
        let tz: Tz = "Asia/Seoul".parse().unwrap();
        let c = cron("0 0 1 * *");
        // 2026-12-31 23:59 KST -> 2027-01-01 00:00 KST
        let next = c.next_after(ts("2026-12-31T14:59:00Z"), tz).unwrap();
        assert_eq!(next.to_wire(), "2026-12-31T15:00:00Z");
        // exactly at 00:00 KST on the 1st: strictly after, so next month
        let next = c.next_after(ts("2026-12-31T15:00:00Z"), tz).unwrap();
        assert_eq!(next.to_wire(), "2027-01-31T15:00:00Z");
        let c = cron("30 5 29 2 *");
        let next = c.next_after(ts("2026-01-01T00:00:00+09:00"), tz).unwrap();
        // 2027 is not a leap year; 2028-02-29 05:30 KST
        assert_eq!(next.to_wire(), "2028-02-28T20:30:00Z");
    }

    #[test]
    fn trigger_next_occurrences() {
        let now = ts("2026-12-21T09:00:00Z");
        let interval: TaskTrigger =
            serde_json::from_value(json!({"interval_seconds": 3600})).unwrap();
        assert_eq!(
            next_occurrence(&interval, now).unwrap().to_wire(),
            "2026-12-21T10:00:00Z"
        );
        // missed slots are not replayed
        let slot = ts("2026-12-21T09:00:00Z");
        let later = ts("2026-12-21T12:30:00Z");
        assert_eq!(
            next_after_slot(&interval, slot, later).unwrap().to_wire(),
            "2026-12-21T13:00:00Z"
        );
        let once: TaskTrigger =
            serde_json::from_value(json!({"run_at": "2026-12-21T10:00:00Z"})).unwrap();
        assert_eq!(
            next_occurrence(&once, now).unwrap().to_wire(),
            "2026-12-21T10:00:00Z"
        );
        assert!(next_occurrence(&once, ts("2026-12-21T10:00:00Z")).is_none());
        assert!(next_after_slot(&once, slot, later).is_none());
        let cron_trigger: TaskTrigger =
            serde_json::from_value(json!({"cron": "0 9 * * 1-5", "timezone": "Asia/Seoul"}))
                .unwrap();
        // Friday 2026-12-18 09:00 KST -> Monday 2026-12-21 09:00 KST
        let next = next_occurrence(&cron_trigger, ts("2026-12-18T00:00:00Z")).unwrap();
        assert_eq!(next.to_wire(), "2026-12-21T00:00:00Z");
    }
}
