//! Schedule durable MAX notices for autonomous sensors.
use super::{daily, notify, updates_http};
use crate::{max_ui, write_gate};
use rusqlite::{params, Connection, OpenFlags, TransactionBehavior};
use serde_json::Value;
use std::{collections::HashMap, error::Error, path::Path, time::Duration};

type AlertResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

pub(crate) fn queue_due_alerts(path: &Path, now: i64) -> AlertResult<usize> {
    let _guard = write_gate::activity(path)?;
    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.pragma_update(None, "foreign_keys", true)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if max_ui::current_connection(&tx)?.token.is_empty() {
        return Ok(0);
    }
    let queued = sensor_alerts(&tx, now, &updates_http::unix_to_iso(now))?;
    tx.commit()?;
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
}
