//! Transactional write experiment on a newly created copy, never the input database.
use rusqlite::{backup::Backup, params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::{error::Error, fs::OpenOptions, io::{self, Read}, path::Path, time::Duration};

fn reading_on(conn: &Connection, id: i64) -> rusqlite::Result<Value> {
    conn.query_row(
        "SELECT id,room_id,value,source,reporter,observed_at,external_id FROM readings WHERE id=?",
        [id],
        |r| Ok(json!({
            "id":r.get::<_,i64>(0)?, "room_id":r.get::<_,i64>(1)?,
            "value":r.get::<_,f64>(2)?, "source":r.get::<_,String>(3)?,
            "reporter":r.get::<_,String>(4)?, "observed_at":r.get::<_,String>(5)?,
            "external_id":r.get::<_,Option<String>>(6)?
        })),
    )
}

fn reject(detail: &str) -> Value {
    json!({"error":detail})
}

pub fn add_reading(conn: &mut Connection, input: &Value) -> Result<Value, Box<dyn Error>> {
    conn.pragma_update(None, "foreign_keys", true)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let result = add_reading_on(&tx, input)?;
    if result.get("error").is_none() { tx.commit()?; }
    Ok(result)
}

// Caller owns a transaction and must roll it back on a rejected mutation.
pub fn add_reading_on(conn: &Connection, input: &Value) -> Result<Value, Box<dyn Error>> {
    let room_id = input.get("room_id").and_then(Value::as_i64).ok_or("room_id must be an integer")?;
    let value = input.get("value").and_then(Value::as_f64).ok_or("value must be numeric")?;
    let source = input.get("source").and_then(Value::as_str).ok_or("source must be a string")?;
    let reporter: String = match input.get("reporter") {
        None => "",
        Some(v) => v.as_str().ok_or("reporter must be a string")?,
    }.chars().take(128).collect();
    let external_id = match input.get("external_id") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_str().ok_or("external_id must be a string or null")?),
    };
    if !value.is_finite() || !(-40.0..=60.0).contains(&value) {
        return Ok(reject("Температура должна быть в пределах −40…60 °C"));
    }
    if !matches!(source, "manual" | "max" | "ha") {
        return Ok(reject("Неизвестный источник"));
    }

    let active: Option<i64> = conn.query_row("SELECT active FROM rooms WHERE id=?", [room_id], |r| r.get(0)).optional()?;
    if active.is_none_or(|n| n == 0) {
        return Ok(reject("Кабинет не найден или отключён"));
    }
    let result = conn.execute(
        "INSERT INTO readings(room_id,value,source,reporter,observed_at,external_id) VALUES(?,?,?,?,strftime('%Y-%m-%dT%H:%M:%S+00:00','now'),?)",
        params![room_id, value, source, reporter, external_id],
    );
    let (id, inserted) = match result {
        Ok(_) => (conn.last_insert_rowid(), true),
        Err(err) => {
            if err.sqlite_error_code() != Some(rusqlite::ErrorCode::ConstraintViolation) {
                return Err(err.into());
            }
            let Some(key) = external_id.filter(|s| !s.is_empty()) else {
                return Err(err.into());
            };
            let old: Option<(i64, i64)> = conn.query_row(
                "SELECT id,room_id FROM readings WHERE external_id=?", [key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional()?;
            let Some((id, old_room)) = old else { return Err(err.into()); };
            if old_room != room_id {
                return Ok(reject("Конфликт идентификатора измерения"));
            }
            (id, false)
        }
    };
    let reading = reading_on(conn, id)?;
    Ok(json!({"reading":reading,"inserted":inserted}))
}

type Mutation = fn(&mut Connection, &Value) -> Result<Value, Box<dyn Error>>;

pub fn write_copy(source: &Path, target: &Path, operation: Mutation) -> Result<(), Box<dyn Error>> {
    let mut input = String::new();
    io::stdin().take(65537).read_to_string(&mut input)?;
    if input.len() > 65536 { return Err("input exceeds 64 KiB".into()); }
    let input: Value = serde_json::from_str(&input)?;
    copy_snapshot(source, target)?;
    let result = (|| -> Result<Value, Box<dyn Error>> {
        let mut dst = Connection::open_with_flags(target, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        dst.busy_timeout(Duration::from_secs(15))?;
        operation(&mut dst, &input)
    })();
    match result {
        Ok(value) => {
            if value.get("error").is_some() { std::fs::remove_file(target)?; }
            println!("{value}");
            Ok(())
        }
        Err(err) => {
            std::fs::remove_file(target)?;
            Err(err)
        }
    }
}

pub fn copy_snapshot(source: &Path, target: &Path) -> Result<(), Box<dyn Error>> {
    let src = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    src.busy_timeout(Duration::from_secs(15))?;
    // Exclusive file creation prevents replacing the input, an existing database
    // or a symlink. A failed operation removes only this newly created file.
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(target)?;
    let result = (|| -> Result<(), Box<dyn Error>> {
        let mut dst = Connection::open_with_flags(target, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        dst.busy_timeout(Duration::from_secs(15))?;
        Backup::new(&src, &mut dst)?.run_to_completion(128, Duration::from_millis(10), None)?;
        dst.pragma_update(None, "journal_mode", "DELETE")?;
        Ok(())
    })();
    if let Err(err) = result {
        std::fs::remove_file(target)?;
        return Err(err);
    }
    Ok(())
}
