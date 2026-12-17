//! Isolated experiment, not a production replacement.
mod auth;
mod csv_export;
mod db_init;
mod offline_http;
mod offline_write;
mod offline_room_write;
mod sensor_read;
mod sensor_write;
mod sensor_sync;
mod sensor_mqtt;
mod live_server;
mod max_bot;
mod max_ui;
mod sensor_identity;
mod sensor_setup;
mod workers;
mod write_gate;

use axum::{
    http::{header, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::any,
    Json, Router,
};
use rusqlite::{types::ValueRef, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Map, Value};
use std::{collections::HashMap, error::Error, path::Path, time::Duration};

async fn health(method: Method) -> Response {
    if method == Method::GET {
        Json(json!({"ok": true, "service": "termokontur"})).into_response()
    } else {
        (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "GET")],
            Json(json!({"detail": "Method Not Allowed"})),
        )
            .into_response()
    }
}

async fn security_headers(request: axum::extract::Request, next: Next) -> Response {
    let no_store = request.uri().path().starts_with("/api/");
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    if no_store { headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store")); }
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'"),
    );
    response
}

fn app() -> Router {
    Router::new()
        .route("/health", any(health))
        .layer(middleware::from_fn(security_headers))
}

// Only use an offline SQLite backup, never the live database.
fn check_db(path: &Path) -> rusqlite::Result<i64> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.pragma_update(None, "query_only", true)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    conn.query_row("SELECT COUNT(*) FROM rooms", [], |row| row.get(0))
}

// Experimental offline catalog, with the same SQLite ordering and MAX join as Python.
fn list_rooms(path: &Path, include_inactive: bool) -> Result<Vec<Value>, Box<dyn Error>> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.pragma_update(None, "query_only", true)?;
    conn.execute_batch("BEGIN")?;
    list_rooms_on(&conn, include_inactive)
}

fn list_rooms_on(conn: &Connection, include_inactive: bool) -> Result<Vec<Value>, Box<dyn Error>> {
    let mut users: HashMap<i64, Vec<Value>> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT b.room_id, b.user_id, COALESCE(u.first_name, '') AS first_name, COALESCE(u.last_name, '') AS last_name, COALESCE(u.username, '') AS username FROM max_bindings b LEFT JOIN max_users u ON u.user_id=b.user_id ORDER BY CASE WHEN COALESCE(u.first_name, '')='' AND COALESCE(u.last_name, '')='' THEN 1 ELSE 0 END, u.last_name COLLATE NOCASE, u.first_name COLLATE NOCASE, b.user_id")?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, json!({"user_id": row.get::<_, String>(1)?, "first_name": row.get::<_, String>(2)?, "last_name": row.get::<_, String>(3)?, "username": row.get::<_, String>(4)?}))))?;
        for row in rows {
            let (id, user) = row?;
            users.entry(id).or_default().push(user);
        }
    }
    let mut stmt = conn.prepare(if include_inactive { "SELECT * FROM rooms ORDER BY building, name" } else { "SELECT * FROM rooms WHERE active=1 ORDER BY building, name" })?;
    let names: Vec<String> = stmt.column_names().iter().map(|name| (*name).to_owned()).collect();
    let mut query = stmt.query([])?;
    let mut rooms = Vec::new();
    while let Some(row) = query.next()? {
        let mut room = Map::new();
        for (index, name) in names.iter().enumerate() {
            let value = match row.get_ref(index)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(value) => json!(value),
                ValueRef::Real(value) => json!(value),
                ValueRef::Text(value) => json!(std::str::from_utf8(value)?),
                ValueRef::Blob(_) => return Err("Room catalog contains unsupported binary data".into()),
            };
            room.insert(name.clone(), value);
        }
        let id: i64 = row.get("id")?;
        room.insert("max_users".into(), json!(users.remove(&id).unwrap_or_default()));
        rooms.push(Value::Object(room));
    }
    Ok(rooms)
}

// Read the active bindings used by the MAX bot from an offline backup.
fn bound_rooms(path: &Path, user_id: &str) -> Result<Vec<Value>, Box<dyn Error>> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.pragma_update(None, "query_only", true)?;
    let mut stmt = conn.prepare("SELECT r.* FROM rooms r JOIN max_bindings b ON b.room_id=r.id WHERE b.user_id=? AND r.active=1 ORDER BY r.building, r.name")?;
    let names: Vec<String> = stmt.column_names().iter().map(|name| (*name).to_owned()).collect();
    let mut query = stmt.query([user_id])?;
    let mut rooms = Vec::new();
    while let Some(row) = query.next()? {
        let mut room = Map::new();
        for (index, name) in names.iter().enumerate() {
            let value = match row.get_ref(index)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(value) => json!(value),
                ValueRef::Real(value) => json!(value),
                ValueRef::Text(value) => json!(std::str::from_utf8(value)?),
                ValueRef::Blob(_) => return Err("Room contains unsupported binary data".into()),
            };
            room.insert(name.clone(), value);
        }
        rooms.push(Value::Object(room));
    }
    Ok(rooms)
}

// Choose the predicate before binding, so SQLite can use readings_room_time.
fn reading_query(filter_room: bool) -> String {
    let filter = if filter_room { "WHERE r.room_id=?1" } else { "WHERE ?1 IS NULL" };
    format!("SELECT r.*, p.building, p.name AS room_name, p.floor, p.min_temp, p.max_temp, CASE WHEN r.source='max' THEN COALESCE(NULLIF(TRIM(COALESCE(u.first_name, '') || ' ' || COALESCE(u.last_name, '')), ''), 'MAX ID ' || SUBSTR(r.reporter, 5)) ELSE COALESCE(NULLIF(r.reporter, ''), '—') END AS reporter_display, (SELECT COUNT(*) FROM max_reading_corrections c WHERE c.reading_id=r.id) AS corrections_count FROM readings r JOIN rooms p ON p.id=r.room_id LEFT JOIN max_users u ON r.source='max' AND r.reporter='MAX:' || u.user_id {filter} ORDER BY r.observed_at DESC, r.id DESC LIMIT ?2")
}

// Mirrors GET /api/readings data selection, but only for a disposable offline copy.
fn list_readings(path: &Path, room_id: Option<i64>, limit: i64) -> Result<Vec<Value>, Box<dyn Error>> {
    if !(1..=1000).contains(&limit) { return Err("limit must be between 1 and 1000".into()); }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.pragma_update(None, "query_only", true)?;
    list_readings_on(&conn, room_id, limit)
}

fn list_readings_on(conn: &Connection, room_id: Option<i64>, limit: i64) -> Result<Vec<Value>, Box<dyn Error>> {
    let mut stmt = conn.prepare(&reading_query(room_id.is_some()))?;
    let names: Vec<String> = stmt.column_names().iter().map(|name| (*name).to_owned()).collect();
    let mut query = stmt.query(rusqlite::params![room_id, limit])?;
    let mut readings = Vec::new();
    while let Some(row) = query.next()? {
        let mut reading = Map::new();
        for (index, name) in names.iter().enumerate() {
            let value = match row.get_ref(index)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(value) => json!(value),
                ValueRef::Real(value) => json!(value),
                ValueRef::Text(value) => json!(std::str::from_utf8(value)?),
                ValueRef::Blob(_) => return Err("Reading contains unsupported binary data".into()),
            };
            reading.insert(name.clone(), value);
        }
        readings.push(Value::Object(reading));
    }
    Ok(readings)
}

// Return null for an unknown reading, and an array for an existing reading.
fn reading_corrections(path: &Path, reading_id: i64) -> Result<Option<Vec<Value>>, Box<dyn Error>> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.pragma_update(None, "query_only", true)?;
    conn.execute_batch("BEGIN")?;
    reading_corrections_on(&conn, reading_id)
}

fn reading_corrections_on(conn: &Connection, reading_id: i64) -> Result<Option<Vec<Value>>, Box<dyn Error>> {
    let exists: Option<i64> = conn.query_row("SELECT 1 FROM readings WHERE id=?", [reading_id], |row| row.get(0)).optional()?;
    if exists.is_none() { return Ok(None); }
    let mut stmt = conn.prepare("SELECT c.user_id, c.old_value, c.new_value, c.old_observed_at, c.corrected_at, COALESCE(NULLIF(TRIM(COALESCE(u.first_name, '') || ' ' || COALESCE(u.last_name, '')), ''), 'MAX ID ' || c.user_id) AS actor_display FROM max_reading_corrections c LEFT JOIN max_users u ON u.user_id=c.user_id WHERE c.reading_id=? ORDER BY c.corrected_at, c.event_id")?;
    let rows = stmt.query_map([reading_id], |row| Ok(json!({
        "user_id": row.get::<_, String>(0)?,
        "old_value": row.get::<_, f64>(1)?,
        "new_value": row.get::<_, f64>(2)?,
        "old_observed_at": row.get::<_, String>(3)?,
        "corrected_at": row.get::<_, String>(4)?,
        "actor_display": row.get::<_, String>(5)?,
    })))?;
    Ok(Some(rows.collect::<rusqlite::Result<Vec<_>>>()?))
}

fn reading_options(options: &[std::ffi::OsString]) -> Result<(Option<i64>, i64), Box<dyn Error>> {
    let mut room_id = None;
    let mut limit = None;
    let (pairs, remainder) = options.as_chunks::<2>();
    for pair in pairs {
        let value = pair[1].to_str().ok_or("option value is not UTF-8")?;
        if pair[0] == "--room-id" && room_id.is_none() {
            room_id = Some(value.parse()?);
        } else if pair[0] == "--limit" && limit.is_none() {
            limit = Some(value.parse()?);
        } else { return Err("unknown or repeated option".into()); }
    }
    if !remainder.is_empty() { return Err("missing option value".into()); }
    Ok((room_id, limit.unwrap_or(200)))
}

fn default_db_path() -> std::path::PathBuf {
    std::env::var_os("TERMOKONTUR_DB")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/data/termokontur.sqlite3"))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:18092").await?;
            eprintln!("Experimental server on http://127.0.0.1:18092/health");
            axum::serve(listener, app())
                .with_graceful_shutdown(async { let _ = tokio::signal::ctrl_c().await; })
                .await?;
        }
        [flag] if flag == "--version" || flag == "-V" => {
            println!("termokontur-server {}", env!("CARGO_PKG_VERSION"));
        }
        [flag] if flag == "--healthcheck" => {
            std::process::exit(live_server::healthcheck().await);
        }
        [flag] if flag == "--serve-live" => {
            let db = default_db_path();
            live_server::serve(&db).await?;
        }
        [flag, path] if flag == "--serve-live" => {
            live_server::serve(Path::new(path)).await?;
        }
        [flag] if flag == "--run-bot" => {
            max_bot::run(default_db_path()).await?;
        }
        [flag, path] if flag == "--run-bot" => {
            max_bot::run(std::path::PathBuf::from(path)).await?;
        }
        [flag, rev] if flag == "--fetch-firmware" => {
            let Some(rev_str) = rev.to_str() else {
                eprintln!("Revision is not valid UTF-8");
                std::process::exit(1);
            };
            if let Err(err) = offline_http::net_ops::fetch_firmware_cli(default_db_path(), rev_str).await {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
        [flag, rev, path] if flag == "--fetch-firmware" => {
            let Some(rev_str) = rev.to_str() else {
                eprintln!("Revision is not valid UTF-8");
                std::process::exit(1);
            };
            if let Err(err) = offline_http::net_ops::fetch_firmware_cli(std::path::PathBuf::from(path), rev_str).await {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
        [flag] if flag == "--pause-for-update" => {
            let db = default_db_path();
            if let Err(err) = write_gate::pause_for_update(&db) {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
        [flag, path] if flag == "--pause-for-update" => {
            if let Err(err) = write_gate::pause_for_update(Path::new(path)) {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
        [flag, target] if flag == "--create-update-backup" => {
            let db = default_db_path();
            if let Err(err) = offline_http::backups_http::create_update_backup(&db, Path::new(target)) {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
        [flag, target, path] if flag == "--create-update-backup" => {
            if let Err(err) = offline_http::backups_http::create_update_backup(Path::new(path), Path::new(target)) {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
        [flag, path] if flag == "--serve-offline" => {
            offline_http::serve(Path::new(path), None).await?;
        }
        [flag, source, target] if flag == "--serve-write-copy" => {
            offline_http::serve(Path::new(source), Some(Path::new(target))).await?;
        }
        [flag, source, target] if flag == "--write-reading-copy" => {
            offline_write::write_copy(Path::new(source), Path::new(target), offline_write::add_reading)?;
        }
        [flag, source, target] if flag == "--create-room-copy" => {
            offline_write::write_copy(Path::new(source), Path::new(target), offline_room_write::create)?;
        }
        [flag, source, target] if flag == "--patch-room-copy" => {
            offline_write::write_copy(Path::new(source), Path::new(target), offline_room_write::patch)?;
        }
        [flag, source, target] if flag == "--bulk-rooms-copy" => {
            offline_write::write_copy(Path::new(source), Path::new(target), offline_room_write::bulk)?;
        }
        [flag, source, target] if flag == "--mqtt-drain-copy" => {
            let source=Path::new(source).to_path_buf();
            let target=Path::new(target).to_path_buf();
            let result=tokio::task::spawn_blocking(move || sensor_mqtt::drain_copy(&source,&target).map_err(|_| "MQTT drain failed")).await??;
            println!("{result}");
        }
        [flag, source, target] if flag == "--mqtt-result-copy" => {
            offline_write::write_copy(Path::new(source),Path::new(target),sensor_mqtt::outbox_result)?;
        }
        [flag, path, id] if flag == "--mqtt-preview" => {
            let id=id.to_str().ok_or("device ID is not UTF-8")?;
            println!("{}",json!(sensor_mqtt::preview(Path::new(path),id)?));
        }
        [flag, path] if flag == "--check-auth" => {
            auth::check(Path::new(path))?;
        }
        [flag, path] if flag == "--check-db" => {
            let count = check_db(Path::new(path))?;
            println!("{}", json!({"ok": true, "rooms": count}));
        }
        [flag, path] if flag == "--list-rooms" => {
            println!("{}", json!(list_rooms(Path::new(path), false)?));
        }
        [flag, path, option] if flag == "--list-rooms" && option == "--include-inactive" => {
            println!("{}", json!(list_rooms(Path::new(path), true)?));
        }
        [flag, path, user] if flag == "--bound-rooms" => {
            let user = user.to_str().ok_or("user ID is not UTF-8")?;
            println!("{}", json!(bound_rooms(Path::new(path), user)?));
        }
        [flag, path, options @ ..] if flag == "--list-readings" => {
            let (room_id, limit) = reading_options(options)?;
            println!("{}", json!(list_readings(Path::new(path), room_id, limit)?));
        }
        [flag, path, id] if flag == "--reading-corrections" => {
            let id: i64 = id.to_str().ok_or("reading ID is not UTF-8")?.parse()?;
            println!("{}", json!(reading_corrections(Path::new(path), id)?));
        }
        _ => return Err("Usage: termokontur-prototype [--serve-offline OFFLINE_COPY | --serve-write-copy OFFLINE_COPY NEW_COPY | --write-reading-copy OFFLINE_COPY NEW_COPY | --create-room-copy OFFLINE_COPY NEW_COPY | --patch-room-copy OFFLINE_COPY NEW_COPY | --bulk-rooms-copy OFFLINE_COPY NEW_COPY | --mqtt-drain-copy OFFLINE_COPY NEW_COPY | --mqtt-result-copy OFFLINE_COPY NEW_COPY | --mqtt-preview OFFLINE_COPY DEVICE | --check-auth OFFLINE_COPY | --check-db OFFLINE_COPY | --list-rooms OFFLINE_COPY [--include-inactive] | --bound-rooms OFFLINE_COPY USER_ID | --list-readings OFFLINE_COPY [--room-id ID] [--limit N] | --reading-corrections OFFLINE_COPY ID]".into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::{to_bytes, Body}, http::{Request, StatusCode}};
    use tower::ServiceExt;

    #[tokio::test]
    async fn health_matches_python_contract() {
        let res = app().oneshot(Request::builder().uri("/health").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(res.headers()[header::X_FRAME_OPTIONS], "DENY");
        assert_eq!(res.headers()[header::REFERRER_POLICY], "no-referrer");
        assert!(res.headers().contains_key(header::CONTENT_SECURITY_POLICY));
        let body = to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), json!({"ok": true, "service": "termokontur"}));
    }

    #[tokio::test]
    async fn health_rejects_other_methods_like_python() {
        for method in ["POST", "PUT", "PATCH", "DELETE", "OPTIONS"] {
            let res = app().oneshot(Request::builder().method(method).uri("/health").body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
            assert_eq!(res.headers()[header::ALLOW], "GET");
            let body = to_bytes(res.into_body(), 1024).await.unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), json!({"detail": "Method Not Allowed"}));
        }
    }

    #[tokio::test]
    async fn unimplemented_routes_do_not_succeed() {
        let res = app().oneshot(Request::builder().uri("/api/rooms").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn filtered_readings_use_room_time_index() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE rooms(id INTEGER PRIMARY KEY, building TEXT, name TEXT, floor TEXT, min_temp REAL, max_temp REAL); CREATE TABLE readings(id INTEGER PRIMARY KEY, room_id INTEGER, value REAL, source TEXT, reporter TEXT, observed_at TEXT); CREATE INDEX readings_room_time ON readings(room_id, observed_at DESC); CREATE TABLE max_users(user_id TEXT PRIMARY KEY, first_name TEXT, last_name TEXT); CREATE TABLE max_reading_corrections(reading_id INTEGER);").unwrap();
        let sql = format!("EXPLAIN QUERY PLAN {}", reading_query(true));
        let mut stmt = conn.prepare(&sql).unwrap();
        let plan: Vec<String> = stmt.query_map(rusqlite::params![1_i64, 200_i64], |row| row.get(3)).unwrap().collect::<Result<_, _>>().unwrap();
        assert!(plan.iter().any(|line| line.contains("readings_room_time") && line.contains("room_id=?")), "{plan:?}");
    }

    #[test]
    fn sqlite_fixture_and_missing_file() {
        let dir = std::env::temp_dir().join(format!("termokontur-rust-test-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("test.sqlite3");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE rooms(id INTEGER PRIMARY KEY); INSERT INTO rooms VALUES (1),(2);").unwrap();
        }
        let before = std::fs::read(&path).unwrap();
        assert_eq!(check_db(&path).unwrap(), 2);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let missing = dir.join("missing.sqlite3");
        assert!(check_db(&missing).is_err());
        assert!(!missing.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
