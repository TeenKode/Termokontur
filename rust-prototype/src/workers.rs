//! Background workers for scheduled maintenance, MQTT sync, and firmware fetching.
use crate::offline_http::{local_time, net_ops, reports_http, updates_http};
use crate::{sensor_mqtt, write_gate};
use ring::digest::{digest, SHA256};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

fn utc_now_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    crate::offline_http::updates_http::unix_to_iso(secs)
}

fn utc_offset_iso(offset_secs: i64) -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
        + offset_secs;
    crate::offline_http::updates_http::unix_to_iso(secs)
}

fn sha256_hex(input: &str) -> String {
    let d = digest(&SHA256, input.as_bytes());
    let mut out = String::with_capacity(64);
    for b in d.as_ref() {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn get_setting(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM settings WHERE key=?", [key], |r| r.get(0))
        .ok()
}

pub fn run_retention_and_maintenance(db_path: &Path) -> Result<(), Box<dyn Error + Send + Sync>> {
    let _guard = write_gate::activity(db_path)?;
    let mut conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.pragma_update(None, "foreign_keys", true)?;

    let retention_days: i64 = get_setting(&conn, "retention_days")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let backup_keep: usize = get_setting(&conn, "backup_keep")
        .and_then(|v| v.parse().ok())
        .unwrap_or(30)
        .clamp(1, 100);
    let backup_interval_days: i64 = get_setting(&conn, "backup_interval_days")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
        .clamp(0, 30);

    // Automatic backup if interval elapsed
    if backup_interval_days > 0 {
        let dir = db_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("backups");
        let _ = fs::create_dir_all(&dir);
        let mut auto_files: Vec<PathBuf> = fs::read_dir(&dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("termokontur-auto-") && n.ends_with(".sqlite3"))
            })
            .collect();
        auto_files.sort();
        auto_files.reverse();

        let should_create = match auto_files.first().and_then(|p| fs::metadata(p).ok()).and_then(|m| m.modified().ok()) {
            None => true,
            Some(mtime) => SystemTime::now()
                .duration_since(mtime)
                .map(|d| d >= Duration::from_secs((backup_interval_days * 86400) as u64))
                .unwrap_or(false),
        };
        if should_create {
            let now_secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let stamp = utc_now_iso().replace(['-', ':'], "").replace("+0000", "Z");
            let name = format!("termokontur-auto-{}-{:012x}.sqlite3", &stamp[..15.min(stamp.len())], now_secs);
            let target = dir.join(name);
            let mut dst = Connection::open(&target)?;
            let backup = rusqlite::backup::Backup::new(&conn, &mut dst)?;
            backup.run_to_completion(200, Duration::from_millis(10), None)?;
            auto_files.insert(0, target);
        }
        for old in auto_files.into_iter().skip(backup_keep) {
            let _ = fs::remove_file(old);
        }
    }

    // Prune old readings/records if retention_days in 30..=3650
    if (30..=3650).contains(&retention_days) {
        let cutoff_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64
            - retention_days * 86400;
        let cutoff_iso = updates_http::unix_to_iso(cutoff_secs);
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM readings WHERE observed_at < ?", [cutoff_iso])?;
        tx.execute(
            "INSERT OR IGNORE INTO sensor_record_receipts SELECT device_id, seq, fingerprint FROM sensor_records WHERE COALESCE(measured_at, received_at) < ?",
            [cutoff_secs],
        )?;
        tx.execute(
            "DELETE FROM sensor_records WHERE COALESCE(measured_at, received_at) < ?",
            [cutoff_secs],
        )?;
        tx.commit()?;
    }

    // Prune transient tables (pairing_codes, max_bind_events, reminder_deliveries, old max_outbox)
    let now_iso = utc_now_iso();
    let cutoff_45 = utc_offset_iso(-45 * 86400);
    let cutoff_max = utc_offset_iso(-(retention_days.clamp(1, 30) * 86400));
    conn.execute("DELETE FROM pairing_codes WHERE expires_at < ?", [now_iso])?;
    conn.execute("DELETE FROM max_bind_events WHERE recorded_at < ?", [&cutoff_45])?;
    conn.execute("DELETE FROM reminder_deliveries WHERE updated_at < ?", [&cutoff_45])?;
    conn.execute(
        "DELETE FROM max_outbox WHERE delivered_at IS NOT NULL AND delivered_at < ?",
        [&cutoff_max],
    )?;

    drop(conn);
    let _ = queue_due_reports(db_path);
    Ok(())
}

pub fn due_period_for_subscription(
    frequency: &str,
    send_time: &str,
    weekday: i64,
    local_date: &str,
    local_hhmm: &str,
    local_weekday: i64,
) -> Option<(String, String, String)> {
    if local_hhmm < send_time {
        return None;
    }
    if frequency == "weekly" && local_weekday != weekday {
        return None;
    }
    let last_day = shift_iso_date(local_date, -1)?;
    let start_day = if frequency == "weekly" {
        shift_iso_date(&last_day, -6)?
    } else {
        last_day.clone()
    };
    let period_key = format!("{frequency}:{start_day}:{last_day}");
    Some((start_day, last_day, period_key))
}

fn shift_iso_date(date: &str, delta_days: i64) -> Option<String> {
    let mut parts = date.split('-');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let d: i64 = parts.next()?.parse().ok()?;
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = y_adj.div_euclid(400);
    let yoe = y_adj.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468 + delta_days;
    // civil_from_days
    let z = days + 719468;
    let era2 = z.div_euclid(146097);
    let doe2 = z.rem_euclid(146097);
    let yoe2 = (doe2 - doe2 / 1460 + doe2 / 36524 - doe2 / 146096) / 365;
    let y2 = yoe2 + era2 * 400;
    let doy2 = doe2 - (365 * yoe2 + yoe2 / 4 - yoe2 / 100);
    let mp = (5 * doy2 + 2) / 153;
    let d2 = doy2 - (153 * mp + 2) / 5 + 1;
    let m2 = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if m2 <= 2 { y2 + 1 } else { y2 };
    Some(format!("{yr:04}-{m2:02}-{d2:02}"))
}

fn format_report_summary(report: &Value) -> String {
    let s = &report["summary"];
    let period = report["period"].as_str().unwrap_or("");
    let total = s["total_rooms"].as_i64().unwrap_or(0);
    let cold = s["cold_rooms"].as_i64().unwrap_or(0);
    let norm = s["normal_rooms"].as_i64().unwrap_or(0);
    let hot = s["hot_rooms"].as_i64().unwrap_or(0);
    let missed = s["missed_rooms"].as_i64().unwrap_or(0);
    format!(
        "📊 Отчёт за {period}\nКабинетов: {total}\n❄️ Ниже нормы: {cold} · ✅ Норма: {norm} · 🔥 Выше нормы: {hot}\n⏳ Без замеров: {missed}"
    )
}

pub fn queue_due_reports(db_path: &Path) -> Result<usize, Box<dyn Error + Send + Sync>> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let token = get_setting(&conn, "max_token").unwrap_or_default();
    if token.is_empty() {
        return Ok(0);
    }
    let tz_name = get_setting(&conn, "timezone").unwrap_or_else(|| "Asia/Vladivostok".to_owned());
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let (local_date, local_hhmm, local_weekday) =
        local_time::local_date_hhmm_weekday(&tz_name, now_secs)
            .unwrap_or_else(|_| ("1970-01-01".to_owned(), "00:00".to_owned(), 0));

    let mut stmt = conn.prepare(
        "SELECT id, user_id, building, frequency, send_time, weekday FROM report_subscriptions WHERE enabled=1",
    )?;
    let subs: Vec<(i64, String, String, String, String, i64)> = stmt
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })?
        .filter_map(|r| r.ok())
        .collect();
    drop(stmt);

    let bot_scope = conn
        .query_row("SELECT value FROM app_state WHERE key='max_bot_id'", [], |r| r.get::<_, String>(0))
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "legacy".to_owned());

    let mut queued = 0usize;
    for (sid, user_id, building, freq, send_time, weekday) in subs {
        let Some((start, end, period_key)) = due_period_for_subscription(
            &freq,
            &send_time,
            weekday,
            &local_date,
            &local_hhmm,
            local_weekday,
        ) else {
            continue;
        };
        let already: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM report_dispatches WHERE subscription_id=? AND period_key=?)",
                params![sid, period_key],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if already {
            continue;
        }
        let mut q = std::collections::HashMap::new();
        q.insert("start".to_owned(), start.clone());
        q.insert("end".to_owned(), end.clone());
        if !building.is_empty() {
            q.insert("building".to_owned(), building.clone());
        }
        let Ok(Ok(report)) = reports_http::build_report(&conn, &tz_name, now_secs, &q) else {
            continue;
        };
        if report["summary"]["sync_pending"].as_bool() == Some(true) {
            continue;
        }
        let msg = format_report_summary(&report);
        let event_id = sha256_hex(&format!("report:{sid}:{period_key}"));
        let stamp = utc_now_iso();

        let claim = conn.execute(
            "INSERT OR IGNORE INTO report_dispatches(subscription_id, period_key, event_id) VALUES(?, ?, ?)",
            params![sid, period_key, event_id],
        )?;
        if claim == 0 {
            continue;
        }
        let payload = json!({"source": "report", "subscription_id": sid, "period_key": period_key}).to_string();
        conn.execute(
            "INSERT OR IGNORE INTO max_inbox(event_id, bot_scope, update_type, payload, state, created_at, updated_at) VALUES(?, ?, 'internal_notice', ?, 'done', ?, ?)",
            params![event_id, bot_scope, payload, stamp, stamp],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO max_outbox(event_id, user_id, text, attempts, next_retry_at, created_at) VALUES(?, ?, ?, 0, ?, ?)",
            params![event_id, user_id, msg, stamp, stamp],
        )?;
        queued += 1;
    }
    Ok(queued)
}

pub async fn scheduled_maintenance(db_path: PathBuf) {
    tokio::time::sleep(Duration::from_secs(30)).await;
    loop {
        let p = db_path.clone();
        let _ = tokio::task::spawn_blocking(move || run_retention_and_maintenance(&p)).await;
        tokio::time::sleep(Duration::from_secs(3600)).await;
    }
}

pub async fn sensor_mqtt_worker(db_path: PathBuf) {
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let p = db_path.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let Ok(_guard) = write_gate::activity(&p) else {
                return;
            };
            let Ok(mut conn) = Connection::open_with_flags(&p, OpenFlags::SQLITE_OPEN_READ_WRITE) else {
                return;
            };
            let _ = conn.busy_timeout(Duration::from_secs(15));
            let _ = sensor_mqtt::process_queue(&mut conn, &p);
        })
        .await;
    }
}

pub async fn firmware_fetcher(db_path: PathBuf) {
    let version = env!("CARGO_PKG_VERSION");
    let mut backoff = Duration::from_secs(900);
    loop {
        let zip_path = db_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("firmware")
            .join(format!("{version}.zip"));
        if zip_path.is_file() {
            return;
        }
        if let Ok(resp) = net_ops::firmware_retry(db_path.clone()).await {
            if resp.status().is_success() {
                return;
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(21600));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn due_period_daily_and_weekly() {
        assert_eq!(
            due_period_for_subscription("daily", "08:00", 0, "2026-03-10", "07:59", 1),
            None
        );
        assert_eq!(
            due_period_for_subscription("daily", "08:00", 0, "2026-03-10", "08:00", 1),
            Some((
                "2026-03-09".to_owned(),
                "2026-03-09".to_owned(),
                "daily:2026-03-09:2026-03-09".to_owned()
            ))
        );
        assert_eq!(
            due_period_for_subscription("weekly", "09:00", 0, "2026-03-10", "09:30", 1),
            None
        );
        assert_eq!(
            due_period_for_subscription("weekly", "09:00", 1, "2026-03-10", "09:30", 1),
            Some((
                "2026-03-03".to_owned(),
                "2026-03-09".to_owned(),
                "weekly:2026-03-03:2026-03-09".to_owned()
            ))
        );
    }

    #[test]
    fn maintenance_prunes_old_readings_with_retention() {
        let dir = std::env::temp_dir().join(format!("tk_worker_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("termokontur.sqlite3");
        crate::db_init::initialize(&db).unwrap();

        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO settings(key, value) VALUES('retention_days', '30'), ('backup_interval_days', '0')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO rooms(building, name, created_at) VALUES('Школа 1', '101', '2026-01-01T00:00:00+00:00')",
            [],
        )
        .unwrap();
        let room_id: i64 = conn.query_row("SELECT id FROM rooms LIMIT 1", [], |r| r.get(0)).unwrap();
        conn.execute(
            "INSERT INTO readings(room_id, value, observed_at, source, reporter) VALUES(?, 21.5, '2020-01-01T00:00:00+00:00', 'manual', '')",
            [room_id],
        )
        .unwrap();
        drop(conn);

        run_retention_and_maintenance(&db).unwrap();

        let conn = Connection::open(&db).unwrap();
        let cnt: i64 = conn.query_row("SELECT COUNT(*) FROM readings", [], |r| r.get(0)).unwrap();
        assert_eq!(cnt, 0);
        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }
}
