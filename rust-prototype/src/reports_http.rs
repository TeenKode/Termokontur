//! Coverage, climate and historical staff assignments by local school days.
use super::*;
use rusqlite::{params_from_iter, types::Value as SqlValue, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

const MAX_DAYS: usize = 366;

struct DeviceInfo {
    created: i64,
    last_complete: Option<i64>,
    scheduled: Option<i64>,
    measure: i64,
}

struct RoomRow {
    id: i64,
    building: String,
    name: String,
    min_temp: f64,
    max_temp: f64,
    started_at: String,
}

struct MeasurementAgg {
    readings: i64,
    average: f64,
    minimum: f64,
    maximum: f64,
    deviations: i64,
    source: String,
    reporter: String,
    observed_at: String,
}

struct HumidityAgg {
    average: f64,
    readings: i64,
    minimum: f64,
    maximum: f64,
}

#[derive(Clone)]
struct RoomDailyRecord {
    date: String,
    room_id: i64,
    building: String,
    room: String,
    average: Option<f64>,
    minimum: Option<f64>,
    maximum: Option<f64>,
    humidity_average: Option<f64>,
    humidity_minimum: Option<f64>,
    humidity_maximum: Option<f64>,
    humidity_readings: i64,
    readings: i64,
    deviations: i64,
    expected: bool,
    waiting_until: Option<i64>,
    out_of_range: bool,
    source: Option<String>,
    reporter: Option<String>,
    reporter_name: Option<String>,
    measured_at: Option<String>,
    min_limit: f64,
    max_limit: f64,
}

impl RoomDailyRecord {
    fn to_json(&self) -> Value {
        json!({
            "date": self.date,
            "room_id": self.room_id,
            "building": self.building,
            "room": self.room,
            "average": self.average,
            "minimum": self.minimum,
            "maximum": self.maximum,
            "humidity_average": self.humidity_average,
            "humidity_minimum": self.humidity_minimum,
            "humidity_maximum": self.humidity_maximum,
            "humidity_readings": self.humidity_readings,
            "readings": self.readings,
            "deviations": self.deviations,
            "expected": self.expected,
            "waiting_until": self.waiting_until,
            "out_of_range": self.out_of_range,
            "source": self.source,
            "reporter": self.reporter,
            "reporter_name": self.reporter_name,
            "measured_at": self.measured_at,
            "min_limit": self.min_limit,
            "max_limit": self.max_limit,
        })
    }
}

// Python round(binary64, ndigits) rounds the original float, not value * 10^n.
// Fixed-precision formatting rounds directly to nearest decimal, ties to even.
fn decimal_round(value: f64, places: usize) -> f64 {
    format!("{value:.places$}").parse().expect("formatted f64")
}
fn round1(value: f64) -> f64 { decimal_round(value, 1) }
fn round2(value: f64) -> f64 { decimal_round(value, 2) }

fn average(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        None
    } else {
        Some(round2(values.iter().sum::<f64>() / values.len() as f64))
    }
}

fn valid_iso_date(conn: &Connection, value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    if !bytes
        .iter()
        .enumerate()
        .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
    {
        return false;
    }
    conn.query_row("SELECT date(?1)", [value], |r| r.get::<_, Option<String>>(0))
        .ok()
        .flatten()
        .as_deref()
        == Some(value)
}

fn days_between(conn: &Connection, start: &str, end: &str) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT CAST(julianday(?2) - julianday(?1) AS INTEGER)",
        [start, end],
        |r| r.get(0),
    )
}

fn add_days(conn: &Connection, day: &str, offset: usize) -> rusqlite::Result<String> {
    conn.query_row(
        "SELECT date(?1, ?2)",
        rusqlite::params![day, format!("+{offset} days")],
        |r| r.get(0),
    )
}

fn day_dow(conn: &Connection, day: &str) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT (CAST(strftime('%w', ?1) AS INTEGER) + 6) % 7",
        [day],
        |r| r.get(0),
    )
}

fn local_boundary(zone: &str, day: &str, around: i64) -> Result<i64, Box<dyn Error + Send + Sync>> {
    let mut lo = around - 4 * 86_400;
    let mut hi = around + 4 * 86_400;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if super::local_day(zone, mid)?.as_str() < day {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(lo)
}

fn utc_iso(conn: &Connection, epoch: i64) -> rusqlite::Result<String> {
    conn.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%S+00:00', ?1, 'unixepoch')",
        [epoch],
        |r| r.get(0),
    )
}

fn parse_epoch(conn: &Connection, value: &str) -> Option<i64> {
    conn.query_row("SELECT CAST(strftime('%s', ?1) AS INTEGER)", [value], |r| r.get(0))
        .ok()
}

fn setting(conn: &Connection, key: &str, default: &str) -> rusqlite::Result<String> {
    Ok(conn
        .query_row("SELECT value FROM settings WHERE key=?", [key], |r| r.get(0))
        .optional()?
        .unwrap_or_else(|| default.to_owned()))
}

fn expected_for_day(calendar: &Value, default_days: &[i64], building: &str, day: &str, dow: i64) -> bool {
    if let Some(exceptions) = calendar.get("exceptions").and_then(Value::as_array) {
        for specific in [true, false] {
            if let Some(rule) = exceptions.iter().find(|rule| {
                let name = rule.get("building").and_then(Value::as_str).unwrap_or("");
                (if specific {
                    name == building && !building.is_empty()
                } else {
                    name.is_empty()
                }) && rule.get("start").and_then(Value::as_str).is_some_and(|s| s <= day)
                    && rule.get("end").and_then(Value::as_str).is_some_and(|e| e >= day)
            }) {
                return rule.get("expected").and_then(Value::as_bool).unwrap_or(false);
            }
        }
    }
    let weekday = calendar
        .get("weekly")
        .and_then(|w| w.get(building))
        .and_then(Value::as_array)
        .map(|v| v.iter().filter_map(Value::as_i64).collect::<Vec<_>>());
    weekday.unwrap_or_else(|| default_days.to_vec()).contains(&dow)
}

fn display_name(first: Option<&str>, last: Option<&str>, username: Option<&str>, uid: &str) -> String {
    let full = [first.unwrap_or(""), last.unwrap_or("")]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = full.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    match username {
        Some(u) if !u.is_empty() => format!("@{u}"),
        _ => format!("MAX ID {uid}"),
    }
}

fn waiting_until(devices: &[DeviceInfo], starts: i64, ends: i64, now: i64) -> Option<i64> {
    let mut best: Option<i64> = None;
    for dev in devices {
        if dev.created >= ends || dev.last_complete.unwrap_or(0) >= ends {
            continue;
        }
        let Some(scheduled) = dev.scheduled else {
            continue;
        };
        let deadline = scheduled.saturating_add(dev.measure.saturating_mul(2).clamp(900, 3600));
        if deadline > now.max(starts) {
            best = Some(best.map_or(deadline, |cur| cur.max(deadline)));
        }
    }
    best
}

fn aggregate(rows: &[&RoomDailyRecord]) -> Value {
    let measured: Vec<&RoomDailyRecord> = rows.iter().copied().filter(|r| r.average.is_some()).collect();
    let humidity_rows: Vec<&RoomDailyRecord> = rows
        .iter()
        .copied()
        .filter(|r| r.humidity_average.is_some())
        .collect();
    let expected_count: i64 = rows.iter().filter(|r| r.expected).count() as i64;
    let completed: i64 = measured.iter().filter(|r| r.expected).count() as i64;
    let awaiting: i64 = rows
        .iter()
        .filter(|r| r.expected && r.average.is_none() && r.waiting_until.is_some())
        .count() as i64;
    let sync_pending: i64 = rows.iter().filter(|r| r.waiting_until.is_some()).count() as i64;
    let coverage = if expected_count > 0 {
        Some(round1(100.0 * completed as f64 / expected_count as f64))
    } else {
        None
    };
    let avg_vals: Vec<f64> = measured.iter().filter_map(|r| r.average).collect();
    let min_val = measured
        .iter()
        .filter_map(|r| r.minimum)
        .reduce(f64::min);
    let max_val = measured
        .iter()
        .filter_map(|r| r.maximum)
        .reduce(f64::max);
    let hum_vals: Vec<f64> = humidity_rows
        .iter()
        .filter_map(|r| r.humidity_average)
        .collect();
    let hum_min = humidity_rows
        .iter()
        .filter_map(|r| r.humidity_minimum)
        .reduce(f64::min);
    let hum_max = humidity_rows
        .iter()
        .filter_map(|r| r.humidity_maximum)
        .reduce(f64::max);

    json!({
        "rooms_total": expected_count,
        "rooms_measured": completed,
        "missing": expected_count - completed - awaiting,
        "awaiting": awaiting,
        "sync_pending": sync_pending,
        "coverage": coverage,
        "average": average(&avg_vals),
        "minimum": min_val,
        "maximum": max_val,
        "humidity_average": average(&hum_vals),
        "humidity_minimum": hum_min,
        "humidity_maximum": hum_max,
        "humidity_readings": humidity_rows.iter().map(|r| r.humidity_readings).sum::<i64>(),
        "humidity_rooms": humidity_rows.len() as i64,
        "out_of_range": measured.iter().filter(|r| r.out_of_range).count() as i64,
        "deviations": measured.iter().map(|r| r.deviations).sum::<i64>(),
        "readings": measured.iter().map(|r| r.readings).sum::<i64>(),
    })
}

pub(crate) fn build_report(
    conn: &Connection,
    scope: &str,
    now: i64,
    query: &HashMap<String, String>,
) -> Result<Result<Value, Response>, Box<dyn Error + Send + Sync>> {
    let mut errors = Vec::new();
    let start = match query.get("start") {
        Some(v) => v.as_str(),
        None => {
            errors.push(json!({"type":"missing","loc":["query","start"],"msg":"Field required","input":null}));
            ""
        }
    };
    let end = match query.get("end") {
        Some(v) => v.as_str(),
        None => {
            errors.push(json!({"type":"missing","loc":["query","end"],"msg":"Field required","input":null}));
            ""
        }
    };
    let requested = query.get("building").map(String::as_str).unwrap_or("");
    if requested.chars().count() > 100 {
        errors.push(json!({"type":"string_too_long","loc":["query","building"],"msg":"String should have at most 100 characters","input":requested,"ctx":{"max_length":100}}));
    }
    if !errors.is_empty() {
        return Ok(Err(invalid(errors)));
    }
    if !scope.is_empty() && !requested.is_empty() && requested != scope {
        return Ok(Err(error(StatusCode::FORBIDDEN, "Отчёт доступен только по вашему корпусу")));
    }
    let building = if scope.is_empty() { requested } else { scope };

    if !valid_iso_date(conn, start) || !valid_iso_date(conn, end) {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Укажите даты начала и окончания в формате ГГГГ-ММ-ДД",
        )));
    }
    let zone = local_zone(conn)?;
    let today = local_day(&zone, now)?;
    let span = days_between(conn, start, end)?;
    if span < 0 || span as usize >= MAX_DAYS || end > today.as_str() {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Выберите период до сегодняшнего дня, не более 366 дней",
        )));
    }

    let day_count = (span + 1) as usize;
    let start_epoch_approx = parse_epoch(conn, &format!("{start}T00:00:00Z")).unwrap_or(now);
    let mut days = Vec::with_capacity(day_count);
    let mut dates = Vec::with_capacity(day_count + 1);
    let mut epochs = Vec::with_capacity(day_count + 1);
    let mut boundaries = Vec::with_capacity(day_count + 1);
    let mut utc_prefixes = Vec::with_capacity(day_count + 1);
    let mut dows = Vec::with_capacity(day_count);

    for offset in 0..=day_count {
        let d = add_days(conn, start, offset)?;
        let ep = local_boundary(&zone, &d, start_epoch_approx + (offset as i64) * 86_400)?;
        let b = utc_iso(conn, ep)?;
        let pref = b.strip_suffix("+00:00").unwrap_or(&b).to_owned();
        if offset < day_count {
            dows.push(day_dow(conn, &d)?);
            days.push(d.clone());
        }
        dates.push(d);
        epochs.push(ep);
        boundaries.push(b);
        utc_prefixes.push(pref);
    }

    let start_utc = &boundaries[0];
    let end_utc = &boundaries[day_count];

    let calendar: Value =
        serde_json::from_str(&setting(conn, "school_calendar", "{}")?).unwrap_or_else(|_| json!({}));
    let default_days: Vec<i64> = setting(
        conn,
        "reminder_days",
        &std::env::var("TERMOKONTUR_REMINDER_DAYS").unwrap_or_else(|_| "0,1,2,3,4".into()),
    )?
    .split(',')
    .filter_map(|s| s.trim().parse::<i64>().ok())
    .collect();

    let mut rooms = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, building, name, min_temp, max_temp,
                    MIN(created_at, COALESCE(
                        (SELECT MIN(observed_at) FROM readings WHERE room_id=rooms.id),
                        created_at
                    )) AS started_at
             FROM rooms WHERE (?1='' OR building=?1)
             ORDER BY building COLLATE NOCASE, name COLLATE NOCASE, id",
        )?;
        for row in stmt.query_map([building], |r| {
            Ok(RoomRow {
                id: r.get(0)?,
                building: r.get(1)?,
                name: r.get(2)?,
                min_temp: r.get(3)?,
                max_temp: r.get(4)?,
                started_at: r.get(5)?,
            })
        })? {
            rooms.push(row?);
        }
    }

    let mut activity: HashMap<i64, Vec<(String, bool)>> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT a.room_id, a.changed_at, a.active FROM room_activity a
             JOIN rooms p ON p.id=a.room_id
             WHERE a.changed_at<?1 AND (?2='' OR p.building=?2)
             ORDER BY a.room_id, a.changed_at, a.id",
        )?;
        for row in stmt.query_map(rusqlite::params![end_utc, building], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)? != 0))
        })? {
            let (room_id, changed_at, active) = row?;
            activity.entry(room_id).or_default().push((changed_at, active));
        }
    }

    let mut profiles: HashMap<String, String> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT user_id, first_name, last_name, username FROM max_users")?;
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })? {
            let (uid, first, last, username) = row?;
            let disp = display_name(first.as_deref(), last.as_deref(), username.as_deref(), &uid);
            profiles.insert(uid, disp);
        }
    }

    let values_clause = vec!["(?,?,?,?,?)"; day_count].join(",");
    let day_windows = format!(
        "WITH days(day, begins, ends, starts_epoch, ends_epoch) AS (VALUES {values_clause})"
    );
    let mut scoped_params: Vec<SqlValue> = Vec::with_capacity(day_count * 5 + 2);
    for i in 0..day_count {
        scoped_params.push(SqlValue::Text(days[i].clone()));
        scoped_params.push(SqlValue::Text(utc_prefixes[i].clone()));
        scoped_params.push(SqlValue::Text(utc_prefixes[i + 1].clone()));
        scoped_params.push(SqlValue::Integer(epochs[i]));
        scoped_params.push(SqlValue::Integer(epochs[i + 1]));
    }
    scoped_params.push(SqlValue::Text(building.to_owned()));
    scoped_params.push(SqlValue::Text(building.to_owned()));
    let n_param_b1 = day_count * 5 + 1;
    let n_param_b2 = day_count * 5 + 2;

    let mut measurements: HashMap<(i64, String), MeasurementAgg> = HashMap::new();
    {
        let sql = format!(
            "{day_windows},
            aggregate AS (
                SELECT p.id AS room_id, d.day, COUNT(*) AS readings, AVG(r.value) AS average,
                       MIN(r.value) AS minimum, MAX(r.value) AS maximum,
                       SUM(r.value<p.min_temp OR r.value>p.max_temp) AS deviations,
                       (SELECT id FROM readings
                        WHERE room_id=p.id AND observed_at>=d.begins AND observed_at<d.ends
                        ORDER BY observed_at DESC, id DESC LIMIT 1) AS latest_id
                FROM days d CROSS JOIN rooms p JOIN readings r
                  ON r.room_id=p.id AND r.observed_at>=d.begins AND r.observed_at<d.ends
                WHERE (?{n_param_b1}='' OR p.building=?{n_param_b2})
                GROUP BY p.id, d.day
            )
            SELECT a.room_id, a.day, a.readings, a.average, a.minimum, a.maximum, a.deviations,
                   r.source, r.reporter, r.observed_at
            FROM aggregate a JOIN readings r ON r.id=a.latest_id"
        );
        let mut stmt = conn.prepare(&sql)?;
        for row in stmt.query_map(params_from_iter(scoped_params.iter()), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                MeasurementAgg {
                    readings: r.get(2)?,
                    average: r.get(3)?,
                    minimum: r.get(4)?,
                    maximum: r.get(5)?,
                    deviations: r.get(6)?,
                    source: r.get(7)?,
                    reporter: r.get(8)?,
                    observed_at: r.get(9)?,
                },
            ))
        })? {
            let (room_id, day, agg) = row?;
            measurements.insert((room_id, day), agg);
        }
    }

    let mut authors: HashMap<(String, String), HashSet<i64>> = HashMap::new();
    let mut authored: HashMap<String, i64> = HashMap::new();
    {
        let sql = format!(
            "{day_windows}
            SELECT p.id AS room_id, d.day, substr(r.reporter,5) AS user_id, COUNT(*) AS readings
            FROM days d CROSS JOIN rooms p JOIN readings r
              ON r.room_id=p.id AND r.observed_at>=d.begins AND r.observed_at<d.ends
            WHERE (?{n_param_b1}='' OR p.building=?{n_param_b2}) AND r.source='max' AND substr(r.reporter,1,4)='MAX:'
            GROUP BY p.id, d.day, user_id"
        );
        let mut stmt = conn.prepare(&sql)?;
        for row in stmt.query_map(params_from_iter(scoped_params.iter()), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })? {
            let (room_id, day, uid, count) = row?;
            authors.entry((uid.clone(), day)).or_default().insert(room_id);
            *authored.entry(uid).or_insert(0) += count;
        }
    }

    let mut assignments: Vec<(String, i64, String, Option<String>)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT a.user_id, a.room_id, a.starts_at, a.ends_at
             FROM max_binding_periods a JOIN rooms p ON p.id=a.room_id
             WHERE (?1='' OR p.building=?1) AND a.starts_at<?2 AND (a.ends_at IS NULL OR a.ends_at>?3)
                   AND (a.ends_at IS NULL OR a.starts_at<a.ends_at)
             ORDER BY a.user_id, p.building, p.name, a.starts_at",
        )?;
        for row in stmt.query_map(rusqlite::params![building, end_utc, start_utc], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })? {
            assignments.push(row?);
        }
    }

    let history_start: Option<String> = conn
        .query_row(
            "SELECT value FROM app_state WHERE key='binding_history_since'",
            [],
            |r| r.get(0),
        )
        .optional()?;

    let mut devices_by_room: HashMap<i64, Vec<DeviceInfo>> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT d.room_id, d.config, d.config_version, d.created_at, d.last_seen,
                    d.last_complete_sync, d.next_send_hint, h.config
             FROM sensor_devices d
             JOIN rooms r ON r.id=d.room_id
             LEFT JOIN sensor_config_history h ON h.device_id=d.id AND h.version=d.config_version
             WHERE d.token_hash IS NOT NULL AND d.enabled=1 AND r.active=1 AND d.config!='null'
                   AND (?1='' OR r.building=?1)",
        )?;
        for row in stmt.query_map([building], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<i64>>(6)?,
                r.get::<_, Option<String>>(7)?,
            ))
        })? {
            let (room_id, raw, version, created_str, last_seen, last_complete, hint, previous) = row?;
            let Ok(mut cfg) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if !cfg.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
                continue;
            }
            let created = parse_epoch(conn, &created_str).unwrap_or(0);
            if last_seen.is_some() && cfg.get("version").and_then(Value::as_i64) != Some(version) {
                cfg = previous
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .unwrap_or(Value::Null);
            }
            let scheduled = hint.or_else(|| {
                let seen = last_complete.filter(|v| *v != 0).unwrap_or(created);
                cfg.get("send_s")
                    .and_then(Value::as_i64)
                    .map(|seconds| seen.saturating_add(seconds))
            });
            let measure = cfg.get("measure_s").and_then(Value::as_i64).unwrap_or(1800);
            devices_by_room.entry(room_id).or_default().push(DeviceInfo {
                created,
                last_complete,
                scheduled,
                measure,
            });
        }
    }

    let mut humidity: HashMap<(i64, String), HumidityAgg> = HashMap::new();
    {
        let sql = format!(
            "{day_windows}
            SELECT r.room_id, d.day, AVG(r.humidity) AS average, COUNT(*) AS readings,
                   MIN(r.humidity) AS minimum, MAX(r.humidity) AS maximum
            FROM days d CROSS JOIN sensor_records r JOIN rooms p ON p.id=r.room_id
            WHERE r.measured_at>=d.starts_epoch AND r.measured_at<d.ends_epoch
              AND r.humidity IS NOT NULL AND r.error='' AND (?{n_param_b1}='' OR p.building=?{n_param_b2})
            GROUP BY r.room_id, d.day"
        );
        let mut stmt = conn.prepare(&sql)?;
        for row in stmt.query_map(params_from_iter(scoped_params.iter()), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                HumidityAgg {
                    average: r.get(2)?,
                    readings: r.get(3)?,
                    minimum: r.get(4)?,
                    maximum: r.get(5)?,
                },
            ))
        })? {
            let (room_id, day, agg) = row?;
            humidity.insert((room_id, day), agg);
        }
    }

    let room_map: HashMap<i64, &RoomRow> = rooms.iter().map(|r| (r.id, r)).collect();
    let day_index: HashMap<&str, usize> = days
        .iter()
        .enumerate()
        .map(|(i, d)| (d.as_str(), i))
        .collect();

    let mut room_daily: Vec<RoomDailyRecord> = Vec::new();
    let mut missing: Vec<Value> = Vec::new();
    let mut by_room_idx: HashMap<i64, Vec<usize>> = HashMap::new();
    let mut by_day_idx: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut by_building_day_idx: HashMap<(String, usize), Vec<usize>> = HashMap::new();
    let mut building_rooms: BTreeMap<String, Vec<&RoomRow>> = BTreeMap::new();

    for room in &rooms {
        let events = activity.get(&room.id).map(Vec::as_slice).unwrap_or(&[]);
        let mut ev_idx = 0usize;
        let mut active = true;
        for (i, day) in days.iter().enumerate() {
            let begins = &boundaries[i];
            let ends = &boundaries[i + 1];
            while ev_idx < events.len() && events[ev_idx].0.as_str() <= begins.as_str() {
                active = events[ev_idx].1;
                ev_idx += 1;
            }
            let mut active_any = active;
            while ev_idx < events.len() && events[ev_idx].0.as_str() < ends.as_str() {
                active = events[ev_idx].1;
                active_any |= active;
                ev_idx += 1;
            }
            let scheduled = room.started_at.as_str() < ends.as_str() && active_any;
            let key = (room.id, day.clone());
            let readings = measurements.get(&key);
            let wet = humidity.get(&key);
            if !scheduled && readings.is_none() && wet.is_none() {
                continue;
            }
            let expected = scheduled && expected_for_day(&calendar, &default_days, &room.building, day, dows[i]);
            let waiting = if expected {
                devices_by_room
                    .get(&room.id)
                    .and_then(|devs| waiting_until(devs, epochs[i], epochs[i + 1], now))
            } else {
                None
            };
            let avg = readings.map(|r| round2(r.average));
            let abnormal = avg.is_some_and(|a| !(room.min_temp <= a && a <= room.max_temp));
            let reporter_name = readings.map(|r| {
                if r.source == "max" {
                    let uid = r.reporter.strip_prefix("MAX:").unwrap_or("");
                    profiles
                        .get(uid)
                        .cloned()
                        .unwrap_or_else(|| format!("MAX ID {uid}"))
                } else if r.source == "ha" {
                    "Автоматический датчик".to_owned()
                } else {
                    "Администратор панели".to_owned()
                }
            });

            let idx = room_daily.len();
            let rec = RoomDailyRecord {
                date: day.clone(),
                room_id: room.id,
                building: room.building.clone(),
                room: room.name.clone(),
                average: avg,
                minimum: readings.map(|r| r.minimum),
                maximum: readings.map(|r| r.maximum),
                humidity_average: wet.map(|w| round2(w.average)),
                humidity_minimum: wet.map(|w| w.minimum),
                humidity_maximum: wet.map(|w| w.maximum),
                humidity_readings: wet.map_or(0, |w| w.readings),
                readings: readings.map_or(0, |r| r.readings),
                deviations: readings.map_or(0, |r| r.deviations),
                expected,
                waiting_until: waiting,
                out_of_range: abnormal,
                source: readings.map(|r| r.source.clone()),
                reporter: readings.map(|r| r.reporter.clone()),
                reporter_name,
                measured_at: readings.map(|r| r.observed_at.clone()),
                min_limit: room.min_temp,
                max_limit: room.max_temp,
            };
            if readings.is_none() && expected && waiting.is_none() {
                missing.push(json!({
                    "date": day,
                    "room_id": room.id,
                    "building": room.building,
                    "room": room.name,
                }));
            }
            room_daily.push(rec);
            by_room_idx.entry(room.id).or_default().push(idx);
            by_day_idx.entry(i).or_default().push(idx);
            by_building_day_idx
                .entry((room.building.clone(), i))
                .or_default()
                .push(idx);
        }
        if by_room_idx.contains_key(&room.id) {
            building_rooms.entry(room.building.clone()).or_default().push(room);
        }
    }

    let daily_rows: Vec<Value> = (0..day_count)
        .map(|i| {
            let slice: Vec<&RoomDailyRecord> = by_day_idx
                .get(&i)
                .map(|idxs| idxs.iter().map(|&idx| &room_daily[idx]).collect())
                .unwrap_or_default();
            let mut obj = aggregate(&slice);
            obj["date"] = json!(days[i]);
            obj
        })
        .collect();

    let mut building_daily: Vec<Value> = Vec::new();
    let mut building_summary: Vec<Value> = Vec::new();
    for (b_name, b_rooms) in &building_rooms {
        let mut b_matches = Vec::new();
        for (i, day) in days.iter().enumerate() {
            let slice: Vec<&RoomDailyRecord> = by_building_day_idx
                .get(&(b_name.clone(), i))
                .map(|idxs| idxs.iter().map(|&idx| &room_daily[idx]).collect())
                .unwrap_or_default();
            let mut entry = aggregate(&slice);
            entry["building"] = json!(b_name);
            entry["date"] = json!(day);
            b_matches.push(entry.clone());
            building_daily.push(entry);
        }
        let values: Vec<f64> = b_matches
            .iter()
            .filter_map(|m| m["average"].as_f64())
            .collect();
        let hum_days: Vec<&Value> = b_matches
            .iter()
            .filter(|m| m["humidity_average"].is_number())
            .collect();
        let exp_sum: i64 = b_matches
            .iter()
            .filter_map(|m| m["rooms_total"].as_i64())
            .sum();
        let meas_sum: i64 = b_matches
            .iter()
            .filter_map(|m| m["rooms_measured"].as_i64())
            .sum();
        let cov = if exp_sum > 0 {
            Some(round1(100.0 * meas_sum as f64 / exp_sum as f64))
        } else {
            None
        };
        building_summary.push(json!({
            "building": b_name,
            "rooms": b_rooms.len() as i64,
            "average": average(&values),
            "humidity_average": average(&hum_days.iter().filter_map(|m| m["humidity_average"].as_f64()).collect::<Vec<_>>()),
            "humidity_minimum": hum_days.iter().filter_map(|m| m["humidity_minimum"].as_f64()).reduce(f64::min),
            "humidity_maximum": hum_days.iter().filter_map(|m| m["humidity_maximum"].as_f64()).reduce(f64::max),
            "humidity_readings": hum_days.iter().filter_map(|m| m["humidity_readings"].as_i64()).sum::<i64>(),
            "coverage": cov,
            "missing": b_matches.iter().filter_map(|m| m["missing"].as_i64()).sum::<i64>(),
            "awaiting": b_matches.iter().filter_map(|m| m["awaiting"].as_i64()).sum::<i64>(),
            "out_of_range": b_matches.iter().filter_map(|m| m["out_of_range"].as_i64()).sum::<i64>(),
        }));
    }

    let mut room_stats: Vec<Value> = Vec::new();
    for room in &rooms {
        let Some(idxs) = by_room_idx.get(&room.id) else {
            continue;
        };
        let records: Vec<&RoomDailyRecord> = idxs.iter().map(|&idx| &room_daily[idx]).collect();
        let measured: Vec<&RoomDailyRecord> = records
            .iter()
            .copied()
            .filter(|r| r.average.is_some())
            .collect();
        let exp: i64 = records.iter().filter(|r| r.expected).count() as i64;
        let comp: i64 = measured.iter().filter(|r| r.expected).count() as i64;
        let await_cnt: i64 = records
            .iter()
            .filter(|r| r.average.is_none() && r.waiting_until.is_some())
            .count() as i64;
        let cov = if exp > 0 {
            Some(round1(100.0 * comp as f64 / exp as f64))
        } else {
            None
        };
        let avg_vals: Vec<f64> = measured.iter().filter_map(|r| r.average).collect();
        room_stats.push(json!({
            "room_id": room.id,
            "building": room.building,
            "room": room.name,
            "days_total": exp,
            "days_measured": comp,
            "days_missing": exp - comp - await_cnt,
            "days_awaiting": await_cnt,
            "coverage": cov,
            "average": average(&avg_vals),
            "minimum": measured.iter().filter_map(|r| r.minimum).reduce(f64::min),
            "maximum": measured.iter().filter_map(|r| r.maximum).reduce(f64::max),
            "out_of_range_days": measured.iter().filter(|r| r.out_of_range).count() as i64,
            "deviations": records.iter().map(|r| r.deviations).sum::<i64>(),
        }));
    }

    let mut assignment_rooms: HashMap<String, HashSet<i64>> = HashMap::new();
    let mut assignment_days: HashMap<String, HashMap<(i64, String), &RoomDailyRecord>> = HashMap::new();
    for (uid, room_id, starts_at, ends_at) in &assignments {
        let Some(idxs) = by_room_idx.get(room_id) else {
            continue;
        };
        for &idx in idxs {
            let rec = &room_daily[idx];
            let i = day_index[rec.date.as_str()];
            if starts_at.as_str() >= boundaries[i + 1].as_str()
                || ends_at.as_deref().is_some_and(|e| e <= boundaries[i].as_str())
            {
                continue;
            }
            assignment_rooms.entry(uid.clone()).or_default().insert(*room_id);
            if rec.expected {
                assignment_days
                    .entry(uid.clone())
                    .or_default()
                    .insert((*room_id, rec.date.clone()), rec);
            }
        }
    }

    let mut all_uids: BTreeSet<String> = assignment_rooms.keys().cloned().collect();
    all_uids.extend(authored.keys().cloned());
    let mut staff_items: Vec<(String, String, Value)> = Vec::new();
    for uid in all_uids {
        let assigned = assignment_rooms.get(&uid);
        let mut names: Vec<String> = assigned
            .into_iter()
            .flatten()
            .filter_map(|rid| room_map.get(rid).map(|r| format!("{} / {}", r.building, r.name)))
            .collect();
        names.sort();
        let slots = assignment_days.get(&uid);
        let slots_len = slots.map_or(0, HashMap::len) as i64;
        let completed = slots.map_or(0, |s| s.values().filter(|r| r.average.is_some()).count()) as i64;
        let await_cnt = slots.map_or(0, |s| {
            s.values()
                .filter(|r| r.average.is_none() && r.waiting_until.is_some())
                .count()
        }) as i64;
        let own: i64 = days
            .iter()
            .map(|d| authors.get(&(uid.clone(), d.clone())).map_or(0, HashSet::len) as i64)
            .sum();
        let days_sub: i64 = days
            .iter()
            .filter(|d| authors.get(&(uid.clone(), (*d).clone())).is_some_and(|s| !s.is_empty()))
            .count() as i64;
        let cov = if slots_len > 0 {
            Some(round1(100.0 * completed as f64 / slots_len as f64))
        } else {
            None
        };
        let name = profiles
            .get(&uid)
            .cloned()
            .unwrap_or_else(|| format!("MAX ID {uid}"));
        let sort_key = name.to_lowercase();
        let entry = json!({
            "user_id": uid,
            "name": name,
            "rooms": names,
            "rooms_count": assigned.map_or(0, HashSet::len) as i64,
            "assigned_room_days": slots_len,
            "measured_room_days": completed,
            "missing_room_days": slots_len - completed - await_cnt,
            "awaiting_room_days": await_cnt,
            "coverage": cov,
            "authored_readings": authored.get(&uid).copied().unwrap_or(0),
            "own_room_days": own,
            "days_with_submission": days_sub,
        });
        staff_items.push((sort_key, uid, entry));
    }
    staff_items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let staff: Vec<Value> = staff_items.into_iter().map(|(_, _, v)| v).collect();

    let all_records: Vec<&RoomDailyRecord> = room_daily.iter().collect();
    let sums = aggregate(&all_records);
    let room_daily_json: Vec<Value> = room_daily.iter().map(RoomDailyRecord::to_json).collect();

    let history_since = history_start
        .as_deref()
        .and_then(|s| parse_epoch(conn, s))
        .and_then(|ts| local_day(&zone, ts).ok());
    let mut note = String::from(
        "Сдача учитывает школьный календарь; температуру может передать любой закреплённый сотрудник или датчик. Пороги задаёт администратор.",
    );
    if let Some(ref since) = history_since {
        if start < since.as_str() {
            note.push_str(&format!(
                " Даты назначений сохраняются с {since}; за более ранние дни доступны записи о внесённых показаниях."
            ));
        }
    }

    let generated_at = utc_iso(conn, now)?;
    Ok(Ok(json!({
        "from": start,
        "to": end,
        "timezone": zone,
        "building": building,
        "generated_at": generated_at,
        "days": day_count,
        "rooms_count": room_stats.len(),
        "summary": sums,
        "daily": daily_rows,
        "building_summary": building_summary,
        "building_daily": building_daily,
        "rooms": room_stats,
        "room_daily": room_daily_json,
        "staff": staff,
        "missing": missing,
        "staff_history_since": history_since,
        "note": note,
    })))
}

pub(super) fn get(
    conn: &Connection,
    scope: &str,
    now: i64,
    query: &HashMap<String, String>,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    match build_report(conn, scope, now, query)? {
        Ok(val) => Ok(([(header::CACHE_CONTROL, "no-store")], Json(val)).into_response()),
        Err(resp) => Ok(resp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn setup_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE app_state(key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE rooms(id INTEGER PRIMARY KEY, building TEXT, floor TEXT, name TEXT, kind TEXT, min_temp REAL, max_temp REAL, active INTEGER, created_at TEXT);
             CREATE TABLE room_activity(id INTEGER PRIMARY KEY, room_id INTEGER, changed_at TEXT, active INTEGER);
             CREATE TABLE readings(id INTEGER PRIMARY KEY, room_id INTEGER, value REAL, observed_at TEXT, source TEXT, reporter TEXT);
             CREATE TABLE max_users(user_id TEXT PRIMARY KEY, first_name TEXT, last_name TEXT, username TEXT);
             CREATE TABLE max_binding_periods(id INTEGER PRIMARY KEY, user_id TEXT, room_id INTEGER, starts_at TEXT, ends_at TEXT);
             CREATE TABLE sensor_devices(id TEXT PRIMARY KEY, room_id INTEGER, config TEXT, config_version INTEGER, created_at TEXT, last_seen INTEGER, last_complete_sync INTEGER, next_send_hint INTEGER, token_hash TEXT, enabled INTEGER);
             CREATE TABLE sensor_config_history(device_id TEXT, version INTEGER, config TEXT);
             CREATE TABLE sensor_records(room_id INTEGER, measured_at INTEGER, humidity REAL, error TEXT);
             INSERT INTO rooms VALUES(1, 'Школа', '1', '101', 'Кабинет', 18.0, 24.0, 1, '2026-01-01T00:00:00+00:00');
             INSERT INTO readings VALUES(1, 1, 21.5, '2026-01-02T08:00:00+00:00', 'manual', 'Админ');",
        )
        .unwrap();
        conn
    }

    #[test]
    fn round_matches_python_at_binary_boundaries() {
        for (x, expected) in [(18.095, 18.09), (2.675, 2.67), (-2.675, -2.67),
                              (1.125, 1.12), (1.375, 1.38), (2.685, 2.69)] {
            assert_eq!(round2(x), expected);
        }
        assert_eq!(round1(2.55), 2.5);
        assert_eq!(round1(2.25), 2.2);
    }
    #[test]
    fn daily_threshold_uses_python_rounded_mean_not_individual_reading_count() {
        let db = setup_db();
        db.execute_batch("UPDATE rooms SET min_temp=18.1;
            DELETE FROM readings;
            INSERT INTO readings VALUES(1,1,18.09,'2026-01-02T08:00:00+00:00','manual','Тест'),
                                       (2,1,18.10,'2026-01-02T09:00:00+00:00','manual','Тест');").unwrap();
        let q=HashMap::from([("start".into(),"2026-01-02".into()),("end".into(),"2026-01-02".into())]);
        let r=build_report(&db,"",1_767_571_200,&q).unwrap().unwrap();
        assert_eq!(r["room_daily"][0]["average"],18.09);
        assert_eq!(r["room_daily"][0]["out_of_range"],true);
        assert_eq!(r["summary"]["out_of_range"],1);
        assert_eq!(r["summary"]["deviations"],1);
    }

    #[test]
    fn scope_and_period_validation() {
        let conn = setup_db();
        let mut q = HashMap::new();
        q.insert("start".into(), "2026-01-01".into());
        q.insert("end".into(), "2026-01-03".into());
        q.insert("building".into(), "Другой".into());
        let resp = get(&conn, "Школа", 1_767_571_200, &q).unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        q.remove("building");
        q.insert("end".into(), "2025-12-31".into());
        let resp = get(&conn, "", 1_767_571_200, &q).unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn builds_exact_report_shape() {
        let conn = setup_db();
        let mut q = HashMap::new();
        q.insert("start".into(), "2026-01-01".into());
        q.insert("end".into(), "2026-01-02".into());
        let resp = get(&conn, "", 1_767_571_200, &q).unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1_048_576).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["days"], 2);
        assert_eq!(body["rooms_count"], 1);
        assert_eq!(body["summary"]["rooms_total"], 2);
        assert_eq!(body["summary"]["rooms_measured"], 1);
        assert_eq!(body["summary"]["missing"], 1);
        assert_eq!(body["summary"]["average"], 21.5);
    }
}
