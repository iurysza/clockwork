use anyhow::{Result, bail};
use chrono::{DateTime, Days, Duration, Local, NaiveTime, TimeZone, Utc};

use crate::model::schedule::ParsedSchedule;

/// Parse a schedule string into a `ParsedSchedule`.
///
/// Accepted formats (in order of attempt):
/// 1. Relative one-shot: `in <N><s|m|h|d>` or bare `<N><s|m|h|d>`
/// 2. Local wall-clock one-shot: `at <HH:MM>` or `tomorrow <HH:MM>`
/// 3. Relative recurring: `every <N><s|m|h|d>` -> cron or interval
/// 4. Cron: exactly 5 space-separated fields
/// 5. ISO-8601 / RFC-3339 absolute datetime
pub fn parse_schedule(input: &str, now: DateTime<Utc>) -> Result<ParsedSchedule> {
    let input = input.trim();

    if input.is_empty() {
        bail!(
            "Error: Empty schedule string.\n\
             Accepted examples: 'in 4h', 'every 30m', '0 9 * * MON-FRI', '2027-03-01T14:00:00Z'"
        );
    }

    // Try relative one-shot: `in <N><unit>`
    if let Some(rest) = input.strip_prefix("in ") {
        return parse_relative_oneshot(rest.trim(), now);
    }

    // Try local wall-clock one-shots
    if let Some(rest) = input.strip_prefix("at ") {
        return parse_wall_clock(rest.trim(), false, &now.with_timezone(&Local));
    }
    if let Some(rest) = input.strip_prefix("tomorrow ") {
        return parse_wall_clock(rest.trim(), true, &now.with_timezone(&Local));
    }

    // Try relative recurring: `every <N><unit>`
    if let Some(rest) = input.strip_prefix("every ") {
        return parse_relative_recurring(rest.trim());
    }

    // Try bare duration: `10s`, `5m`, `2h`, `1d` (treat as one-shot)
    if looks_like_bare_duration(input) {
        return parse_relative_oneshot(input, now);
    }

    // Try cron (5 fields)
    if looks_like_cron(input) {
        return parse_cron(input);
    }

    // Try ISO-8601 / RFC-3339
    if let Ok(dt) = DateTime::parse_from_rfc3339(input) {
        let dt_utc = dt.with_timezone(&Utc);
        if dt_utc <= now {
            bail!(
                "Error: Schedule time '{input}' is in the past.\n\
                 Provide a future timestamp."
            );
        }
        return Ok(ParsedSchedule::OneShot {
            fire_at: dt_utc,
            human: format!("once at {dt_utc}"),
        });
    }

    bail!(
        "Error: Could not parse schedule '{input}'.\n\
         Accepted examples: 'in 4h', '30s', 'every 10s', '0 9 * * MON-FRI', '2027-03-01T14:00:00Z'"
    );
}

/// Split `every <duration> for <duration>` into its schedule and lifetime.
/// Other inputs are returned unchanged.
pub fn split_ttl(input: &str) -> Result<(&str, Option<Duration>)> {
    let input = input.trim();
    match input.split_once(" for ") {
        Some((schedule, ttl)) if schedule.starts_with("every ") => {
            Ok((schedule.trim(), Some(parse_duration(ttl.trim())?)))
        }
        _ => Ok((input, None)),
    }
}

/// Parse a duration such as `30m`. Zero is rejected.
pub fn parse_duration(input: &str) -> Result<Duration> {
    let (n, unit) = parse_duration_spec(input)?;
    if n == 0 {
        bail!("Error: Duration '{input}' must be greater than zero.");
    }
    Ok(match unit {
        's' => Duration::seconds(i64::from(n)),
        'm' => Duration::minutes(i64::from(n)),
        'h' => Duration::hours(i64::from(n)),
        _ => Duration::days(i64::from(n)),
    })
}

/// Resolve `HH:MM` to its next occurrence, or to tomorrow's, in the zone of `now`.
fn parse_wall_clock<Tz: TimeZone>(
    input: &str,
    tomorrow: bool,
    now: &DateTime<Tz>,
) -> Result<ParsedSchedule> {
    let time = NaiveTime::parse_from_str(input, "%H:%M").map_err(|_| {
        anyhow::anyhow!(
            "Error: Could not parse schedule time '{input}'.\n\
             Use a 24-hour time. Accepted examples: 'at 14:30', 'tomorrow 09:00'"
        )
    })?;
    let first_day = u64::from(tomorrow);
    // Look one day further for a time that already passed or that a
    // daylight-saving change removes from the first day.
    let fire_at = (first_day..=first_day + 2)
        .filter_map(|days| now.date_naive().checked_add_days(Days::new(days)))
        .filter_map(|day| {
            now.timezone()
                .from_local_datetime(&day.and_time(time))
                .earliest()
        })
        .find(|candidate| candidate > now)
        .ok_or_else(|| anyhow::anyhow!("Error: No future occurrence of '{input}'."))?
        .with_timezone(&Utc);
    Ok(ParsedSchedule::OneShot {
        fire_at,
        human: format!("once at {fire_at}"),
    })
}

/// Check if the string looks like a bare duration: digits followed by s/m/h/d
fn looks_like_bare_duration(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let unit = s.chars().last().unwrap_or(' ');
    if !matches!(unit, 's' | 'm' | 'h' | 'd') {
        return false;
    }
    let num_part = &s[..s.len() - 1];
    !num_part.is_empty() && num_part.chars().all(|c| c.is_ascii_digit())
}

fn parse_relative_oneshot(s: &str, now: DateTime<Utc>) -> Result<ParsedSchedule> {
    let (n, unit) = parse_duration_spec(s)?;
    if n == 0 {
        bail!(
            "Error: Could not parse schedule 'in {s}'.\n\
             Duration must be greater than zero."
        );
    }

    let duration = match unit {
        's' => Duration::seconds(i64::from(n)),
        'm' => Duration::minutes(i64::from(n)),
        'h' => Duration::hours(i64::from(n)),
        'd' => Duration::days(i64::from(n)),
        _ => unreachable!(),
    };

    let fire_at = now + duration;
    let human = format!("once in {n}{unit}");

    Ok(ParsedSchedule::OneShot { fire_at, human })
}

fn parse_relative_recurring(s: &str) -> Result<ParsedSchedule> {
    let (n, unit) = parse_duration_spec(s)?;
    if n == 0 {
        bail!(
            "Error: Could not parse schedule 'every {s}'.\n\
             Interval must be greater than zero.\n\
             Accepted examples: 'every 10s', 'every 30m', 'every 6h', 'every 2d'"
        );
    }

    // Seconds use the interval-based scheduler (cron can't do sub-minute)
    if unit == 's' {
        let every_seconds = u64::from(n);
        return Ok(ParsedSchedule::RecurringInterval {
            every_seconds,
            human: format!("every {n}s"),
        });
    }

    let (expr, human) = match unit {
        'm' => {
            if n > 59 {
                // A cron minute field stops at 59.
                return Ok(ParsedSchedule::RecurringInterval {
                    every_seconds: u64::from(n) * 60,
                    human: format!("every {n} minute(s)"),
                });
            }
            (format!("*/{n} * * * *"), format!("every {n} minute(s)"))
        }
        'h' => {
            if n > 23 {
                bail!(
                    "Error: Could not parse schedule 'every {s}'.\n\
                     Hour interval must be 1-23."
                );
            }
            (format!("0 */{n} * * *"), format!("every {n} hour(s)"))
        }
        'd' => {
            if n > 30 {
                bail!(
                    "Error: Could not parse schedule 'every {s}'.\n\
                     Day interval must be 1-30."
                );
            }
            (format!("0 0 */{n} * *"), format!("every {n} day(s)"))
        }
        _ => unreachable!(),
    };

    // Validate the generated cron expression
    validate_cron_expr(&expr)?;

    Ok(ParsedSchedule::RecurringCron { expr, human })
}

fn parse_duration_spec(s: &str) -> Result<(u32, char)> {
    if s.is_empty() {
        bail!(
            "Error: Missing duration value.\n\
             Accepted examples: 'in 4h', 'every 30m', 'in 2d', '10s'"
        );
    }

    let unit = s.chars().last().unwrap_or(' ');
    if !matches!(unit, 's' | 'm' | 'h' | 'd') {
        bail!(
            "Error: Could not parse schedule duration '{s}'.\n\
             Use 's' (seconds), 'm' (minutes), 'h' (hours), or 'd' (days).\n\
             Accepted examples: 'in 10s', 'in 4h', 'every 30m', 'in 2d'"
        );
    }

    let num_str = &s[..s.len() - 1];
    let n: u32 = num_str.parse().map_err(|_| {
        anyhow::anyhow!(
            "Error: Could not parse schedule duration '{s}'.\n\
             Expected a number followed by s/m/h/d.\n\
             Accepted examples: 'in 10s', 'in 4h', 'every 30m', 'in 2d'"
        )
    })?;

    Ok((n, unit))
}

fn looks_like_cron(input: &str) -> bool {
    let fields: Vec<&str> = input.split_whitespace().collect();
    fields.len() == 5
}

fn parse_cron(input: &str) -> Result<ParsedSchedule> {
    validate_cron_expr(input)?;
    let human = describe_cron(input);
    Ok(ParsedSchedule::RecurringCron {
        expr: input.to_string(),
        human,
    })
}

fn validate_cron_expr(expr: &str) -> Result<()> {
    // The `cron` crate expects 7-field expressions (sec min hour dom month dow year).
    // We store 5-field and prepend "0 " (seconds) and append " *" (year) for validation.
    let seven_field = format!("0 {expr} *");
    seven_field.parse::<cron::Schedule>().map_err(|e| {
        anyhow::anyhow!(
            "Error: Invalid cron expression '{expr}': {e}\n\
             Accepted examples: '0 9 * * MON-FRI', '*/15 * * * *', '0 0 1 * *'"
        )
    })?;
    Ok(())
}

fn describe_cron(expr: &str) -> String {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return format!("cron: {expr}");
    }

    format!("cron: {expr}")
}

#[cfg(test)]
mod tests {
    use chrono::Datelike;

    use super::*;

    fn now() -> DateTime<Utc> {
        Utc::now()
    }

    #[test]
    fn parse_cron_5_field() {
        let result = parse_schedule("*/15 * * * *", now()).unwrap();
        match result {
            ParsedSchedule::RecurringCron { expr, .. } => assert_eq!(expr, "*/15 * * * *"),
            _ => panic!("expected recurring cron"),
        }
    }

    #[test]
    fn parse_in_relative() {
        let result = parse_schedule("in 30m", now()).unwrap();
        match result {
            ParsedSchedule::OneShot { .. } => {}
            _ => panic!("expected one-shot"),
        }
    }

    #[test]
    fn parse_in_seconds() {
        let n = now();
        let result = parse_schedule("in 10s", n).unwrap();
        match result {
            ParsedSchedule::OneShot { fire_at, .. } => {
                let diff = (fire_at - n).num_seconds();
                assert!((9..=11).contains(&diff));
            }
            _ => panic!("expected one-shot"),
        }
    }

    #[test]
    fn parse_bare_duration() {
        let n = now();
        let result = parse_schedule("30s", n).unwrap();
        match result {
            ParsedSchedule::OneShot { fire_at, .. } => {
                let diff = (fire_at - n).num_seconds();
                assert!((29..=31).contains(&diff));
            }
            _ => panic!("expected one-shot"),
        }
    }

    #[test]
    fn parse_bare_duration_minutes() {
        let n = now();
        let result = parse_schedule("5m", n).unwrap();
        match result {
            ParsedSchedule::OneShot { fire_at, .. } => {
                let diff = (fire_at - n).num_seconds();
                assert!((299..=301).contains(&diff));
            }
            _ => panic!("expected one-shot"),
        }
    }

    #[test]
    fn parse_every_seconds() {
        let result = parse_schedule("every 10s", now()).unwrap();
        match result {
            ParsedSchedule::RecurringInterval { every_seconds, .. } => {
                assert_eq!(every_seconds, 10);
            }
            _ => panic!("expected recurring interval"),
        }
    }

    #[test]
    fn parse_every_minutes() {
        let result = parse_schedule("every 5m", now()).unwrap();
        match result {
            ParsedSchedule::RecurringCron { expr, .. } => assert_eq!(expr, "*/5 * * * *"),
            _ => panic!("expected recurring cron"),
        }
    }

    #[test]
    fn parse_every_hours() {
        let result = parse_schedule("every 2h", now()).unwrap();
        match result {
            ParsedSchedule::RecurringCron { expr, .. } => assert_eq!(expr, "0 */2 * * *"),
            _ => panic!("expected recurring cron"),
        }
    }

    #[test]
    fn parse_every_days() {
        let result = parse_schedule("every 1d", now()).unwrap();
        match result {
            ParsedSchedule::RecurringCron { expr, .. } => assert_eq!(expr, "0 0 */1 * *"),
            _ => panic!("expected recurring cron"),
        }
    }

    #[test]
    fn parse_iso_datetime() {
        let result = parse_schedule("2099-12-31T23:59:59Z", now()).unwrap();
        match result {
            ParsedSchedule::OneShot { fire_at, .. } => {
                assert_eq!(fire_at.year(), 2099);
            }
            _ => panic!("expected one-shot"),
        }
    }

    #[test]
    fn reject_empty() {
        assert!(parse_schedule("", now()).is_err());
    }

    #[test]
    fn reject_invalid() {
        assert!(parse_schedule("garbage", now()).is_err());
    }

    #[test]
    fn reject_every_zero() {
        assert!(parse_schedule("every 0h", now()).is_err());
    }

    #[test]
    fn reject_every_zero_seconds() {
        assert!(parse_schedule("every 0s", now()).is_err());
    }

    #[test]
    fn parse_every_long_minutes_as_an_interval() {
        assert!(matches!(
            parse_schedule("every 90m", now()).unwrap(),
            ParsedSchedule::RecurringInterval {
                every_seconds: 5400,
                ..
            }
        ));
    }

    #[test]
    fn wall_clock_times_use_the_next_local_occurrence() {
        let zone = chrono::FixedOffset::east_opt(3600).unwrap();
        let now = zone.with_ymd_and_hms(2026, 12, 26, 15, 0, 0).unwrap();
        let resolve = |input, tomorrow| {
            *parse_wall_clock(input, tomorrow, &now)
                .unwrap()
                .fire_at()
                .unwrap()
        };
        let utc = |day, hour, minute| {
            Utc.with_ymd_and_hms(2026, 12, day, hour, minute, 0)
                .unwrap()
        };
        assert_eq!(resolve("15:30", false), utc(26, 14, 30));
        assert_eq!(resolve("15:00", false), utc(27, 14, 0));
        assert_eq!(resolve("16:00", true), utc(27, 15, 0));
        assert!(parse_wall_clock("25:00", false, &now).is_err());
    }

    #[test]
    fn ttl_is_split_from_recurring_schedules_only() {
        assert_eq!(
            split_ttl("every 15m for 4h").unwrap(),
            ("every 15m", Some(Duration::hours(4)))
        );
        assert_eq!(split_ttl("every 15m").unwrap(), ("every 15m", None));
        assert!(split_ttl("every 15m for 0h").is_err());
    }

    #[test]
    fn reject_past_datetime() {
        assert!(parse_schedule("2020-01-01T00:00:00Z", now()).is_err());
    }
}
