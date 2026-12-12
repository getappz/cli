//! When an automation runs next, as Node's `Schedule.ts` works it out.
//! Fixed times are wall-clock times in the machine's zone; timestamps are stored as UTC ISO text.

use chrono::{
    DateTime, Datelike, Days, Duration, LocalResult, NaiveDate, SecondsFormat, TimeZone, Utc,
};
use chrono_tz::Tz;
use serde_json::Value;
use std::collections::BTreeSet;

const MIN_INTERVAL_MS: i64 = 60_000;
const MISSED_FIXED_TIME_GRACE_MS: i64 = 10 * 60_000;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Schedule {
    Once(DateTime<Utc>),
    Interval {
        every_ms: i64,
    },
    FixedTime {
        hour: u32,
        minute: u32,
        weekdays: Option<BTreeSet<u32>>,
    },
    Webhook,
}

impl Schedule {
    /// `None` when the stored JSON is not a schedule Node's decoder accepts.
    pub(super) fn parse(value: &Value) -> Option<Self> {
        Some(match value["type"].as_str()? {
            "once" => Self::Once(parse_iso(value["runAt"].as_str()?)?),
            "interval" => Self::Interval {
                every_ms: value["everyMs"].as_i64().filter(|ms| *ms > 0)?,
            },
            "fixed_time" => {
                let (hour, minute) = parse_time_of_day(value["timeOfDay"].as_str()?)?;
                let weekdays = match value.get("weekdays") {
                    None | Some(Value::Null) => None,
                    Some(days) => Some(
                        days.as_array()?
                            .iter()
                            .map(|day| day.as_u64().filter(|day| *day <= 6).map(|day| day as u32))
                            .collect::<Option<BTreeSet<_>>>()?,
                    ),
                }
                // An empty list means every day.
                .filter(|days| !days.is_empty());
                Self::FixedTime {
                    hour,
                    minute,
                    weekdays,
                }
            }
            "webhook" => Self::Webhook,
            _ => return None,
        })
    }

    /// The first occurrence after `from`. Intervals count elapsed time; fixed times resolve their
    /// wall time afresh each day, so a repeated fall-back hour schedules the slot once.
    pub(super) fn next_after(&self, from: DateTime<Utc>, zone: Tz) -> Option<DateTime<Utc>> {
        match self {
            Self::Webhook => None,
            Self::Once(at) => (*at > from).then_some(*at),
            Self::Interval { every_ms } => from.checked_add_signed(Duration::try_milliseconds(
                (*every_ms).max(MIN_INTERVAL_MS),
            )?),
            Self::FixedTime {
                hour,
                minute,
                weekdays,
            } => {
                let today = from.with_timezone(&zone).date_naive();
                (0..=7).find_map(|offset| {
                    let date = today.checked_add_days(Days::new(offset))?;
                    let candidate = wall_time(zone, date, *hour, *minute)?;
                    let on_weekday = weekdays
                        .as_ref()
                        .is_none_or(|days| days.contains(&date.weekday().num_days_from_sunday()));
                    (candidate > from && on_weekday).then_some(candidate)
                })
            }
        }
    }

    /// Node's `isSameSchedule`: whether an edit leaves the pending run where it is. Intervals compare
    /// as run, times of day as parsed, once-times as instants and every day as all seven weekdays.
    pub(super) fn is_same(&self, other: &Self) -> bool {
        let daily = |days: &Option<BTreeSet<u32>>| days.clone().filter(|days| days.len() < 7);
        match (self, other) {
            (Self::Interval { every_ms: a }, Self::Interval { every_ms: b }) => {
                (*a).max(MIN_INTERVAL_MS) == (*b).max(MIN_INTERVAL_MS)
            }
            (Self::Webhook, Self::Webhook) => true,
            (Self::Once(a), Self::Once(b)) => a.timestamp_millis() == b.timestamp_millis(),
            (
                Self::FixedTime {
                    hour,
                    minute,
                    weekdays,
                },
                Self::FixedTime {
                    hour: other_hour,
                    minute: other_minute,
                    weekdays: other_days,
                },
            ) => {
                hour == other_hour && minute == other_minute && daily(weekdays) == daily(other_days)
            }
            _ => false,
        }
    }

    /// A fixed-time run is missed once the server is more than ten minutes past it.
    pub(super) fn is_missed(&self, due_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
        matches!(self, Self::FixedTime { .. })
            && (now - due_at).num_milliseconds() > MISSED_FIXED_TIME_GRACE_MS
    }

    /// The fixed-time slot `now` is no more than the grace period past, if any: a server back
    /// after missing one slot can still be on time for a later one.
    pub(super) fn current_slot(&self, now: DateTime<Utc>, zone: Tz) -> Option<DateTime<Utc>> {
        if !matches!(self, Self::FixedTime { .. }) {
            return None;
        }
        let earliest =
            now.checked_sub_signed(Duration::try_milliseconds(MISSED_FIXED_TIME_GRACE_MS + 1)?)?;
        self.next_after(earliest, zone).filter(|slot| *slot <= now)
    }
}

/// `[0]?H:MM` as a 24-hour time.
pub(super) fn parse_time_of_day(value: &str) -> Option<(u32, u32)> {
    let (hour, minute) = value.trim().split_once(':')?;
    let digits = |text: &str, len: std::ops::RangeInclusive<usize>| {
        len.contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_digit())
    };
    if !digits(hour, 1..=2) || !digits(minute, 2..=2) {
        return None;
    }
    let (hour, minute) = (hour.parse().ok()?, minute.parse().ok()?);
    (hour < 24 && minute < 60).then_some((hour, minute))
}

/// The wall time on `date`; the earlier of a repeated time, and a skipped time shifted past the gap.
fn wall_time(zone: Tz, date: NaiveDate, hour: u32, minute: u32) -> Option<DateTime<Utc>> {
    let wall = date.and_hms_opt(hour, minute, 0)?;
    match zone.from_local_datetime(&wall) {
        LocalResult::Single(time) | LocalResult::Ambiguous(time, _) => {
            Some(time.with_timezone(&Utc))
        }
        LocalResult::None => {
            let before = match zone.from_local_datetime(&(wall - Duration::hours(3))) {
                LocalResult::Single(time) | LocalResult::Ambiguous(time, _) => time,
                LocalResult::None => return None,
            };
            let offset = Duration::seconds(i64::from(
                chrono::Offset::fix(before.offset()).local_minus_utc(),
            ));
            Some((wall - offset).and_utc())
        }
    }
}

/// An ISO timestamp with an offset, seconds optional, as the contract allows.
pub(super) fn parse_iso(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .or_else(|_| {
            let text = text
                .strip_suffix('Z')
                .map_or_else(|| text.to_owned(), |text| format!("{text}+00:00"));
            DateTime::parse_from_str(&text, "%Y-%m-%dT%H:%M%:z")
        })
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

/// `2026-12-05T01:02:03.000Z`, the form Node stores.
pub(super) fn iso(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// The machine's zone, as Node's local zone; UTC when it cannot be named.
pub(super) fn local_zone() -> Tz {
    static WARNED: std::sync::Once = std::sync::Once::new();
    let name = iana_time_zone::get_timezone();
    name.as_deref().ok().and_then(|name| name.parse().ok()).unwrap_or_else(|| {
        // Fixed-time automations would otherwise run on UTC wall time without anyone knowing.
        WARNED.call_once(|| {
            eprintln!(
                "Scheduled tasks: could not use the machine's time zone ({name:?}); fixed-time tasks run in UTC."
            );
        });
        chrono_tz::UTC
    })
}

/// Node's `nextRunAt`: none for a paused task.
pub(super) fn next_run_at(
    enabled: bool,
    schedule: &Schedule,
    from: DateTime<Utc>,
    zone: Tz,
) -> Option<String> {
    enabled
        .then(|| schedule.next_after(from, zone))
        .flatten()
        .map(iso)
}

/// Next run after a run that started at `started_at`. A one-time task counts from that start, so
/// a manual run before its time does not use it up. The others never count from before `now`: a
/// wall clock that steps back mid-run would otherwise hand out the slot that just fired again.
pub(super) fn next_run_after_run(
    enabled: bool,
    schedule: &Schedule,
    started_at: Option<&str>,
    now: DateTime<Utc>,
    zone: Tz,
) -> Option<String> {
    let Some(started) = started_at.and_then(parse_iso) else {
        return next_run_at(enabled, schedule, now, zone);
    };
    let from = if matches!(schedule, Schedule::Once(_)) {
        started
    } else {
        started.max(now)
    };
    next_run_at(enabled, schedule, from, zone)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        parse_iso(text).unwrap()
    }

    fn fixed(time: &str, weekdays: Option<&[u32]>) -> Schedule {
        let mut json = serde_json::json!({"type":"fixed_time","timeOfDay":time});
        if let Some(days) = weekdays {
            json["weekdays"] = days.into();
        }
        Schedule::parse(&json).unwrap()
    }

    const LOS_ANGELES: Tz = chrono_tz::America::Los_Angeles;
    const NEW_YORK: Tz = chrono_tz::America::New_York;

    #[test]
    fn the_machines_zone_name_is_one_chrono_tz_knows() {
        // Windows reports names like Asia/Calcutta, which tzdata keeps as an alias.
        for name in ["Asia/Calcutta", "Asia/Kolkata", "America/New_York", "UTC"] {
            assert!(name.parse::<Tz>().is_ok(), "{name}");
        }
        if let Ok(name) = iana_time_zone::get_timezone() {
            assert!(name.parse::<Tz>().is_ok(), "{name}");
            eprintln!("machine zone: {name}");
        }
    }

    #[test]
    fn skips_to_the_next_matching_fixed_time_weekday() {
        // Friday 10:00 in Los Angeles is past 09:00, so the next weekday slot is Monday.
        let next = fixed("09:00", Some(&[1, 2, 3, 4, 5]))
            .next_after(at("2026-07-03T17:00:00.000Z"), LOS_ANGELES)
            .unwrap();
        assert_eq!(iso(next), "2026-07-06T16:00:00.000Z");
    }

    #[test]
    fn schedules_a_repeated_fall_back_time_once() {
        let schedule = fixed("01:30", Some(&[0]));
        for (from, expected) in [
            ("2026-11-01T05:00:00.000Z", "2026-11-01T05:30:00.000Z"),
            ("2026-11-01T05:31:00.000Z", "2026-11-08T06:30:00.000Z"),
            ("2026-11-01T06:00:00.000Z", "2026-11-08T06:30:00.000Z"),
        ] {
            assert_eq!(
                iso(schedule.next_after(at(from), NEW_YORK).unwrap()),
                expected,
                "from {from}"
            );
        }
    }

    #[test]
    fn shifts_a_time_skipped_by_spring_forward_past_the_gap() {
        // 02:30 does not exist in New York on 2026-03-08; the clock jumps from 02:00 to 03:00.
        let next = fixed("02:30", None)
            .next_after(at("2026-03-08T06:00:00.000Z"), NEW_YORK)
            .unwrap();
        assert_eq!(iso(next), "2026-03-08T07:30:00.000Z");
        let after = fixed("02:30", None).next_after(next, NEW_YORK).unwrap();
        assert_eq!(iso(after), "2026-03-09T06:30:00.000Z");
    }

    #[test]
    fn intervals_count_elapsed_time_and_never_run_faster_than_a_minute() {
        let from = at("2026-03-08T06:00:00.000Z");
        let hourly =
            Schedule::parse(&serde_json::json!({"type":"interval","everyMs":3_600_000})).unwrap();
        assert_eq!(
            iso(hourly.next_after(from, NEW_YORK).unwrap()),
            "2026-03-08T07:00:00.000Z"
        );
        let legacy =
            Schedule::parse(&serde_json::json!({"type":"interval","everyMs":1_000})).unwrap();
        assert_eq!(
            iso(legacy.next_after(from, NEW_YORK).unwrap()),
            "2026-03-08T06:01:00.000Z"
        );
        let huge =
            Schedule::parse(&serde_json::json!({"type":"interval","everyMs":i64::MAX})).unwrap();
        assert_eq!(huge.next_after(from, NEW_YORK), None);
    }

    #[test]
    fn once_runs_only_while_still_ahead_and_webhooks_never() {
        let once = Schedule::parse(
            &serde_json::json!({"type":"once","runAt":"2026-11-01T03:00:00-05:00"}),
        )
        .unwrap();
        assert_eq!(
            once.next_after(at("2026-11-01T07:59:59.000Z"), NEW_YORK),
            Some(at("2026-11-01T08:00:00.000Z"))
        );
        assert_eq!(
            once.next_after(at("2026-11-01T08:00:00.000Z"), NEW_YORK),
            None
        );
        assert_eq!(
            Schedule::Webhook.next_after(at("2026-11-01T08:00:00.000Z"), NEW_YORK),
            None
        );
    }

    #[test]
    fn parses_schedules_like_the_contract() {
        assert_eq!(fixed("9:05", Some(&[])), fixed("09:05", None));
        assert_eq!(
            fixed("09:00", Some(&[2, 1])),
            fixed("09:00", Some(&[1, 2, 2]))
        );
        assert_eq!(
            Schedule::parse(&serde_json::json!({"type":"once","runAt":"2026-11-01T03:00Z"})),
            Some(Schedule::Once(at("2026-11-01T03:00:00.000Z")))
        );
        for bad in [
            serde_json::json!({"type":"fixed_time","timeOfDay":"24:00"}),
            serde_json::json!({"type":"fixed_time","timeOfDay":"9:5"}),
            serde_json::json!({"type":"fixed_time","timeOfDay":"09:00","weekdays":[7]}),
            serde_json::json!({"type":"interval","everyMs":0}),
            serde_json::json!({"type":"once","runAt":"tomorrow"}),
            serde_json::json!({"type":"cron"}),
        ] {
            assert_eq!(Schedule::parse(&bad), None, "{bad}");
        }
    }

    #[test]
    fn editing_to_the_same_schedule_is_recognised_like_nodes_is_same_schedule() {
        let interval = |every_ms| Schedule::Interval { every_ms };
        // Sub-minute legacy intervals run every minute, so they are the same as a minute.
        assert!(interval(30_000).is_same(&interval(60_000)));
        assert!(!interval(60_000).is_same(&interval(120_000)));
        // Padded hours, repeated days and "every weekday listed" are the same times.
        assert!(fixed("9:05", None).is_same(&fixed("09:05", Some(&[]))));
        assert!(fixed("09:00", Some(&[2, 1])).is_same(&fixed("09:00", Some(&[1, 2, 2]))));
        assert!(fixed("09:00", None).is_same(&fixed("09:00", Some(&[0, 1, 2, 3, 4, 5, 6]))));
        assert!(!fixed("09:00", Some(&[1])).is_same(&fixed("09:00", Some(&[2]))));
        assert!(!fixed("09:00", None).is_same(&fixed("09:01", None)));
        let once = |time| Schedule::Once(at(time));
        assert!(once("2026-12-05T09:00:00.000Z").is_same(&once("2026-12-05T09:00:00.000Z")));
        assert!(!once("2026-12-05T09:00:00.000Z").is_same(&once("2026-12-05T09:01:00.000Z")));
        assert!(Schedule::Webhook.is_same(&Schedule::Webhook));
        assert!(!Schedule::Webhook.is_same(&interval(60_000)));
        assert!(!interval(60_000).is_same(&fixed("09:00", None)));
    }

    #[test]
    fn a_fixed_time_run_is_missed_after_ten_minutes_and_a_later_slot_can_still_be_on_time() {
        let schedule = fixed("09:00", None);
        let due = at("2026-12-05T09:00:00.000Z");
        assert!(!schedule.is_missed(due, at("2026-12-05T09:10:00.000Z")));
        assert!(schedule.is_missed(due, at("2026-12-05T09:10:00.001Z")));
        let interval = Schedule::Interval { every_ms: 60_000 };
        assert!(!interval.is_missed(due, at("2026-12-06T09:00:00.000Z")));

        let utc = chrono_tz::UTC;
        assert_eq!(
            schedule.current_slot(at("2026-12-05T09:10:00.000Z"), utc),
            Some(due)
        );
        assert_eq!(
            schedule.current_slot(at("2026-12-05T09:10:00.001Z"), utc),
            None
        );
        let twice = fixed("09:00", None);
        assert_eq!(
            twice.current_slot(at("2026-12-06T09:03:00.000Z"), utc),
            Some(at("2026-12-06T09:00:00.000Z"))
        );
        assert_eq!(
            interval.current_slot(at("2026-12-05T09:05:00.000Z"), utc),
            None
        );
    }

    #[test]
    fn the_next_run_after_a_run_never_counts_from_before_now() {
        let utc = chrono_tz::UTC;
        let every_hour = Schedule::Interval {
            every_ms: 3_600_000,
        };
        let started = Some("2026-12-05T10:00:00.000Z");
        assert_eq!(
            next_run_after_run(
                true,
                &every_hour,
                started,
                at("2026-12-05T10:00:05.000Z"),
                utc
            )
            .as_deref(),
            Some("2026-12-05T11:00:05.000Z")
        );
        // The clock stepped back mid-run: the run's own start is the floor.
        assert_eq!(
            next_run_after_run(
                true,
                &every_hour,
                started,
                at("2026-12-05T09:00:00.000Z"),
                utc
            )
            .as_deref(),
            Some("2026-12-05T11:00:00.000Z")
        );
        assert_eq!(
            next_run_after_run(
                false,
                &every_hour,
                started,
                at("2026-12-05T10:00:05.000Z"),
                utc
            ),
            None
        );
        // A one-time task counts from the start of the run, so an early manual run keeps its slot.
        let once = Schedule::Once(at("2026-12-05T12:00:00.000Z"));
        assert_eq!(
            next_run_after_run(
                true,
                &once,
                Some("2026-12-05T11:00:00.000Z"),
                at("2026-12-05T11:00:05.000Z"),
                utc
            )
            .as_deref(),
            Some("2026-12-05T12:00:00.000Z")
        );
        assert_eq!(
            next_run_after_run(
                true,
                &once,
                Some("2026-12-05T12:00:00.000Z"),
                at("2026-12-05T12:00:05.000Z"),
                utc
            ),
            None
        );
    }
}
