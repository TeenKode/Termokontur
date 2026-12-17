//! Minute-tick planners. Keep claims, state changes and MAX notices in the
//! same SQLite transaction; the bot process owns all network operations.
use super::{daily, local_time, notify, settings_http, updates_http};
use crate::write_gate;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    error::Error,
    path::Path,
    time::Duration,
};

type AlertResult<T> = Result<T, Box<dyn Error + Send + Sync>>;
type Planner = fn(&Connection, i64, &str) -> AlertResult<usize>;

fn setting(conn: &Connection, key: &str) -> rusqlite::Result<String> {
    Ok(conn
        .query_row("SELECT value FROM settings WHERE key=?", [key], |row| {
            row.get(0)
        })
        .optional()?
        .unwrap_or_else(|| settings_http::resolve_setting(&HashMap::new(), key)))
}

pub(crate) fn queue_due_alerts(path: &Path, now: i64) -> AlertResult<usize> {
    let _guard = write_gate::activity(path)?;
    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.pragma_update(None, "foreign_keys", true)?;
    let stamp = updates_http::unix_to_iso(now);
    let mut queued = 0;
    let mut failure = None;
    // A malformed reminder setting must not suppress device warnings, or vice versa.
    for plan in [sensor_alerts as Planner, temperature_alerts, reminders] {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if setting(&tx, "max_token")?.trim().is_empty() {
            break;
        }
        match plan(&tx, now, &stamp) {
            Ok(count) => {
                tx.commit()?;
                queued += count;
            }
            Err(err) => failure = Some(err),
        }
    }
    failure.map_or(Ok(queued), Err)
}

fn temperature_alerts(conn: &Connection, now: i64, stamp: &str) -> AlertResult<usize> {
    if setting(conn, "alerts_enabled")? != "1" {
        return Ok(0);
    }
    let stale_hours = setting(conn, "stale_hours")?.trim().parse::<i64>()?;
    let cooldown = setting(conn, "alert_cooldown_minutes")?
        .trim()
        .parse::<i64>()?;
    let mut stmt = conn.prepare(
        "SELECT r.id,r.building,r.name,r.min_temp,r.max_temp,b.user_id,x.id,x.value
         FROM rooms r JOIN max_bindings b ON b.room_id=r.id
         JOIN readings x ON x.id=(
             SELECT id FROM readings WHERE room_id=r.id ORDER BY observed_at DESC,id DESC LIMIT 1
         )
         WHERE r.active=1 AND b.user_id<>'' AND x.source='ha' AND unixepoch(x.observed_at)>=?",
    )?;
    let mut rows = stmt.query([now.saturating_sub(stale_hours.saturating_mul(3600))])?;
    let mut queued = 0;
    while let Some(row) = rows.next()? {
        let room: i64 = row.get(0)?;
        let building: String = row.get(1)?;
        let name: String = row.get(2)?;
        let min: f64 = row.get(3)?;
        let max: f64 = row.get(4)?;
        let user: String = row.get(5)?;
        let reading: i64 = row.get(6)?;
        let value: f64 = row.get(7)?;
        let (status, label) = if value < min {
            ("below", "ниже минимума")
        } else if value > max {
            ("above", "выше максимума")
        } else {
            conn.execute(
                "UPDATE temperature_alert_state SET last_status='normal'
                WHERE room_id=? AND user_id=? AND last_status<>'normal'",
                params![room, user],
            )?;
            continue;
        };
        let suppressed: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM temperature_alert_state
             WHERE room_id=? AND user_id=? AND last_status=?
             AND (last_reading_id=? OR unixepoch(last_at)>?))",
            params![
                room,
                user,
                status,
                reading,
                now.saturating_sub(cooldown.saturating_mul(60))
            ],
            |r| r.get(0),
        )?;
        if suppressed {
            continue;
        }
        let event = notify::sha256(&format!("alert:{room}:{user}:{reading}:{stamp}"));
        let message = format!(
            "⚠️ Термоконтур: температура {label}!\n{building} / {name}: {value} °C\nДопустимый диапазон: {min}–{max} °C."
        );
        if notify::queue_notice(conn, &event, &user, &message, stamp, true)? {
            conn.execute(
                "INSERT INTO temperature_alert_state(room_id,user_id,last_status,last_at,last_reading_id)
                 VALUES(?,?,?,?,?) ON CONFLICT(room_id,user_id) DO UPDATE SET
                 last_status=excluded.last_status,last_at=excluded.last_at,last_reading_id=excluded.last_reading_id",
                params![room,user,status,stamp,reading],
            )?;
            queued += 1;
        }
    }
    Ok(queued)
}

fn low_battery(cfg: &Value, battery: i64) -> bool {
    let (Some(cutoff), Some(wifi)) = (cfg["cutoff_mv"].as_i64(), cfg["wifi_min_mv"].as_i64())
    else {
        return false;
    };
    battery > 0 && battery <= cutoff.max(wifi).saturating_add(150).min(4200)
}

fn sensor_alerts(conn: &Connection, now: i64, stamp: &str) -> AlertResult<usize> {
    let mut old = conn
        .prepare("SELECT device_id,user_id,issue,event_id FROM sensor_alert_state")?
        .query_map([], |row| {
            Ok((
                (
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ),
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    let mut stmt = conn.prepare(
        "SELECT d.id,d.name,d.config,d.config_version,d.last_seen,h.config,
                d.next_send_hint,unixepoch(d.created_at),d.battery_mv,r.building,r.name,b.max_user_id
         FROM sensor_devices d JOIN rooms r ON r.id=d.room_id
         JOIN (SELECT DISTINCT building,max_user_id FROM building_accounts WHERE max_user_id<>'') b
              ON b.building=r.building
         LEFT JOIN sensor_config_history h ON h.device_id=d.id AND h.version=d.config_version
         WHERE d.token_hash IS NOT NULL AND d.enabled=1 AND r.active=1",
    )?;
    let mut rows = stmt.query([])?;
    let mut queued = 0;
    while let Some(row) = rows.next()? {
        let seen = row.get(4)?;
        let Some(cfg) = daily::applied_config(
            &row.get::<_, String>(2)?,
            row.get(3)?,
            seen,
            row.get::<_, Option<String>>(5)?.as_deref(),
        ) else {
            continue;
        };
        let deadline = daily::upload_deadline(&cfg, row.get(6)?, seen, row.get(7)?);
        let battery = row.get::<_, Option<i64>>(8)?.unwrap_or(0);
        let (issue, detail) = if deadline.is_some_and(|due| now > due) {
            ("offline", "пропущен сеанс связи".to_owned())
        } else if low_battery(&cfg, battery) {
            (
                "battery",
                format!(
                    "низкое напряжение аккумулятора ({:.2} В)",
                    battery as f64 / 1000.0
                ),
            )
        } else {
            continue;
        };
        let device: String = row.get(0)?;
        let user: String = row.get(11)?;
        if old
            .remove(&(device.clone(), user.clone(), issue.to_owned()))
            .is_some()
        {
            continue;
        }
        let name: String = row.get(1)?;
        let building: String = row.get(9)?;
        let room: String = row.get(10)?;
        let message = format!("⚠️ Термоконтур · Датчик\n{building} / {room}\n{name} · {detail}.");
        let event: String = conn.query_row(
            "SELECT 'sensor-alert:' || lower(hex(randomblob(16)))",
            [],
            |r| r.get(0),
        )?;
        if notify::queue_notice(conn, &event, &user, &message, stamp, true)? {
            conn.execute(
                "INSERT INTO sensor_alert_state(device_id,user_id,issue,event_id) VALUES(?,?,?,?)",
                params![device, user, issue, event],
            )?;
            queued += 1;
        }
    }
    // Recovery, loss of assignment, or a change of issue cancels only the
    // undelivered notice. Keep successful deliveries and rearm the detector.
    for ((device, user, issue), event) in old {
        conn.execute(
            "DELETE FROM max_outbox WHERE event_id=? AND delivered_at IS NULL",
            [&event],
        )?;
        conn.execute(
            "DELETE FROM sensor_alert_state WHERE device_id=? AND user_id=? AND issue=?",
            params![device, user, issue],
        )?;
    }
    Ok(queued)
}

fn reminder_text(rooms: &[String]) -> String {
    let mut text = "⏰ Нет показаний за сегодня:".to_owned();
    let mut length = text.chars().count();
    for (index, room) in rooms.iter().enumerate() {
        length += 1 + room.chars().count();
        if index == 25 || length > 1800 {
            text.push_str("\n…и других помещениях.");
            break;
        }
        text.push('\n');
        text.push_str(room);
    }
    text.push_str("\n\nНажмите «Отправить» и укажите температуру. Если коллега уже отправил показание, повторять не нужно.");
    text
}

/// One snapshot covers local calendar exceptions, already reported rooms and
/// sleeping devices still inside their upload window.
fn pending_reminders(conn: &Connection, now: i64) -> AlertResult<BTreeMap<String, String>> {
    if setting(conn, "reminders_enabled")? != "1" {
        return Ok(BTreeMap::new());
    }
    let hhmm = setting(conn, "reminder_time")?;
    let (hour, minute) = hhmm.split_once(':').ok_or("Invalid reminder time")?;
    let window = setting(conn, "reminder_window_minutes")?
        .trim()
        .parse::<i64>()?;
    if !(1..=240).contains(&window) {
        return Err("Invalid reminder window".into());
    }
    let begin = local_time::local_alarm(
        &local_time::local_zone(conn)?,
        now,
        hour.parse()?,
        minute.parse()?,
    )?;
    if !(begin..begin + window * 60).contains(&now) {
        return Ok(BTreeMap::new());
    }
    let snapshot = daily::summary(conn, now, "")?;
    let missing = snapshot["rooms"]
        .as_array()
        .ok_or("Invalid daily summary")?
        .iter()
        .filter(|r| r["daily_status"] == "missing")
        .filter_map(|r| r["id"].as_i64())
        .collect::<HashSet<_>>();
    if missing.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut by_user = BTreeMap::<String, Vec<String>>::new();
    let mut stmt = conn.prepare(
        "SELECT b.user_id,r.id,r.building,r.name FROM max_bindings b JOIN rooms r ON b.room_id=r.id
         WHERE r.active=1 AND b.user_id<>'' ORDER BY b.user_id,r.building,r.name",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(1)?;
        if missing.contains(&id) {
            let building: String = row.get(2)?;
            let name: String = row.get(3)?;
            by_user
                .entry(row.get(0)?)
                .or_default()
                .push(format!("• {building} / {name} (ID {id})"));
        }
    }
    Ok(by_user
        .into_iter()
        .map(|(user, rooms)| (user, reminder_text(&rooms)))
        .collect())
}

/// Read-only preflight at the transport boundary. A colleague may have
/// reported, an assignment changed, or the local window closed since enqueue.
pub(crate) fn reminder_current(
    conn: &Connection,
    event: &str,
    user: &str,
    text: &str,
    now: i64,
) -> AlertResult<bool> {
    if !event.starts_with("reminder:") {
        return Ok(true);
    }
    let day = local_time::local_day(&local_time::local_zone(conn)?, now)?;
    if event != format!("reminder:{day}:{user}") {
        return Ok(false);
    }
    let active: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM reminder_deliveries d JOIN max_outbox o ON d.user_id=o.user_id
         WHERE d.local_day=? AND d.user_id=? AND o.event_id=? AND d.status='pending'
               AND o.delivered_at IS NULL AND d.attempts+o.attempts<=3)",
        params![day, user, event],
        |row| row.get(0),
    )?;
    Ok(active
        && pending_reminders(conn, now)?
            .get(user)
            .is_some_and(|current| current == text))
}

fn reminders(conn: &Connection, now: i64, stamp: &str) -> AlertResult<usize> {
    let mut due = pending_reminders(conn, now)?;
    // Reconcile only our own durable claims. Never call an enqueue a delivery.
    let mut stmt = conn.prepare(
        "SELECT d.local_day,d.user_id,o.event_id,o.text,o.delivered_at,
                d.attempts+o.attempts,f.failed_at
         FROM reminder_deliveries d JOIN max_outbox o ON o.event_id='reminder:'||d.local_day||':'||d.user_id
         LEFT JOIN max_delivery_failures f ON f.event_id=o.event_id
         WHERE d.status='pending' AND d.user_id=o.user_id",
    )?;
    let claimed = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, Option<String>>(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if due.is_empty() && claimed.is_empty() {
        return Ok(0);
    }
    let day = local_time::local_day(&local_time::local_zone(conn)?, now)?;
    for (date, user, event, old, delivered, attempts, failed) in claimed {
        let current = if date == day { due.remove(&user) } else { None };
        let (status, when) = if let Some(at) = delivered {
            ("sent", at)
        } else if let Some(at) = failed {
            ("failed", at)
        } else if let Some(text) = current.filter(|_| attempts <= 3) {
            if old != text {
                conn.execute(
                    "UPDATE max_outbox SET text=? WHERE event_id=? AND delivered_at IS NULL",
                    params![text, event],
                )?;
            }
            continue;
        } else {
            conn.execute(
                "DELETE FROM max_outbox WHERE event_id=? AND delivered_at IS NULL",
                [&event],
            )?;
            ("failed", stamp.to_owned())
        };
        conn.execute(
            "UPDATE reminder_deliveries SET status=?,attempts=min(3,?),updated_at=? WHERE local_day=? AND user_id=?",
            params![status,attempts,when,date,user],
        )?;
    }
    let mut queued = 0;
    for (user, message) in due {
        let event = format!("reminder:{day}:{user}");
        // Preserve Python claims across upgrades. Once the durable outbox
        // owns this claim, retries are handled only by the bot.
        if conn.execute(
            "INSERT INTO reminder_deliveries(local_day,user_id,status,attempts,updated_at)
             SELECT ?,?,'pending',1,? WHERE NOT EXISTS (SELECT 1 FROM max_inbox WHERE event_id=?)
             ON CONFLICT(local_day,user_id) DO UPDATE SET
                  status='pending', attempts=reminder_deliveries.attempts+1,updated_at=excluded.updated_at
             WHERE reminder_deliveries.status IN ('failed','pending') AND reminder_deliveries.attempts<3
                   AND unixepoch(reminder_deliveries.updated_at)<=?",
            params![day,user,stamp,event,now-300],
        )? > 0 && notify::queue_notice(conn,&event,&user,&message,stamp,true)? {
            queued += 1;
        }
    }
    Ok(queued)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Fixture {
        _dir: tempfile::TempDir,
        path: PathBuf,
        conn: Connection,
        now: i64,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("fixture.sqlite3");
            crate::db_init::initialize(&path).unwrap();
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "INSERT INTO settings VALUES
                    ('timezone','Asia/Vladivostok'),('max_token','fixture'),
                    ('alerts_enabled','0'),('alert_cooldown_minutes','60'),('stale_hours','26'),
                    ('reminders_enabled','0'),('reminder_time','09:00'),
                    ('reminder_window_minutes','120'),('reminder_days','0,1,2,3,4');
                 INSERT INTO rooms(id,building,name,created_at) VALUES
                    (1,'А','101','2025-01-01T00:00:00+00:00'),
                    (2,'Б','201','2025-01-01T00:00:00+00:00');
                 INSERT INTO max_bindings VALUES('11',1),('22',2);",
            )
            .unwrap();
            let now = conn
                .query_row("SELECT unixepoch('2026-11-15 23:00:00')", [], |row| {
                    row.get(0)
                })
                .unwrap();
            Self {
                _dir: dir,
                path,
                conn,
                now,
            }
        }

        fn tick(&self, offset: i64) -> usize {
            queue_due_alerts(&self.path, self.now + offset).unwrap()
        }
        fn count(&self, table: &str) -> i64 {
            self.conn
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap()
        }
        fn notice(&self) -> (String, String, String) {
            self.conn.query_row(
                "SELECT event_id,user_id,text FROM max_outbox JOIN max_outbox_ui USING(event_id)
                 WHERE delivered_at IS NULL AND delivery_mode='notice' AND notify=1",
                [],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))
            ).unwrap()
        }
        fn reading(&self, offset: i64, source: &str, temp: f64) {
            self.conn
                .execute(
                    "INSERT INTO readings(room_id,value,source,observed_at) VALUES(1,?,?,?)",
                    params![temp, source, updates_http::unix_to_iso(self.now + offset)],
                )
                .unwrap();
        }
    }

    #[test]
    fn temperature_only_uses_latest_fresh_automatic_measurement_and_rearms() {
        let f = Fixture::new();
        f.reading(-27 * 3600, "ha", 17.0);
        f.conn
            .execute_batch("UPDATE settings SET value='1' WHERE key='alerts_enabled'")
            .unwrap();
        assert_eq!(f.tick(0), 0);
        f.reading(0, "ha", 15.0);
        f.reading(0, "manual", 30.0);
        assert_eq!(f.tick(0), 0);
        f.reading(1, "max", 14.0);
        assert_eq!(f.tick(1), 0);
        f.reading(2, "ha", 17.0);
        assert_eq!(f.tick(2), 1);
        let (_, user, text) = f.notice();
        assert_eq!(user, "11");
        assert!(text.contains("ниже минимума") && text.contains("А / 101: 17 °C"));
        assert_eq!(f.tick(3602), 0);
        f.reading(3603, "ha", 17.5);
        assert_eq!(f.tick(3603), 1);
        f.reading(3663, "ha", 17.4);
        assert_eq!(f.tick(3663), 0);
        f.reading(3723, "ha", 25.0);
        assert_eq!(f.tick(3723), 1);
        f.reading(3783, "ha", 24.0);
        assert_eq!(f.tick(3783), 0);
        f.reading(3843, "ha", 26.0);
        assert_eq!(f.tick(3843), 1);
        f.conn
            .execute_batch("UPDATE settings SET value='0' WHERE key='alerts_enabled'")
            .unwrap();
        f.reading(3903, "ha", 15.0);
        assert_eq!(f.tick(3903), 0);
    }

    #[test]
    fn sensors_use_applied_config_hint_and_distinct_building_recipients() {
        let f = Fixture::new();
        f.conn.execute_batch(r#"
            INSERT INTO max_users(user_id,seen_at) VALUES('77','2025-01-01'),('88','2025-01-01');
            INSERT INTO building_accounts VALUES
               ('one','А','','','','77'),('two','А','','','','77'),('other','Б','','','','88');
            INSERT INTO sensor_devices(id,name,room_id,enrollment_until,config,token_hash,created_at,
                                       last_seen,config_version,battery_mv)
              VALUES('dev','SHT',1,0,'{"version":2,"enabled":true,"send_s":5,"measure_s":100,"cutoff_mv":3900,"wifi_min_mv":3900}',
                     'fixture','2025-01-01',unixepoch('2026-11-15 22:00:00'),1,3800);
            INSERT INTO sensor_config_history VALUES('dev',1,'{"version":1,"send_s":86400,"measure_s":200,"cutoff_mv":3200,"wifi_min_mv":3300}');
        "#).unwrap();
        assert_eq!(f.tick(0), 0);
        f.conn
            .execute_batch("UPDATE sensor_devices SET battery_mv=3450")
            .unwrap();
        assert_eq!(f.tick(60), 1);
        let (id, user, text) = f.notice();
        assert!(id.starts_with("sensor-alert:"));
        assert_eq!(user, "77");
        assert!(text.contains("низкое напряжение аккумулятора (3.45 В)"));
        assert_eq!(f.tick(120), 0);
        f.conn
            .execute("UPDATE sensor_devices SET next_send_hint=?", [f.now])
            .unwrap();
        assert_eq!(f.tick(900), 0);
        assert_eq!(f.tick(901), 1);
        assert_eq!(f.count("max_outbox"), 1);
        assert!(f.notice().2.contains("пропущен сеанс связи"));
        f.conn
            .execute_batch(
                "UPDATE max_outbox SET delivered_at='2026-11-15T23:16:00+00:00';
            UPDATE sensor_devices SET battery_mv=4000,next_send_hint=NULL",
            )
            .unwrap();
        assert_eq!(f.tick(960), 0);
        assert_eq!(f.count("sensor_alert_state"), 0);
        assert_eq!(f.count("max_outbox"), 1);
        f.conn
            .execute_batch("UPDATE sensor_devices SET battery_mv=3400")
            .unwrap();
        assert_eq!(f.tick(1020), 1);
        assert_ne!(f.notice().0, id);
        f.conn
            .execute_batch("UPDATE rooms SET active=0 WHERE id=1")
            .unwrap();
        assert_eq!(f.tick(1080), 0);
        assert_eq!(f.count("sensor_alert_state"), 0);
        assert_eq!(f.count("max_outbox"), 1);
    }

    #[test]
    fn reminders_respect_local_calendar_pending_sync_and_colleagues() {
        let f = Fixture::new();
        f.conn.execute_batch(r#"
            UPDATE settings SET value='1' WHERE key='reminders_enabled';
            INSERT INTO settings VALUES ('school_calendar','{"exceptions":[
                {"building":"","start":"2026-11-16","end":"2026-11-16","expected":false},
                {"building":"А","start":"2026-11-16","end":"2026-11-16","expected":true}]}');
            INSERT INTO rooms(id,building,name,created_at) VALUES
                (3,'А','102','2025-01-01'),(4,'А','103','2025-01-01'),(5,'А','104','2025-01-01');
            INSERT INTO max_bindings VALUES('11',2),('11',3),('11',4),('11',5);
            INSERT INTO readings(room_id,value,source,observed_at) VALUES(4,20,'manual','2026-11-15T16:00:00+00:00');
            INSERT INTO sensor_devices(id,name,room_id,enrollment_until,token_hash,config,created_at,next_send_hint)
                VALUES('dev','SHT',3,0,'fixture','{}','2025-01-01',unixepoch('2026-11-16 08:00:00'));
        "#).unwrap();
        assert_eq!(f.tick(-86400), 0);
        assert_eq!(f.tick(-1), 0);
        assert_eq!(f.tick(0), 1);
        assert_eq!(f.tick(60), 0);
        assert_eq!(f.count("max_outbox"), 1);
        let (id, user, text) = f.notice();
        assert_eq!(id, "reminder:2026-11-16:11");
        assert!(text.contains("101") && text.contains("104"));
        for excluded in ["102", "103", "201"] {
            assert!(!text.contains(excluded));
        }
        assert!(reminder_current(&f.conn, &id, &user, &text, f.now + 61).unwrap());
        assert!(!reminder_current(&f.conn, &id, &user, &text, f.now + 7200).unwrap());
        f.reading(70, "max", 21.0);
        assert!(!reminder_current(&f.conn, &id, &user, &text, f.now + 71).unwrap());
        assert_eq!(f.tick(120), 0);
        assert!(!f.notice().2.contains("101"));
        f.conn
            .execute_batch("DELETE FROM max_bindings WHERE room_id=5")
            .unwrap();
        assert_eq!(f.tick(180), 0);
        assert_eq!(f.count("max_outbox"), 0);
    }

    #[test]
    fn python_claims_and_delivery_receipts_survive_restarts() {
        let f = Fixture::new();
        f.conn
            .execute_batch(
                "UPDATE settings SET value='1' WHERE key='reminders_enabled';
             INSERT INTO reminder_deliveries VALUES
              ('2026-11-16','11','sent',1,'2026-11-15T23:00:00+00:00'),
              ('2026-11-16','22','failed',1,'2026-11-15T23:00:00+00:00');",
            )
            .unwrap();
        assert_eq!(f.tick(299), 0);
        assert_eq!(f.tick(300), 1);
        let (event, user, text) = f.notice();
        assert_eq!(user, "22");
        f.conn
            .execute_batch("UPDATE max_outbox SET attempts=2")
            .unwrap();
        assert!(!reminder_current(&f.conn, &event, &user, &text, f.now + 320).unwrap());
        f.conn
            .execute_batch(
                "UPDATE max_outbox SET attempts=1,delivered_at='2026-11-15T23:11:00+00:00'",
            )
            .unwrap();
        assert_eq!(f.tick(7200), 0);
        assert_eq!(f.count("reminder_deliveries WHERE status='sent'"), 2);
        assert_eq!(f.count("reminder_deliveries WHERE attempts=3"), 1);
        assert_eq!(f.tick(86400), 2);
        assert_eq!(f.tick(86460), 0);
        assert_eq!(f.tick(86400 + 7200), 0);
        assert_eq!(f.count("max_outbox"), 1);
    }

    #[test]
    fn reminder_fold_zero_and_elapsed_window() {
        let f = Fixture::new();
        f.conn
            .execute_batch(
                "UPDATE settings SET value='Europe/Berlin' WHERE key='timezone';
             UPDATE settings SET value='1' WHERE key='reminders_enabled';
             UPDATE settings SET value='6' WHERE key='reminder_days';
             UPDATE settings SET value='02:15' WHERE key='reminder_time';
             UPDATE settings SET value='30' WHERE key='reminder_window_minutes';",
            )
            .unwrap();
        let due = |when: &str| {
            let now = f
                .conn
                .query_row("SELECT unixepoch(?)", [when], |row| row.get(0))
                .unwrap();
            !pending_reminders(&f.conn, now).unwrap().is_empty()
        };
        assert!(!due("2026-03-29 01:14:59"));
        assert!(due("2026-03-29 01:15:00"));
        assert!(!due("2026-03-29 01:45:00"));
        assert!(due("2026-10-25 00:15:00"));
        assert!(!due("2026-10-25 01:15:00"));
        f.conn
            .execute_batch("UPDATE settings SET value='75' WHERE key='reminder_window_minutes'")
            .unwrap();
        assert!(due("2026-10-25 01:10:00"));
        assert!(!due("2026-10-25 01:30:00"));
    }

    #[test]
    fn maintenance_token_and_failed_outbox_do_not_consume_claims() {
        let f = Fixture::new();
        f.reading(0, "ha", 27.0);
        f.conn
            .execute_batch(
                "UPDATE settings SET value='1' WHERE key IN ('reminders_enabled','alerts_enabled');
            DELETE FROM settings WHERE key='max_token';",
            )
            .unwrap();
        assert_eq!(f.tick(0), 0);
        f.conn
            .execute_batch("INSERT INTO settings VALUES('max_token','fixture')")
            .unwrap();
        let guard = write_gate::exclusive(&f.path, false).unwrap();
        assert!(queue_due_alerts(&f.path, f.now).is_err());
        drop(guard);
        f.conn.execute_batch("CREATE TRIGGER refuse BEFORE INSERT ON max_outbox BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
        assert!(queue_due_alerts(&f.path, f.now).is_err());
        for table in [
            "max_inbox",
            "max_outbox",
            "max_outbox_ui",
            "temperature_alert_state",
            "reminder_deliveries",
        ] {
            assert_eq!(f.count(table), 0);
        }
        f.conn.execute_batch("DROP TRIGGER refuse").unwrap();
        assert_eq!(f.tick(60), 2);
        assert_eq!(f.tick(120), 0);
    }
}
