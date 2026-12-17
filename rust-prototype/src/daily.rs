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

pub(crate) fn summary(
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

pub(crate) fn reminders_due(
    conn: &Connection,
    now: i64,
) -> Result<bool, Box<dyn Error + Send + Sync>> {
    let enabled = setting(
        conn,
        "reminders_enabled",
        &std::env::var("TERMOKONTUR_REMINDERS_ENABLED").unwrap_or_else(|_| "0".into()),
    )?;
    if enabled != "1" {
        return Ok(false);
    }
    let at = setting(
        conn,
        "reminder_time",
        &std::env::var("TERMOKONTUR_REMINDER_TIME").unwrap_or_else(|_| "09:00".into()),
    )?;
    let (h_str, m_str) = at.split_once(':').ok_or("Invalid reminder settings")?;
    let hour: u8 = h_str.parse()?;
    let minute: u8 = m_str.parse()?;
    let window_str = setting(
        conn,
        "reminder_window_minutes",
        &std::env::var("TERMOKONTUR_REMINDER_WINDOW_MINUTES").unwrap_or_else(|_| "120".into()),
    )?;
    let window: i64 = window_str.parse()?;
    if hour > 23 || minute > 59 || !(1..=240).contains(&window) {
        return Err("Invalid reminder settings".into());
    }
    let zone = super::local_zone(conn)?;
    let day = super::local_day(&zone, now)?;
    let (day_start, day_end) = super::day_bounds(&zone, now)?;
    let begin = super::local_time::local_time_unix(&zone, day_start, day_end, hour, minute)?;
    if !(begin <= now && now < begin + window * 60) {
        return Ok(false);
    }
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
    let dow: i64 = conn.query_row(
        "SELECT (CAST(strftime('%w',?) AS INTEGER)+6)%7",
        [&day],
        |r| r.get(0),
    )?;
    let mut stmt = conn.prepare("SELECT DISTINCT building FROM rooms WHERE active=1")?;
    let buildings: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .filter_map(|r| r.ok())
        .collect();
    let list = if buildings.is_empty() {
        vec![String::new()]
    } else {
        buildings
    };
    Ok(list
        .iter()
        .any(|b| expected(&calendar, &default_days, b, &day, dow)))
}

pub(crate) type PendingUserRooms = (String, Vec<Value>);

pub(crate) fn pending_users(
    conn: &Connection,
    snapshot: &Value,
) -> Result<Vec<PendingUserRooms>, Box<dyn Error + Send + Sync>> {
    let missing_ids: std::collections::HashSet<i64> = snapshot["rooms"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["daily_status"].as_str() == Some("missing"))
        .filter_map(|r| r["id"].as_i64())
        .collect();
    if missing_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT b.user_id, r.id, r.name, r.building
         FROM max_bindings b JOIN rooms r ON b.room_id=r.id
         WHERE r.active=1 ORDER BY b.user_id, r.building, r.name",
    )?;
    let mut result: Vec<(String, Vec<Value>)> = Vec::new();
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    for row in rows {
        let (uid, id, name, building) = row?;
        if !missing_ids.contains(&id) {
            continue;
        }
        let item = json!({"id": id, "name": name, "building": building});
        if let Some(last) = result.last_mut().filter(|(u, _)| u == &uid) {
            last.1.push(item);
        } else {
            result.push((uid, vec![item]));
        }
    }
    Ok(result)
}

pub(crate) fn claim_reminder(
    conn: &Connection,
    day: &str,
    user_id: &str,
    now_secs: i64,
) -> rusqlite::Result<bool> {
    let stamp = super::updates_http::unix_to_iso(now_secs);
    let threshold = super::updates_http::unix_to_iso(now_secs - 300);
    let rows = conn.execute(
        "INSERT INTO reminder_deliveries(local_day, user_id, status, attempts, updated_at)
         VALUES (?1, ?2, 'pending', 1, ?3)
         ON CONFLICT(local_day, user_id) DO UPDATE SET
             status='pending',
             attempts=reminder_deliveries.attempts+1,
             updated_at=excluded.updated_at
         WHERE reminder_deliveries.status IN ('failed', 'pending')
           AND reminder_deliveries.attempts < 3
           AND reminder_deliveries.updated_at <= ?4",
        rusqlite::params![day, user_id, stamp, threshold],
    )?;
    Ok(rows > 0)
}

pub(crate) fn mark_reminder(
    conn: &Connection,
    day: &str,
    user_id: &str,
    sent: bool,
    now_iso: &str,
) -> rusqlite::Result<()> {
    let status = if sent { "sent" } else { "failed" };
    conn.execute(
        "UPDATE reminder_deliveries SET status=?1, updated_at=?2
         WHERE local_day=?3 AND user_id=?4 AND status='pending'",
        rusqlite::params![status, now_iso, day, user_id],
    )?;
    Ok(())
}

pub(crate) fn reminder_text(missing: &[Value]) -> String {
    let names: Vec<String> = missing
        .iter()
        .map(|room| {
            format!(
                "• {} / {} (ID {})",
                room["building"].as_str().unwrap_or(""),
                room["name"].as_str().unwrap_or(""),
                room["id"].as_i64().unwrap_or(0),
            )
        })
        .collect();
    let mut text = String::from("⏰ Нет показаний за сегодня:\n");
    for (i, line) in names.iter().take(25).enumerate() {
        if i > 0 {
            text.push('\n');
        }
        text.push_str(line);
    }
    if names.len() > 25 {
        text.push_str("\n…и других помещениях.");
    }
    text.push_str(
        "\n\nНажмите «Отправить» и укажите температуру. Если коллега уже отправил показание, повторять не нужно.",
    );
    text
}
