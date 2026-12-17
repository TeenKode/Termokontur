use super::*;
use rusqlite::OptionalExtension;
use serde_json::Value;

fn setting(conn: &Connection, key: &str, default: &str) -> rusqlite::Result<String> {
    Ok(conn
        .query_row("SELECT value FROM settings WHERE key=?", [key], |r| {
            r.get(0)
        })
        .optional()?
        .unwrap_or_else(|| default.to_owned()))
}
fn epoch(conn: &Connection, value: &str) -> Option<i64> {
    conn.query_row("SELECT CAST(strftime('%s',?1) AS INTEGER)", [value], |r| {
        r.get(0)
    })
    .ok()
}
fn expected(calendar: &Value, default_days: &[i64], building: &str, day: &str, dow: i64) -> bool {
    if let Some(exceptions) = calendar.get("exceptions").and_then(Value::as_array) {
        // Building-specific overrides take precedence over global rules, matching for_building.
        for specific in [true, false] {
            if let Some(rule) = exceptions.iter().find(|rule| {
                let name = rule.get("building").and_then(Value::as_str).unwrap_or("");
                (if specific {
                    name == building && !building.is_empty()
                } else {
                    name.is_empty()
                }) && rule
                    .get("start")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s <= day)
                    && rule
                        .get("end")
                        .and_then(Value::as_str)
                        .is_some_and(|e| e >= day)
            }) {
                return rule
                    .get("expected")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            }
        }
    }
    let weekday = calendar
        .get("weekly")
        .and_then(|w| w.get(building))
        .and_then(Value::as_array)
        .map(|v| v.iter().filter_map(Value::as_i64).collect::<Vec<_>>());
    weekday
        .unwrap_or_else(|| default_days.to_vec())
        .contains(&dow)
}

pub(super) fn summary(
    conn: &Connection,
    now: i64,
    scope: &str,
) -> Result<Value, Box<dyn Error + Send + Sync>> {
    let zone = super::local_zone(conn)?;
    let day = super::local_day(&zone, now)?;
    let (start, end) = super::day_bounds(&zone, now)?;
    let start_text: String = conn.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%S+00:00',?1,'unixepoch')",
        [start],
        |r| r.get(0),
    )?;
    let end_text: String = conn.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%S+00:00',?1,'unixepoch')",
        [end],
        |r| r.get(0),
    )?;
    let calendar: Value = serde_json::from_str(&setting(conn, "school_calendar", "{}")?)
        .unwrap_or_else(|_| json!({}));
    let default_days = setting(
        conn,
        "reminder_days",
        &std::env::var("TERMOKONTUR_REMINDER_DAYS").unwrap_or_else(|_| "0,1,2,3,4".into()),
    )?
    .split(',')
    .filter_map(|s| s.trim().parse::<i64>().ok())
    .collect::<Vec<_>>();
    let mut stmt=conn.prepare("SELECT p.id,p.building,p.floor,p.name,p.kind,p.min_temp,p.max_temp,
       r.value,r.observed_at,r.source FROM rooms p LEFT JOIN readings r ON r.id=(
       SELECT id FROM readings WHERE room_id=p.id AND observed_at>=?1 AND observed_at<?2 ORDER BY observed_at DESC,id DESC LIMIT 1)
       WHERE p.active=1 AND (?3='' OR p.building=?3) ORDER BY p.building,p.name")?;
    let dow: i64 = conn.query_row(
        "SELECT (CAST(strftime('%w',?) AS INTEGER)+6)%7",
        [&day],
        |r| r.get(0),
    )?;
    let mut rooms = Vec::new();
    let mut counts = json!({"measured":0,"missing":0,"out_of_range":0});
    let rows = stmt.query_map(rusqlite::params![start_text, end_text, scope], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, f64>(5)?,
            r.get::<_, f64>(6)?,
            r.get::<_, Option<f64>>(7)?,
            r.get::<_, Option<String>>(8)?,
            r.get::<_, Option<String>>(9)?,
        ))
    })?;
    for row in rows {
        let (
            id,
            building,
            floor,
            name,
            kind,
            min_temp,
            max_temp,
            measured_temp,
            measured_at,
            measured_source,
        ) = row?;
        let is_expected = expected(&calendar, &default_days, &building, &day, dow);
        let waiting = if measured_at.is_none() && is_expected {
            waiting_until(conn, id, start, end, now, scope)?
        } else {
            None
        };
        let status = if let Some(temp) = measured_temp {
            counts["measured"] = json!(counts["measured"].as_i64().unwrap_or(0) + 1);
            if temp < min_temp || temp > max_temp {
                counts["out_of_range"] = json!(counts["out_of_range"].as_i64().unwrap_or(0) + 1);
                "out_of_range"
            } else {
                "normal"
            }
        } else {
            let status = if !is_expected {
                "not_expected"
            } else if waiting.is_some() {
                "awaiting"
            } else {
                "missing"
            };
            if status == "missing" {
                counts["missing"] = json!(counts["missing"].as_i64().unwrap_or(0) + 1);
            }
            status
        };
        rooms.push(json!({"id":id,"building":building,"floor":floor,"name":name,"kind":kind,
            "min_temp":min_temp,"max_temp":max_temp,"measured_temp":measured_temp,"measured_at":measured_at,
            "measured_source":measured_source,"expected":is_expected,"waiting_until":waiting,"daily_status":status}));
    }
    Ok(json!({"local_date":day,"timezone":zone,"counts":counts,"rooms":rooms}))
}

fn waiting_until(
    conn: &Connection,
    room: i64,
    start: i64,
    end: i64,
    now: i64,
    scope: &str,
) -> Result<Option<i64>, Box<dyn Error + Send + Sync>> {
    let mut stmt=conn.prepare("SELECT d.config,d.config_version,d.created_at,d.last_seen,d.last_complete_sync,d.next_send_hint,
        h.config FROM sensor_devices d JOIN rooms r ON r.id=d.room_id LEFT JOIN sensor_config_history h ON h.device_id=d.id AND h.version=d.config_version
        WHERE d.room_id=?1 AND d.token_hash IS NOT NULL AND d.enabled=1 AND r.active=1 AND d.config!='null' AND (?2='' OR r.building=?2)")?;
    let rows = stmt.query_map(rusqlite::params![room, scope], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<i64>>(3)?,
            r.get::<_, Option<i64>>(4)?,
            r.get::<_, Option<i64>>(5)?,
            r.get::<_, Option<String>>(6)?,
        ))
    })?;
    let mut deadlines = Vec::new();
    for row in rows {
        let (raw, version, created, last_seen, last_complete, hint, previous) = row?;
        let Some(cfg) = applied_config(&raw, version, last_seen, previous.as_deref()) else {
            continue;
        };
        let created = epoch(conn, &created).unwrap_or(0);
        if created >= end || last_complete.unwrap_or(0) >= end {
            continue;
        }
        let Some(deadline) = upload_deadline(&cfg, hint, last_complete, Some(created)) else {
            continue;
        };
        if deadline > now.max(start) {
            deadlines.push(deadline);
        }
    }
    Ok(deadlines.into_iter().max())
}

/// Do not use a pending server configuration for a sleeping device.
/// A device with no known applied config can still supply a next-send hint.
pub(super) fn applied_config(
    raw: &str,
    version: i64,
    last_seen: Option<i64>,
    previous: Option<&str>,
) -> Option<Value> {
    let cfg: Value = serde_json::from_str(raw).ok()?;
    if !cfg.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
        return None;
    }
    if last_seen.is_some() && cfg.get("version").and_then(Value::as_i64) != Some(version) {
        return Some(
            previous
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null),
        );
    }
    Some(cfg)
}

pub(super) fn upload_deadline(
    cfg: &Value,
    hint: Option<i64>,
    seen: Option<i64>,
    created: Option<i64>,
) -> Option<i64> {
    let scheduled = hint.or_else(|| {
        let last = seen.filter(|v| *v != 0).or(created)?;
        Some(last.saturating_add(cfg.get("send_s")?.as_i64()?))
    })?;
    let measure = cfg.get("measure_s").and_then(Value::as_i64).unwrap_or(1800);
    Some(scheduled.saturating_add(measure.saturating_mul(2).clamp(900, 3600)))
}
