use anyhow::{Context, bail, ensure};
use chrono::{DateTime, Datelike, Days, NaiveDate, NaiveTime, TimeDelta, TimeZone, Utc};
use serde::Serialize;

use super::GroupBy;

/// User-supplied boundaries shared by reporting and listing commands.
#[derive(Default)]
pub struct RangeSpec<'a> {
    pub since: Option<&'a str>,
    pub until: Option<&'a str>,
    pub last: Option<&'a str>,
}

/// An inclusive lower bound and exclusive upper bound, resolved to UTC.
#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
pub struct Range {
    pub since: Option<DateTime<Utc>>,
    pub until_exclusive: Option<DateTime<Utc>>,
}

impl RangeSpec<'_> {
    pub fn resolve<Tz: TimeZone>(
        &self,
        now: DateTime<Utc>,
        zone: &Tz,
        default_days: Option<u64>,
    ) -> anyhow::Result<Range> {
        ensure!(
            self.last.is_none() || (self.since.is_none() && self.until.is_none()),
            "--last cannot be combined with --since or --until"
        );
        let days = match self.last {
            Some("all") => return Ok(Range::default()),
            Some(value) => Some(parse_days(value)?),
            None if self.since.is_none() && self.until.is_none() => default_days,
            None => None,
        };
        if let Some(days) = days {
            ensure!(days > 0, "--last must be greater than zero");
            let today = now.with_timezone(zone).date_naive();
            let first = today
                .checked_sub_days(Days::new(days - 1))
                .context("--last is outside the supported calendar range")?;
            let next = today
                .succ_opt()
                .context("calendar boundary is outside the supported range")?;
            return Ok(Range {
                since: Some(midnight(first, zone)?),
                until_exclusive: Some(midnight(next, zone)?),
            });
        }
        let range = Range {
            since: self
                .since
                .map(|s| parse_bound(s, false, zone))
                .transpose()?,
            until_exclusive: self.until.map(|s| parse_bound(s, true, zone)).transpose()?,
        };
        ensure!(
            range
                .since
                .zip(range.until_exclusive)
                .is_none_or(|(since, until)| since <= until),
            "--since must not be after --until"
        );
        Ok(range)
    }
}

fn parse_days(value: &str) -> anyhow::Result<u64> {
    let (count, scale) = if let Some(value) = value.strip_suffix('d') {
        (value, 1)
    } else if let Some(value) = value.strip_suffix('w') {
        (value, 7)
    } else {
        bail!(
            "invalid --last value; use a positive number of days or weeks, such as 7d or 4w, or all"
        );
    };
    let count: u64 = count
        .parse()
        .context("invalid --last count; use 7d, 4w, or all")?;
    ensure!(count > 0, "--last must be greater than zero");
    count
        .checked_mul(scale)
        .context("--last is outside the supported calendar range")
}

fn parse_bound<Tz: TimeZone>(value: &str, until: bool, zone: &Tz) -> anyhow::Result<DateTime<Utc>> {
    if value.len() == 10
        && let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d")
    {
        let date = if until {
            date.succ_opt()
                .context("--until is outside the supported calendar range")?
        } else {
            date
        };
        return midnight(date, zone);
    }
    DateTime::parse_from_rfc3339(value)
        .map(|date| date.with_timezone(&Utc))
        .with_context(|| {
            format!(
                "invalid date '{value}'; use YYYY-MM-DD or an RFC 3339 timestamp with an offset"
            )
        })
}

/// Finds the first existing instant at local midnight or after a skipped calendar boundary.
fn midnight<Tz: TimeZone>(date: NaiveDate, zone: &Tz) -> anyhow::Result<DateTime<Utc>> {
    let start = date.and_time(NaiveTime::MIN);
    for second in 0..=86_400 {
        let local = start
            .checked_add_signed(TimeDelta::seconds(second))
            .context("calendar boundary is outside the supported range")?;
        if let Some(date) = zone.from_local_datetime(&local).earliest() {
            return Ok(date.with_timezone(&Utc));
        }
    }
    bail!("could not resolve local calendar boundary for {date}")
}

pub(super) fn bucket(date: NaiveDate, group: GroupBy) -> anyhow::Result<NaiveDate> {
    match group {
        GroupBy::Day => Ok(date),
        GroupBy::Week => date
            .checked_sub_days(Days::new(date.weekday().num_days_from_monday().into()))
            .context("week is outside the supported calendar range"),
        GroupBy::Month => date.with_day(1).context("invalid month boundary"),
        _ => bail!("expected a calendar grouping"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use chrono_tz::{
        America::{New_York, Sao_Paulo},
        Pacific::Apia,
    };

    fn stamp(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn date_ranges_follow_both_dst_transitions_instead_of_a_fixed_offset() {
        for (date, hours) in [("2026-03-08", 23), ("2026-11-01", 25)] {
            let range = RangeSpec {
                since: Some(date),
                until: Some(date),
                last: None,
            }
            .resolve(Utc::now(), &New_York, None)
            .unwrap();
            assert_eq!(
                (range.until_exclusive.unwrap() - range.since.unwrap()).num_hours(),
                hours
            );
        }
    }

    #[test]
    fn relative_ranges_cover_calendar_days_including_today() {
        let now = stamp("2026-03-09T02:00:00Z");
        let range = RangeSpec {
            last: Some("2d"),
            ..RangeSpec::default()
        }
        .resolve(now, &New_York, None)
        .unwrap();
        assert_eq!(range.since, Some(stamp("2026-03-07T05:00:00Z")));
        assert_eq!(range.until_exclusive, Some(stamp("2026-03-09T04:00:00Z")));
        assert_eq!(
            RangeSpec::default()
                .resolve(now, &New_York, Some(2))
                .unwrap(),
            range
        );
        assert_eq!(
            RangeSpec::default().resolve(now, &New_York, None).unwrap(),
            Range::default()
        );
    }

    #[test]
    fn explicit_offsets_are_instants_and_until_dates_include_the_whole_day() {
        let range = RangeSpec {
            since: Some("2026-06-01T12:00:00+02:00"),
            until: Some("2026-06-01T10:00:00.000000001Z"),
            last: None,
        }
        .resolve(Utc::now(), &Utc, None)
        .unwrap();
        assert_eq!(range.since, Some(stamp("2026-06-01T10:00:00Z")));
        assert_eq!(
            range.until_exclusive,
            Some(stamp("2026-06-01T10:00:00.000000001Z"))
        );
        let dates = RangeSpec {
            since: Some("2026-06-01"),
            until: Some("2026-06-01"),
            last: None,
        }
        .resolve(Utc::now(), &Utc, None)
        .unwrap();
        assert_eq!(
            (dates.until_exclusive.unwrap() - dates.since.unwrap()).num_days(),
            1
        );
    }

    #[test]
    fn nonexistent_midnights_and_skipped_dates_advance_to_the_first_existing_instant() {
        assert_eq!(
            midnight(NaiveDate::from_ymd_opt(2018, 11, 4).unwrap(), &Sao_Paulo).unwrap(),
            stamp("2018-11-04T03:00:00Z")
        );
        let skipped = midnight(NaiveDate::from_ymd_opt(2011, 12, 30).unwrap(), &Apia).unwrap();
        assert_eq!(
            skipped,
            midnight(NaiveDate::from_ymd_opt(2011, 12, 31).unwrap(), &Apia).unwrap()
        );
    }

    #[test]
    fn invalid_ranges_and_unbounded_integer_inputs_return_errors() {
        for last in [
            "0d",
            "-1d",
            "7",
            "1y",
            "18446744073709551615w",
            "18446744073709551615d",
        ] {
            assert!(
                RangeSpec {
                    last: Some(last),
                    ..RangeSpec::default()
                }
                .resolve(Utc::now(), &Utc, None)
                .is_err()
            );
        }
        for (since, until) in [
            ("2026-02-30", "2026-03-01"),
            ("2026-06-02", "2026-06-01T00:00:00Z"),
            ("tomorrow", "2026-06-01"),
        ] {
            assert!(
                RangeSpec {
                    since: Some(since),
                    until: Some(until),
                    last: None
                }
                .resolve(Utc::now(), &Utc, None)
                .is_err()
            );
        }
        assert!(
            RangeSpec {
                last: Some("7d"),
                since: Some("2026-06-01"),
                until: None
            }
            .resolve(Utc::now(), &Utc, None)
            .is_err()
        );
    }

    #[test]
    fn calendar_buckets_handle_iso_years_and_leap_days() {
        let date = NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
        let week = bucket(date, GroupBy::Week).unwrap();
        assert_eq!(week, NaiveDate::from_ymd_opt(2026, 12, 28).unwrap());
        assert_eq!(week.iso_week().year(), 2026);
        assert_eq!(
            bucket(
                NaiveDate::from_ymd_opt(2024, 2, 29).unwrap(),
                GroupBy::Month
            )
            .unwrap()
            .day(),
            1
        );
        assert_eq!(
            New_York
                .with_ymd_and_hms(2026, 3, 8, 0, 0, 0)
                .unwrap()
                .date_naive(),
            NaiveDate::from_ymd_opt(2026, 3, 8).unwrap()
        );
    }
}
