//! Background workers for scheduled maintenance, MQTT sync, and firmware fetching.
use crate::offline_http::{backups_http, local_time, net_ops, reports_http, updates_http};
use crate::{sensor_mqtt, write_gate};
use ring::digest::{digest, SHA256};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::Value;
use std::{
    error::Error,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

fn utc_now_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    updates_http::unix_to_iso(secs)
}

fn utc_offset_iso(offset_secs: i64) -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
        + offset_secs;
    updates_http::unix_to_iso(secs)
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
    conn.query_row("SELECT value FROM settings WHERE key=?", [key], |r| {
        r.get(0)
    })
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

    backups_http::rotate(db_path, backup_interval_days, backup_keep)?;
    if (30..=3650).contains(&retention_days) {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        backups_http::prune_rows(&tx, retention_days)?;
        tx.commit()?;
    }

    // Prune transient tables (pairing_codes, max_bind_events, reminder_deliveries, old max_outbox)
    let now_iso = utc_now_iso();
    let cutoff_45 = utc_offset_iso(-45 * 86400);
    let cutoff_max = utc_offset_iso(-30 * 86400);
    conn.execute("DELETE FROM pairing_codes WHERE expires_at < ?", [now_iso])?;
    conn.execute(
        "DELETE FROM max_bind_events WHERE recorded_at < ?",
        [&cutoff_45],
    )?;
    conn.execute(
        "DELETE FROM reminder_deliveries WHERE updated_at < ?",
        [&cutoff_45],
    )?;
    conn.execute(
        "DELETE FROM max_outbox WHERE delivered_at IS NOT NULL AND delivered_at < ?",
        [&cutoff_max],
    )?;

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
    let building = report["building"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("Все здания");
    let mut lines = vec![
        "📊 Термоконтур · Сводка по температуре".to_string(),
        format!(
            "Период: {} — {}",
            report["from"].as_str().unwrap_or(""),
            report["to"].as_str().unwrap_or("")
        ),
        format!("Корпус: {building}"),
    ];
    if s["rooms_total"].as_i64().unwrap_or(0) > 0 {
        lines.push(format!(
            "Кабинето-дней с измерениями: {} из {} ({}%).",
            s["rooms_measured"], s["rooms_total"], s["coverage"]
        ));
        lines.push(format!("Без измерений: {}.", s["missing"]));
        if s["awaiting"].as_i64().unwrap_or(0) > 0 {
            lines.push(format!("Ожидают выгрузку: {}.", s["awaiting"]));
        }
    } else {
        lines.push("По школьному календарю замеры за этот период не требовались.".into());
    }
    lines.push(format!("Отклонений по среднему: {}.", s["out_of_range"]));
    if let Some(average) = s["average"].as_f64() {
        lines.push(format!("Средняя температура: {average} °C."));
    }
    for row in report["building_summary"]
        .as_array()
        .into_iter()
        .flatten()
        .take(8)
    {
        if let Some(coverage) = row["coverage"].as_f64() {
            lines.push(format!(
                "• {}: {coverage}% охват, {} пропусков",
                row["building"].as_str().unwrap_or(""),
                row["missing"]
            ));
        }
    }
    lines.push("Подробный отчёт и выгрузки Excel/PDF доступны администратору в панели.".into());
    lines.join("\n").chars().take(1950).collect()
}

fn queue_due_reports(db_path: &Path, now: i64) -> Result<usize, Box<dyn Error + Send + Sync>> {
    let _guard = write_gate::activity(db_path)?;
    let mut conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.pragma_update(None, "foreign_keys", true)?;
    let token = get_setting(&conn, "max_token").unwrap_or_default();
    if token.is_empty() {
        return Ok(0);
    }
    let tz = get_setting(&conn, "timezone").unwrap_or_else(|| "Asia/Vladivostok".to_owned());
    let (date, hhmm, day) = local_time::local_date_hhmm_weekday(&tz, now)?;
    let mut stmt = conn.prepare(
        "SELECT id,user_id,building,frequency,send_time,weekday FROM report_subscriptions WHERE enabled=1",
    )?;
    let subs = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);

    let mut queued = 0;
    for (sid, user, building, freq, send_time, weekday) in subs {
        let mut stmt = conn.prepare(
            "SELECT first_day,last_day,period_key FROM report_waiting WHERE subscription_id=? AND last_day<?",
        )?;
        let mut periods = stmt
            .query_map(params![sid, date], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<rusqlite::Result<std::collections::BTreeSet<_>>>()?;
        drop(stmt);
        periods.extend(due_period_for_subscription(
            &freq, &send_time, weekday, &date, &hhmm, day,
        ));
        for (start, end, key) in periods {
            if conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM report_dispatches WHERE subscription_id=? AND period_key=?)",
                params![sid,key], |r| r.get::<_,bool>(0)
            )? { continue; }
            let query = std::collections::HashMap::from([
                ("start".to_owned(), start.clone()),
                ("end".to_owned(), end.clone()),
            ]);
            let Ok(report) = reports_http::build_report(&conn, &building, now, &query)? else {
                continue;
            };
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            if get_setting(&tx, "max_token").as_deref() != Some(token.as_str()) {
                break;
            }
            if !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM report_subscriptions
                WHERE id=? AND enabled=1 AND user_id=? AND building=?)",
                params![sid, user, building],
                |r| r.get::<_, bool>(0),
            )? {
                continue;
            }
            if report["summary"]["sync_pending"].as_i64().unwrap_or(0) > 0 {
                tx.execute("INSERT OR IGNORE INTO report_waiting(subscription_id,period_key,first_day,last_day)
                    SELECT ?,?,?,? WHERE NOT EXISTS (
                    SELECT 1 FROM report_dispatches WHERE subscription_id=? AND period_key=?)",
                    params![sid,key,start,end,sid,key])?;
                tx.commit()?;
                continue;
            }
            let event = sha256_hex(&format!("report:{sid}:{key}"));
            if tx.execute(
                "INSERT OR IGNORE INTO report_dispatches(subscription_id,period_key,event_id)
                VALUES(?,?,?)",
                params![sid, key, event],
            )? == 0
            {
                continue;
            }
            if !crate::offline_http::notify::queue_notice(
                &tx,
                &event,
                &user,
                &format_report_summary(&report),
                &updates_http::unix_to_iso(now),
                true,
            )? {
                continue;
            }
            tx.execute(
                "DELETE FROM report_waiting WHERE subscription_id=? AND period_key=?",
                params![sid, key],
            )?;
            tx.commit()?;
            queued += 1;
        }
    }
    Ok(queued)
}

pub async fn scheduled_maintenance(db_path: PathBuf) {
    tokio::time::sleep(Duration::from_secs(30)).await;
    let housekeeping = async {
        loop {
            let p = db_path.clone();
            if !matches!(
                tokio::task::spawn_blocking(move || run_retention_and_maintenance(&p)).await,
                Ok(Ok(()))
            ) {
                eprintln!("Scheduled maintenance failed or paused");
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    };
    let reports = async {
        let mut timer = tokio::time::interval(Duration::from_secs(60));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            let p = db_path.clone();
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            let alerts_db = db_path.clone();
            if !matches!(
                tokio::task::spawn_blocking(move || {
                    crate::offline_http::scheduled_alerts::queue_due_alerts(&alerts_db, now)
                }).await,
                Ok(Ok(_))
            ) {
                eprintln!("Scheduled alert queue failed or paused");
            }
            if !matches!(
                tokio::task::spawn_blocking(move || queue_due_reports(&p, now)).await,
                Ok(Ok(_))
            ) {
                eprintln!("Scheduled report queue failed or paused");
            }
        }
    };
    tokio::join!(housekeeping, reports);
}

pub async fn sensor_mqtt_worker(db_path: PathBuf) {
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let p = db_path.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let Ok(_guard) = write_gate::activity(&p) else {
                return;
            };
            let Ok(mut conn) = Connection::open_with_flags(&p, OpenFlags::SQLITE_OPEN_READ_WRITE)
            else {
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
        let ready = tokio::task::spawn_blocking(move ||
            crate::offline_http::firmware_store::cached_release(&zip_path).is_some()
        ).await;
        if matches!(ready, Ok(true)) { return; }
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
    use std::fs;

    #[test]
    fn scheduled_reports_wait_and_retry_atomically_in_the_correct_building() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("reports.sqlite3");
        crate::db_init::initialize(&path).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("INSERT INTO settings VALUES('max_token','fixture'),('timezone','Asia/Vladivostok');
            INSERT INTO rooms(id,building,name,created_at) VALUES
                (1,'А','101','2025-01-01T00:00:00+00:00'),(2,'Б','201','2025-01-01T00:00:00+00:00');
            INSERT INTO readings(room_id,value,source,observed_at) VALUES(1,25,'manual','2026-01-02T02:00:00+00:00');
            INSERT INTO report_subscriptions(user_id,building,frequency,send_time,created_at)
                VALUES('123','А','daily','08:00','2025-01-01T00:00:00+00:00');
            INSERT INTO sensor_devices(id,name,room_id,enrollment_until,token_hash,config,created_at,next_send_hint)
                VALUES('dev','sensor',1,0,'stub','{}','2025-01-01T00:00:00+00:00',unixepoch('2026-01-03 00:00:00'));").unwrap();
        let now: i64 = conn
            .query_row("SELECT unixepoch('2026-01-02 22:00:00')", [], |r| r.get(0))
            .unwrap();
        let count = |table: &str| {
            conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
        };
        assert_eq!(queue_due_reports(&path, now - 60).unwrap(), 0);
        assert_eq!(queue_due_reports(&path, now).unwrap(), 0);
        assert_eq!(count("report_waiting"), 1);
        conn.execute_batch("UPDATE sensor_devices SET last_complete_sync=unixepoch('2026-01-02 22:00:00');
            CREATE TRIGGER reject_outbox BEFORE INSERT ON max_outbox BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
        let next_morning = now + 20 * 3600;
        assert!(queue_due_reports(&path, next_morning).is_err());
        assert_eq!(count("report_dispatches"), 0);
        assert_eq!(count("max_inbox"), 0);
        assert_eq!(count("report_waiting"), 1);
        conn.execute_batch("DROP TRIGGER reject_outbox").unwrap();
        assert_eq!(queue_due_reports(&path, next_morning).unwrap(), 1);
        assert_eq!(queue_due_reports(&path, next_morning).unwrap(), 0);
        assert_eq!(count("report_waiting"), 0);
        assert_eq!(count("max_outbox"), 1);
        let text: String = conn
            .query_row("SELECT text FROM max_outbox", [], |r| r.get(0))
            .unwrap();
        assert!(
            text.contains("2026-01-02")
                && text.contains("Корпус: А")
                && text.contains("1 из 1")
                && text.contains("Отклонений по среднему: 1"),
            "{text}"
        );
    }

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
        let room_id: i64 = conn
            .query_row("SELECT id FROM rooms LIMIT 1", [], |r| r.get(0))
            .unwrap();
        conn.execute(
            "INSERT INTO readings(room_id, value, observed_at, source, reporter) VALUES(?, 21.5, '2020-01-01T00:00:00+00:00', 'manual', '')",
            [room_id],
        )
        .unwrap();
        drop(conn);

        run_retention_and_maintenance(&db).unwrap();

        let conn = Connection::open(&db).unwrap();
        let cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM readings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 0);
        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }
}
