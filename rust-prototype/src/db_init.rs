use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use std::{error::Error, fs, path::Path, time::Duration};

pub const SCHEMA_VERSION: i64 = 13;
const SCHEMA_V1: &str = include_str!("../../termokontur/schema_v1.sql");

fn add_columns(conn: &Connection, table: &str, columns: &[(&str, &str)]) -> Result<Vec<String>, Box<dyn Error>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({})", table))?;
    let present: Result<std::collections::HashSet<String>, _> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect();
    let present = present?;
    let mut added = Vec::new();
    for (col, def) in columns {
        if !present.contains(*col) {
            conn.execute(&format!("ALTER TABLE {} ADD COLUMN {} {}", table, col, def), [])?;
            added.push((*col).to_string());
        }
    }
    Ok(added)
}

fn migration_1(conn: &Connection, stamp: &str) -> Result<(), Box<dyn Error>> {
    conn.execute_batch(SCHEMA_V1)?;

    add_columns(conn, "max_outbox_ui", &[
        ("origin_mid", "TEXT"),
        ("delivery_mode", "TEXT NOT NULL DEFAULT 'menu'"),
        ("notify", "INTEGER NOT NULL DEFAULT 1"),
        ("chat_id", "TEXT"),
    ])?;

    add_columns(conn, "temperature_alert_state", &[
        ("last_reading_id", "INTEGER NOT NULL DEFAULT 0"),
    ])?;

    add_columns(conn, "notification_recipients", &[
        ("delivered_at", "TEXT"),
    ])?;

    let added_sensor = add_columns(conn, "sensor_devices", &[
        ("sensor_type", "TEXT NOT NULL DEFAULT 'sht4x'"),
        ("restore_pending", "INTEGER NOT NULL DEFAULT 0"),
        ("last_complete_sync", "INTEGER"),
    ])?;

    if added_sensor.iter().any(|c| c == "last_complete_sync") {
        conn.execute("UPDATE sensor_devices SET last_complete_sync=last_seen", [])?;
    }

    conn.execute(
        "INSERT INTO room_activity(room_id,changed_at,active) SELECT id,?1,0 FROM rooms r WHERE active=0 AND NOT EXISTS (SELECT 1 FROM room_activity a WHERE a.room_id=r.id)",
        [stamp],
    )?;

    let changed = conn.execute(
        "INSERT OR IGNORE INTO app_state(key,value) VALUES('binding_history_since',?1)",
        [stamp],
    )?;
    if changed > 0 {
        conn.execute(
            "INSERT INTO max_binding_periods(user_id,room_id,starts_at) SELECT user_id,room_id,?1 FROM max_bindings",
            [stamp],
        )?;
    }
    Ok(())
}

fn migration_2(conn: &Connection, _: &str) -> Result<(), Box<dyn Error>> {
    add_columns(conn, "sensor_devices", &[("model", "TEXT NOT NULL DEFAULT 'c3-sht40-v1'")])?;
    Ok(())
}

fn migration_3(conn: &Connection, _: &str) -> Result<(), Box<dyn Error>> {
    conn.execute("UPDATE sensor_devices SET enabled=0 WHERE model<>'c3-sht40-v1'", [])?;
    Ok(())
}

fn migration_4(conn: &Connection, _: &str) -> Result<(), Box<dyn Error>> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS sensor_factory_tickets (ticket_hash TEXT PRIMARY KEY, hardware_id TEXT NOT NULL UNIQUE, name TEXT NOT NULL, room_id INTEGER NOT NULL, sensor_type TEXT NOT NULL, config TEXT NOT NULL, expires INTEGER NOT NULL, consumed_fp TEXT)",
        [],
    )?;
    Ok(())
}

fn migration_5(conn: &Connection, _: &str) -> Result<(), Box<dyn Error>> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS sensor_room_history (device_id TEXT NOT NULL REFERENCES sensor_devices(id), starts_at INTEGER NOT NULL, room_id INTEGER NOT NULL REFERENCES rooms(id), PRIMARY KEY(device_id, starts_at))",
        [],
    )?;
    conn.execute("INSERT OR IGNORE INTO sensor_room_history SELECT id,0,room_id FROM sensor_devices", [])?;
    conn.execute(
        "CREATE TABLE IF NOT EXISTS sensor_record_receipts (device_id TEXT NOT NULL REFERENCES sensor_devices(id), seq INTEGER NOT NULL, fingerprint TEXT NOT NULL, PRIMARY KEY(device_id, seq))",
        [],
    )?;
    Ok(())
}

fn migration_6(conn: &Connection, _: &str) -> Result<(), Box<dyn Error>> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS session_revocations (digest TEXT PRIMARY KEY, expires_at INTEGER NOT NULL)",
        [],
    )?;
    conn.execute("CREATE INDEX IF NOT EXISTS session_revocations_expiry ON session_revocations(expires_at)", [])?;
    Ok(())
}

fn migration_7(conn: &Connection, _: &str) -> Result<(), Box<dyn Error>> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS max_delivery_failures (event_id TEXT PRIMARY KEY REFERENCES max_outbox(event_id) ON DELETE CASCADE, status_code INTEGER NOT NULL, failed_at TEXT NOT NULL)",
        [],
    )?;
    Ok(())
}

fn migration_8(conn: &Connection, _: &str) -> Result<(), Box<dyn Error>> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS admin_audit (id INTEGER PRIMARY KEY, recorded_at TEXT NOT NULL, method TEXT NOT NULL, route TEXT NOT NULL, target TEXT NOT NULL, status INTEGER NOT NULL)",
        [],
    )?;
    Ok(())
}

fn migration_9(conn: &Connection, _: &str) -> Result<(), Box<dyn Error>> {
    add_columns(conn, "sensor_devices", &[
        ("sync_incomplete", "INTEGER NOT NULL DEFAULT 0 CHECK(sync_incomplete IN (0,1))"),
    ])?;
    conn.execute(
        "UPDATE sensor_devices SET sync_incomplete=1 WHERE last_seen IS NOT NULL AND (last_complete_sync IS NULL OR last_seen > last_complete_sync)",
        [],
    )?;
    Ok(())
}

fn migration_10(conn: &Connection, _: &str) -> Result<(), Box<dyn Error>> {
    add_columns(conn, "sensor_devices", &[("next_send_hint", "INTEGER")])?;
    conn.execute(
        "CREATE TABLE IF NOT EXISTS sensor_config_history (device_id TEXT NOT NULL REFERENCES sensor_devices(id) ON DELETE CASCADE, version INTEGER NOT NULL, config TEXT NOT NULL, PRIMARY KEY(device_id, version))",
        [],
    )?;
    Ok(())
}

fn migration_11(conn: &Connection, _: &str) -> Result<(), Box<dyn Error>> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS sensor_boot_debug (device_id TEXT PRIMARY KEY REFERENCES sensor_devices(id) ON DELETE CASCADE, command_id TEXT NOT NULL UNIQUE, duration_s INTEGER NOT NULL CHECK(duration_s IN (300,900,1800,3600)), send_now INTEGER NOT NULL CHECK(send_now IN (0,1)), preserve_schedule INTEGER NOT NULL CHECK(preserve_schedule IN (0,1)), expires_at INTEGER NOT NULL, accepted_at INTEGER)",
        [],
    )?;
    Ok(())
}

fn migration_12(conn: &Connection, _: &str) -> Result<(), Box<dyn Error>> {
    add_columns(conn, "sensor_devices", &[
        ("pending_sensor_type", "TEXT"),
        ("config_restore_pending", "INTEGER NOT NULL DEFAULT 0 CHECK(config_restore_pending IN (0,1))"),
    ])?;
    Ok(())
}

fn migration_13(conn: &Connection, _: &str) -> Result<(), Box<dyn Error>> {
    add_columns(conn, "max_inbox", &[("bot_scope", "TEXT NOT NULL DEFAULT ''")])?;
    conn.execute("CREATE INDEX IF NOT EXISTS max_inbox_bot_scope ON max_inbox(bot_scope)", [])?;
    
    let token: Option<String> = conn.query_row(
        "SELECT value FROM settings WHERE key='max_token'",
        [],
        |row| row.get(0),
    ).optional()?;

    if let Some(tok) = token {
        if !tok.is_empty() {
            let scope = crate::max_ui::credential_scope(&tok);
            conn.execute("UPDATE max_inbox SET bot_scope=?1 WHERE bot_scope=''", [&scope])?;
            conn.execute(
                "INSERT OR IGNORE INTO app_state(key,value) SELECT ?1,value FROM app_state WHERE key='max_marker' AND value<>''",
                [&format!("max_marker:{scope}")],
            )?;
        }
    }
    Ok(())
}

pub fn initialize(path: &Path) -> Result<(), Box<dyn Error>> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;")?;

    migrate(&mut conn)
}

fn repair_legacy_report_timestamps(conn: &Connection) -> rusqlite::Result<()> {
    // Rust 1.47.1's migration_1 stored integer Unix seconds as text in these
    // three fields. Repair only that format, not timestamps written by Python
    // or normal service operation. Keep schema v13 readable after rollback.
    for (table, column, scope) in [
        ("room_activity", "changed_at", "active=0"),
        ("max_binding_periods", "starts_at", "1"),
        ("app_state", "value", "key='binding_history_since'"),
    ] {
        let epoch = format!("CAST({column} AS INTEGER)");
        let stamp = format!("strftime('%Y-%m-%dT%H:%M:%S+00:00', {epoch}, 'unixepoch')");
        conn.execute(
            &format!("UPDATE {table} SET {column}={stamp}
                      WHERE {scope} AND {column} GLOB '[0-9]*'
                        AND {column}=CAST({epoch} AS TEXT) AND {stamp} IS NOT NULL"),
            [],
        )?;
    }
    Ok(())
}

pub(crate) fn migrate(conn: &mut Connection) -> Result<(), Box<dyn Error>> {
    // Web and MAX may start together. Reserve the writer before reading or
    // repairing the schema to avoid a deferred transaction upgrade race.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if !(0..=SCHEMA_VERSION).contains(&current) {
        return Err(format!("Unsupported schema version: {}", current).into());
    }

    if current < SCHEMA_VERSION {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        let stamp = crate::offline_http::updates_http::unix_to_iso(now.as_secs() as i64);

        type MigrationFn = fn(&Connection, &str) -> Result<(), Box<dyn Error>>;
        let migrations: &[MigrationFn] = &[
            migration_1,
            migration_2,
            migration_3,
            migration_4,
            migration_5,
            migration_6,
            migration_7,
            migration_8,
            migration_9,
            migration_10,
            migration_11,
            migration_12,
            migration_13,
        ];

        for (idx, migration) in migrations[current as usize..].iter().enumerate() {
            let next_ver = current + idx as i64 + 1;
            migration(&tx, &stamp)?;
            tx.execute(&format!("PRAGMA user_version = {}", next_ver), [])?;
        }
    }
    repair_legacy_report_timestamps(&tx)?;
    tx.commit()?;
    Ok(())
}

pub fn bootstrap_admin(conn: &Connection) -> Result<(), Box<dyn Error>> {
    let exists: bool = conn.query_row(
        "SELECT 1 FROM admin_account WHERE id=1",
        [],
        |_| Ok(true),
    ).optional()?.unwrap_or(false);

    if exists {
        return Ok(());
    }

    let initial = std::env::var("TERMOKONTUR_ADMIN_PASSWORD").unwrap_or_default();
    if initial.len() < 8 || initial.len() > 4096 || initial.starts_with("REPLACE_WITH_") {
        return Err("Set a unique TERMOKONTUR_ADMIN_PASSWORD (8-4096 chars) for first setup".into());
    }

    let (salt, hash) = crate::auth::hash_password(&initial).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO admin_account(id, salt, password_hash, session_epoch) VALUES (1, ?1, ?2, 1) ON CONFLICT(id) DO NOTHING",
        rusqlite::params![salt, hash],
    )?;
    Ok(())
}

pub fn bootstrap_settings(conn: &Connection) -> Result<(), Box<dyn Error>> {
    let bootstrapped: bool = conn.query_row(
        "SELECT 1 FROM settings WHERE key='__bootstrapped'",
        [],
        |_| Ok(true),
    ).optional()?.unwrap_or(false);

    if bootstrapped {
        return Ok(());
    }

    let claimed = conn.execute(
        "INSERT INTO settings(key, value) VALUES('__bootstrapped', '1') ON CONFLICT(key) DO NOTHING",
        [],
    )?;
    if claimed == 0 {
        return Ok(());
    }

    let env_defaults = [
        ("organization_name", ("TERMOKONTUR_ORGANIZATION", "Термоконтур")),
        ("timezone", ("TERMOKONTUR_TZ", "UTC")),
        ("stale_hours", ("TERMOKONTUR_STALE_HOURS", "26")),
        ("reminders_enabled", ("TERMOKONTUR_REMINDERS_ENABLED", "0")),
        ("reminder_time", ("TERMOKONTUR_REMINDER_TIME", "09:00")),
        ("reminder_days", ("TERMOKONTUR_REMINDER_DAYS", "0,1,2,3,4")),
        ("reminder_window_minutes", ("TERMOKONTUR_REMINDER_WINDOW_MINUTES", "120")),
        ("backup_interval_days", ("TERMOKONTUR_BACKUP_INTERVAL_DAYS", "1")),
        ("backup_keep", ("TERMOKONTUR_BACKUP_KEEP", "30")),
        ("retention_days", ("TERMOKONTUR_RETENTION_DAYS", "0")),
        ("alerts_enabled", ("TERMOKONTUR_ALERTS_ENABLED", "0")),
        ("alert_cooldown_minutes", ("TERMOKONTUR_ALERT_COOLDOWN_MINUTES", "60")),
    ];

    for (key, (env_var, default_val)) in env_defaults {
        let val = std::env::var(env_var).unwrap_or_else(|_| default_val.to_string());
        conn.execute(
            "INSERT OR IGNORE INTO settings(key, value) VALUES (?1, ?2)",
            [key, val.as_str()],
        )?;
    }

    for (key, env_var) in [("max_token", "MAX_BOT_TOKEN"), ("ingest_key", "TERMOKONTUR_INGEST_KEY")] {
        let val = std::env::var(env_var).unwrap_or_default();
        if val.len() >= 20 && !val.starts_with("REPLACE_WITH_") {
            conn.execute(
                "INSERT OR IGNORE INTO settings(key, value) VALUES (?1, ?2)",
                [key, val.as_str()],
            )?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_room_history_uses_iso_dates_and_survives_restart() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_V1).unwrap();
        conn.execute_batch("INSERT INTO rooms(id,building,name,active,created_at)
            VALUES(1,'A','101',0,'2025-01-01T00:00:00+00:00');
            INSERT INTO max_bindings VALUES('person',1)").unwrap();
        migrate(&mut conn).unwrap();
        migrate(&mut conn).unwrap();
        let dates: (String,String,String) = conn.query_row(
            "SELECT changed_at,starts_at,value FROM room_activity,max_binding_periods,app_state
             WHERE key='binding_history_since'", [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))
        ).unwrap();
        assert!(dates.0.contains('T') && dates.0.ends_with("+00:00"));
        assert_eq!(dates.0, dates.1);
        assert_eq!(dates.0, dates.2);
        assert_eq!(conn.query_row("SELECT count(*) FROM max_binding_periods", [], |r| r.get::<_,i64>(0)).unwrap(), 1);
    }

    #[test]
    fn repairs_existing_v13_report_dates_without_schema_bump_or_repeat_writes() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("fixture.sqlite3");
        initialize(&db).unwrap();
        let conn = Connection::open(&db).unwrap();
        let epoch = "1767830400";
        let iso = "2026-01-08T00:00:00+00:00";
        conn.execute_batch(
            "DELETE FROM app_state WHERE key='binding_history_since';
             INSERT INTO app_state VALUES('max_marker','1767830400');
             INSERT INTO settings VALUES('timezone','UTC'),('reminder_days','0,1,2,3,4,5,6');
             INSERT INTO rooms(id,building,name,active,created_at) VALUES
                (1,'A','101',0,'2026-01-01T00:00:00+00:00'),
                (2,'A','102',1,'2026-01-01T00:00:00+00:00');
             INSERT INTO room_activity(room_id,changed_at,active)
                VALUES(2,'2026-01-04T00:00:00+00:00',1);
             INSERT INTO max_bindings VALUES('person',2);",
        ).unwrap();
        // Emulate the original v1 data import, which received .as_secs().to_string().
        migration_1(&conn, epoch).unwrap();
        let report = || crate::offline_http::reports_http::build_report(
            &conn, "", 1_768_003_200, &[
                ("start".to_owned(), "2026-01-07".to_owned()),
                ("end".to_owned(), "2026-01-09".to_owned()),
            ].into_iter().collect(),
        ).unwrap().unwrap();

        let before = report();
        assert_eq!(before["summary"]["rooms_total"], 3);
        assert_eq!(before["staff"][0]["assigned_room_days"], 3);
        assert!(before["staff_history_since"].is_null());

        initialize(&db).unwrap();
        let after = report();
        assert_eq!(after["summary"]["rooms_total"], 4);
        assert_eq!(after["staff"][0]["assigned_room_days"], 2);
        assert_eq!(after["staff_history_since"], "2026-01-08");
        assert_eq!(conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(), SCHEMA_VERSION);

        let dates: (String, String, String, String, String) = conn.query_row(
            "SELECT (SELECT changed_at FROM room_activity WHERE room_id=1),
                    (SELECT changed_at FROM room_activity WHERE room_id=2),
                    (SELECT starts_at FROM max_binding_periods),
                    (SELECT value FROM app_state WHERE key='binding_history_since'),
                    (SELECT value FROM app_state WHERE key='max_marker')",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        ).unwrap();
        assert_eq!(dates, (
            iso.into(), "2026-01-04T00:00:00+00:00".into(), iso.into(), iso.into(), epoch.into(),
        ));
        let mut conn = conn;
        let changed = conn.total_changes();
        migrate(&mut conn).unwrap();
        assert_eq!(conn.total_changes(), changed);
    }

    #[test]
    fn test_fresh_db_init_and_bootstrap() {
        let dir = std::env::temp_dir().join(format!(
            "tk_db_init_{}",
            crate::auth::random_hex(6).unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.db");

        std::env::set_var("TERMOKONTUR_ADMIN_PASSWORD", "secure-admin-password-123");
        std::env::set_var("MAX_BOT_TOKEN", "12345678901234567890token");
        std::env::set_var("TERMOKONTUR_INGEST_KEY", "12345678901234567890key");

        initialize(&db_path).unwrap();

        let conn = Connection::open(&db_path).unwrap();
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        let integrity: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap();
        assert_eq!(integrity, "ok");

        let fk_check: usize = conn.prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query_map([], |_| Ok(()))
            .unwrap()
            .count();
        assert_eq!(fk_check, 0);

        bootstrap_admin(&conn).unwrap();
        bootstrap_admin(&conn).unwrap(); // Idempotency

        let admin_exists: bool = conn.query_row("SELECT 1 FROM admin_account WHERE id=1", [], |_| Ok(true))
            .optional()
            .unwrap()
            .unwrap_or(false);
        assert!(admin_exists);

        bootstrap_settings(&conn).unwrap();
        bootstrap_settings(&conn).unwrap(); // Idempotency

        let org_name: String = conn.query_row("SELECT value FROM settings WHERE key='organization_name'", [], |r| r.get(0)).unwrap();
        assert_eq!(org_name, "Термоконтур");

        let max_token: String = conn.query_row("SELECT value FROM settings WHERE key='max_token'", [], |r| r.get(0)).unwrap();
        assert_eq!(max_token, "12345678901234567890token");
    }
}
