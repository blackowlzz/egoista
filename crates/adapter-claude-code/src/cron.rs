//! Claude Code's scheduled tasks (`CronCreate`) take "a standard 5-field cron expression in local
//! time: M H DoM Mon DoW". This reads its plain forms: numbers, `*`, `*/n`, `a-b`, `a-b/n`, `a/n`
//! and lists of those. Anything else (month or day names, `L`, `#`, `@hourly`) is not read, and
//! the caller keeps only what the CLI reported. Port of `cron.ts`.
use chrono::{DateTime, Datelike, Local, TimeZone, Timelike};

const MINUTE_MS: f64 = 60_000.0;
/// `(min, max)` of minute, hour, day of month, month, day of week (0 and 7 are Sunday).
const FIELDS: [(u32, u32); 5] = [(0, 59), (0, 23), (1, 31), (1, 12), (0, 7)];

/// A parsed expression; each field is a bit set of the values it accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronMatch {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    either_day: bool,
}

impl CronMatch {
    /// Whether a local time matches the expression.
    pub fn matches(&self, date: &DateTime<Local>) -> bool {
        let has = |set: u64, value: u32| set >> value & 1 == 1;
        if !has(self.minutes, date.minute()) || !has(self.hours, date.hour()) || !has(self.months, date.month()) {
            return false;
        }
        let day = has(self.days, date.day());
        let weekday = has(self.weekdays, date.weekday().num_days_from_sunday());
        if self.either_day { day || weekday } else { day && weekday }
    }

    fn matches_ms(&self, ms: f64) -> bool {
        Local.timestamp_millis_opt(ms as i64).single().is_some_and(|date| self.matches(&date))
    }
}

fn parse_number(text: &str) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn parse_field(text: &str, min: u32, max: u32) -> Option<u64> {
    let mut values = 0u64;
    for part in text.split(',') {
        let (range, every) = match part.split_once('/') {
            Some((range, every)) => (range, Some(parse_number(every)?)),
            None => (part, None),
        };
        let (low, high) = if range == "*" {
            (min, max)
        } else {
            match range.split_once('-') {
                Some((first, last)) => (parse_number(first)?, parse_number(last)?),
                None => {
                    let low = parse_number(range)?;
                    (low, if every.is_some() { max } else { low })
                }
            }
        };
        let step = every.unwrap_or(1);
        if step < 1 || low < min || high > max || low > high {
            return None;
        }
        let mut value = low;
        while value <= high {
            values |= 1 << value;
            value = value.saturating_add(step);
        }
    }
    Some(values)
}

/// Whether a local time matches the expression, or `None` when it cannot be read.
pub fn parse_cron(expression: &str) -> Option<CronMatch> {
    let texts: Vec<&str> = expression.split_whitespace().collect();
    if texts.len() != FIELDS.len() {
        return None;
    }
    let mut sets = [0u64; 5];
    for (index, text) in texts.iter().enumerate() {
        sets[index] = parse_field(text, FIELDS[index].0, FIELDS[index].1)?;
    }
    let mut weekdays = sets[4];
    if weekdays >> 7 & 1 == 1 {
        weekdays |= 1;
    }
    // As in Vixie cron: when both day fields are restricted, either one matching is enough.
    let either_day = !texts[2].starts_with('*') && !texts[4].starts_with('*');
    Some(CronMatch { minutes: sets[0], hours: sets[1], days: sets[2], months: sets[3], weekdays, either_day })
}

/// The first match later than `after` and earlier than `until` (epoch ms), `offset` ms past its
/// minute (the CLI's per-job offset), or `None` when there is none in between.
pub fn next_cron_fire(matches: &CronMatch, after: f64, until: f64, offset: f64) -> Option<f64> {
    let mut minute = ((after - offset) / MINUTE_MS).floor() * MINUTE_MS + MINUTE_MS;
    while minute + offset < until {
        if matches.matches_ms(minute) {
            return Some(minute + offset);
        }
        minute += MINUTE_MS;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A local time on Friday 4 December 2026.
    fn at(hours: u32, minutes: u32, day: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 12, day, hours, minutes, 0).single().unwrap()
    }
    fn ms(date: DateTime<Local>) -> f64 {
        date.timestamp_millis() as f64
    }

    #[test]
    fn reads_steps_ranges_and_lists_in_local_time() {
        let every_five = parse_cron("*/5 * * * *").unwrap();
        assert!(every_five.matches(&at(12, 5, 4)));
        assert!(!every_five.matches(&at(12, 3, 4)));

        let office = parse_cron("0,30 9-17 * * 1-5").unwrap();
        assert!(office.matches(&at(9, 30, 4)));
        assert!(!office.matches(&at(18, 0, 4)));
        assert!(!office.matches(&at(9, 30, 5))); // Saturday

        let from_ten = parse_cron("10/20 * * * *").unwrap();
        assert!([10, 30, 50].iter().all(|m| from_ten.matches(&at(12, *m, 4))));
        assert!(!from_ten.matches(&at(12, 0, 4)));
    }

    #[test]
    fn takes_7_as_sunday_and_either_day_field_when_both_are_restricted() {
        assert!(parse_cron("0 9 * * 7").unwrap().matches(&at(9, 0, 6)));
        let either = parse_cron("0 9 1 * 5").unwrap();
        assert!(either.matches(&at(9, 0, 4)));
        assert!(either.matches(&at(9, 0, 1)));
        assert!(!either.matches(&at(9, 0, 2)));
    }

    #[test]
    fn does_not_read_unsupported_forms() {
        for expression in ["@hourly", "* * * *", "0 9 * * MON", "60 * * * *", "*/0 * * * *", "5-1 * * * *", ""] {
            assert!(parse_cron(expression).is_none(), "{expression:?}");
        }
    }

    #[test]
    fn finds_the_next_match_after_a_time_and_before_a_limit() {
        let every_five = parse_cron("*/5 * * * *").unwrap();
        let created = ms(at(12, 3, 4));
        let hour = 60.0 * 60_000.0;
        assert_eq!(next_cron_fire(&every_five, created, created + hour, 0.0), Some(ms(at(12, 5, 4))));
        // Strictly later: a fire at 12:05 is followed by 12:10.
        let fired = ms(at(12, 5, 4));
        assert_eq!(next_cron_fire(&every_five, fired, fired + hour, 0.0), Some(ms(at(12, 10, 4))));
        // With the CLI's offset of 30 s past each match.
        assert_eq!(next_cron_fire(&every_five, created, created + hour, 30_000.0), Some(ms(at(12, 5, 4)) + 30_000.0));
        let january = parse_cron("0 9 1 1 *").unwrap();
        assert_eq!(next_cron_fire(&january, created, created + 7.0 * 24.0 * hour, 0.0), None);
    }
}
