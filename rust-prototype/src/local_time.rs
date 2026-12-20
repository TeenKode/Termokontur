//! Local school dates from the host's IANA zoneinfo files.
use super::*;
use std::cell::RefCell;
use tz::{DateTime, TimeZone};

type TimeResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

thread_local! {
    static CACHE: RefCell<Option<(String,TimeZone)>> = const { RefCell::new(None) };
}

fn with_zone<T>(key: &str, apply: impl FnOnce(&TimeZone) -> TimeResult<T>) -> TimeResult<T> {
    CACHE.with(|cache| {
        let mut entry = cache.borrow_mut();
        if entry.as_ref().is_none_or(|(name, _)| name != key) {
            if key.is_empty()
                || key.split('/').any(|part| {
                    part.is_empty()
                        || part == "."
                        || part == ".."
                        || !part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"+-._".contains(&b))
                })
            {
                return Err("Invalid zone key".into());
            }
            let zone = if key == "UTC" {
                TimeZone::utc()
            } else {
                let root = std::env::var_os("TZDIR")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("/usr/share/zoneinfo"));
                let data = std::fs::read(root.join(key))?;
                TimeZone::from_tz_data(&data)?
            };
            *entry = Some((key.into(), zone));
        }
        apply(&entry.as_ref().expect("zone cached").1)
    })
}

pub(super) fn is_valid_zone(key: &str) -> bool {
    with_zone(key, |_| Ok(())).is_ok()
}

pub(crate) fn local_zone(conn: &Connection) -> rusqlite::Result<String> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM settings WHERE key='timezone'", [], |r| {
            r.get(0)
        })
        .optional()?;
    let key = value
        .or_else(|| std::env::var("TERMOKONTUR_TZ").ok())
        .unwrap_or_default();
    Ok(if with_zone(key.trim(), |_| Ok(())).is_ok() {
        key.trim().to_owned()
    } else {
        "UTC".into()
    })
}

pub(crate) fn local_day(zone: &str, timestamp: i64) -> TimeResult<String> {
    with_zone(zone, |tz| {
        let dt = DateTime::from_timespec(timestamp, 0, tz.as_ref())?;
        Ok(format!(
            "{:04}-{:02}-{:02}",
            dt.year(),
            dt.month(),
            dt.month_day()
        ))
    })
}

/// Format an observed instant as Python's astimezone(zone).isoformat(sep=" ").
/// Historical rows without an offset represent UTC, not local wall time.
pub(super) fn report_timestamp(zone: &str, value: &str) -> TimeResult<String> {
    use chrono::{DateTime as ChronoTime, NaiveDateTime};
    let instant = match ChronoTime::parse_from_rfc3339(value) {
        Ok(dt) => dt.to_utc(),
        Err(_) => NaiveDateTime::parse_from_str(&value.replace(' ', "T"), "%Y-%m-%dT%H:%M:%S%.f")?.and_utc(),
    };
    with_zone(zone, |tz| {
        let local = DateTime::from_timespec(instant.timestamp(), instant.timestamp_subsec_nanos(), tz.as_ref())?;
        let offset = local.local_time_type().ut_offset();
        let magnitude = offset.unsigned_abs();
        let micros = instant.timestamp_subsec_micros();
        let fraction = if micros == 0 { String::new() } else { format!(".{micros:06}") };
        Ok(format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}{fraction}{}{:02}:{:02}{}",
            local.year(), local.month(), local.month_day(), local.hour(), local.minute(), local.second(),
            if offset < 0 { '-' } else { '+' }, magnitude / 3600, magnitude / 60 % 60,
            if magnitude.is_multiple_of(60) { String::new() } else { format!(":{:02}", magnitude % 60) }))
    })
}

pub(crate) fn local_date_hhmm_weekday(zone: &str, timestamp: i64) -> TimeResult<(String, String, i64)> {
    with_zone(zone, |tz| {
        let dt = DateTime::from_timespec(timestamp, 0, tz.as_ref())?;
        let date = format!("{:04}-{:02}-{:02}", dt.year(), dt.month(), dt.month_day());
        let hhmm = format!("{:02}:{:02}", dt.hour(), dt.minute());
        let weekday = (i64::from(dt.week_day()) + 6) % 7;
        Ok((date, hhmm, weekday))
    })
}

pub(crate) fn day_bounds(zone: &str, now: i64) -> TimeResult<(i64, i64)> {
    let today = local_day(zone, now)?;
    let boundary = |mut left: i64, mut right: i64, after: bool| -> TimeResult<i64> {
        while left < right {
            let mid = left + (right - left) / 2;
            let date = local_day(zone, mid)?;
            if date < today || (after && date == today) {
                left = mid + 1;
            } else {
                right = mid;
            }
        }
        Ok(left)
    };
    Ok((
        boundary(now - 172800, now, false)?,
        boundary(now, now + 172800, true)?,
    ))
}

pub(crate) fn local_time_unix(
    zone: &str,
    day_start: i64,
    day_end: i64,
    hour: u8,
    minute: u8,
) -> TimeResult<i64> {
    with_zone(zone, |tz| {
        let target = (hour, minute);
        let mut prev = day_start;
        let mut cursor = day_start;
        while cursor < day_end {
            let dt = DateTime::from_timespec(cursor, 0, tz.as_ref())?;
            if (dt.hour(), dt.minute()) >= target {
                break;
            }
            prev = cursor;
            cursor = (cursor + 900).min(day_end);
        }
        let mut left = prev;
        let mut right = cursor;
        while left < right {
            let mid = left + (right - left) / 2;
            let dt = DateTime::from_timespec(mid, 0, tz.as_ref())?;
            if (dt.hour(), dt.minute()) < target {
                left = mid + 1;
            } else {
                right = mid;
            }
        }
        Ok(left)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn workbook_local_time_uses_the_instant_including_dst_offset_and_fraction() {
        for (zone, stamp, expected) in [
            ("Asia/Vladivostok", "2026-02-02T01:30:00+00:00", "2026-02-02 11:30:00+10:00"),
            ("America/New_York", "2026-07-01T03:00:05.12Z", "2026-06-30 23:00:05.120000-04:00"),
            ("America/New_York", "2026-01-01 03:00:05", "2025-12-31 22:00:05-05:00"),
            ("Asia/Kathmandu", "2026-01-01T06:00:00+05:45", "2026-01-01 06:00:00+05:45"),
        ] { assert_eq!(report_timestamp(zone, stamp).unwrap(), expected); }
    }
    #[test]
    fn local_midnight_and_clock_changes() {
        assert_eq!(
            local_day("Asia/Vladivostok", 1_767_189_600).unwrap(),
            "2026-01-01"
        );
        assert_eq!(
            local_day("Asia/Vladivostok", 1_767_189_599).unwrap(),
            "2025-12-31"
        );
        for (now, hours) in [(1743336000, 23), (1761480000, 25)] {
            let (start, end) = day_bounds("Europe/Berlin", now).unwrap();
            assert_eq!(end - start, hours * 3600);
        }
        assert!(local_day("../UTC", 0).is_err());
    }

    #[test]
    fn local_time_unix_respects_zone_and_dst() {
        let (start, end) = day_bounds("Asia/Vladivostok", 1_767_189_600).unwrap();
        let nine = local_time_unix("Asia/Vladivostok", start, end, 9, 0).unwrap();
        assert_eq!(nine - start, 9 * 3600);

        // Europe/Berlin autumn fallback (2025-10-26, 25h day): fold=0 is the first 02:05/02:30 (UTC+2).
        let (dst_start, dst_end) = day_bounds("Europe/Berlin", 1_761_480_000).unwrap();
        let t_0205 = local_time_unix("Europe/Berlin", dst_start, dst_end, 2, 5).unwrap();
        assert_eq!(t_0205 - dst_start, 2 * 3600 + 300);
        let t_0230 = local_time_unix("Europe/Berlin", dst_start, dst_end, 2, 30).unwrap();
        assert_eq!(t_0230 - dst_start, 2 * 3600 + 1800);
        let t_0900 = local_time_unix("Europe/Berlin", dst_start, dst_end, 9, 0).unwrap();
        assert_eq!(t_0900 - dst_start, 10 * 3600);

        // Europe/Berlin spring forward (2025-03-30, 23h day): skipped 02:30 moves to 03:00 (2h after midnight).
        let (sp_start, sp_end) = day_bounds("Europe/Berlin", 1_743_336_000).unwrap();
        let t_skipped = local_time_unix("Europe/Berlin", sp_start, sp_end, 2, 30).unwrap();
        assert_eq!(t_skipped - sp_start, 2 * 3600);
    }
}
