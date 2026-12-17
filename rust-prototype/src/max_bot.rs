//! MAX bot runner (long polling, command interpreter, callback handler, outbox delivery).
use crate::{db_init, offline_http, write_gate};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    error::Error,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[path = "max_menu.rs"]
mod menu;

const API: &str = "https://platform-api2.max.ru";

const HELP_TEXT: &str = "🌡️ Термоконтур — показания температуры.\n\
/bind КОД — привязать кабинет (код выдаёт администратор)\n\
/rooms — мои кабинеты\n\
/today — статус замеров за сегодня\n\
/temp 21,5 — температура для одного кабинета\n\
/temp ID 21,5 — температура для выбранного кабинета\n\
/unbind ID — отключить кабинет\n\
/help — помощь";

fn utc_now_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    offline_http::updates_http::unix_to_iso(secs)
}

fn utc_offset_iso(offset_secs: i64) -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
        + offset_secs;
    offline_http::updates_http::unix_to_iso(secs)
}

fn get_setting(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM settings WHERE key=?", [key], |r| r.get(0))
        .ok()
        .filter(|s: &String| !s.is_empty())
}

fn get_state(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM app_state WHERE key=?", [key], |r| r.get(0))
        .ok()
        .filter(|s: &String| !s.is_empty())
}

fn set_state(conn: &Connection, key: &str, value: &str) {
    let _ = conn.execute(
        "INSERT INTO app_state(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value],
    );
}

fn heartbeat(conn: &Connection, mode: &str) {
    let val = format!("{}|{mode}", utc_now_iso());
    set_state(conn, "max_worker_heartbeat", &val);
}

fn remember_max_user(conn: &Connection, user: &Value) {
    let Some(uid) = user.get("user_id").and_then(|v| {
        v.as_i64()
            .map(|n| n.to_string())
            .or_else(|| v.as_str().map(str::to_owned))
    }) else {
        return;
    };
    let first = user.get("first_name").and_then(Value::as_str).unwrap_or("");
    let last = user.get("last_name").and_then(Value::as_str).unwrap_or("");
    let username = user.get("username").and_then(Value::as_str).unwrap_or("");
    let now = utc_now_iso();
    let _ = conn.execute(
        "INSERT INTO max_users(user_id, first_name, last_name, username, seen_at)
         VALUES(?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(user_id) DO UPDATE SET first_name=excluded.first_name, last_name=excluded.last_name, username=excluded.username, seen_at=excluded.seen_at",
        params![uid, first, last, username, now],
    );
}

fn bound_rooms(conn: &Connection, user_id: &str) -> Vec<(i64, String, String)> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT r.id, r.building, r.name FROM rooms r
         JOIN max_bindings b ON b.room_id=r.id
         WHERE b.user_id=? AND r.active=1
         ORDER BY r.building, r.name",
    ) else {
        return Vec::new();
    };
    stmt.query_map([user_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|r| r.ok())
        .collect()
}

fn parse_temp(raw: &str) -> Option<f64> {
    let normalized = raw.trim().replace(',', ".");
    let val: f64 = normalized.parse().ok()?;
    if (-40.0..=60.0).contains(&val) {
        Some((val * 10.0).round() / 10.0)
    } else {
        None
    }
}

fn sha256_hex(input: &str) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, input.as_bytes());
    let mut out = String::with_capacity(64);
    for b in d.as_ref() {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn bind_code(conn: &Connection, user_id: &str, code: &str, _event_id: &str) -> Option<(i64, String, String)> {
    let now = utc_now_iso();
    let digest = sha256_hex(code.trim());
    let row: (i64, String, String) = conn
        .query_row(
            "SELECT r.id, r.building, r.name FROM pairing_codes p
             JOIN rooms r ON r.id=p.room_id
             WHERE p.digest=?1 AND p.expires_at >= ?2 AND r.active=1",
            params![digest, now],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok()?;
    let _ = conn.execute("DELETE FROM pairing_codes WHERE digest=?1", params![digest]);
    let _ = conn.execute(
        "INSERT OR IGNORE INTO max_bindings(room_id, user_id) VALUES(?1, ?2)",
        params![row.0, user_id],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO max_binding_periods(user_id, room_id, starts_at) VALUES(?1, ?2, ?3)",
        params![user_id, row.0, now],
    );
    Some(row)
}

fn write_temp_reading(conn: &Connection, user_id: &str, room_id: i64, raw_temp: &str, event_id: &str) -> String {
    menu::write(conn, user_id, room_id, raw_temp, event_id, false)
        .unwrap_or_else(|_| "Не удалось сохранить показание.".into())
}

fn unbind(conn:&Connection,user:&str,room:i64) -> rusqlite::Result<usize> {
    conn.execute_batch("SAVEPOINT unbind_max_room")?;
    let result = (|| {
        let removed = conn.execute("DELETE FROM max_bindings WHERE user_id=? AND room_id=?", params![user,room])?;
        if removed>0 {
            conn.execute("UPDATE max_binding_periods SET ends_at=? WHERE user_id=? AND room_id=? AND ends_at IS NULL",
                params![utc_now_iso(),user,room])?;
            conn.execute("DELETE FROM max_user_sessions WHERE user_id=? AND room_id=?",params![user,room])?;
        }
        Ok(removed)
    })();
    if result.is_err() { conn.execute_batch("ROLLBACK TO unbind_max_room")?; }
    conn.execute_batch("RELEASE unbind_max_room")?;
    result
}

pub fn interpret(conn: &Connection, user_id: &str, command: &str, event_id: &str) -> String {
    let text = command.trim();
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts.is_empty() || matches!(parts[0].to_lowercase().as_str(), "/start" | "/help" | "помощь") {
        return HELP_TEXT.to_owned();
    }
    let action = parts[0].to_lowercase();
    let action = action.split('@').next().unwrap_or("");

    if action == "/bind" {
        if parts.len() != 2 {
            return "🔗 Запросите код у администратора и отправьте /bind КОД.".to_owned();
        }
        return match bind_code(conn, user_id, parts[1], event_id) {
            Some((room_id, building, name)) => {
                format!("✅ Кабинет привязан: {building} / {name} (ID {room_id}).")
            }
            None => "⚠️ Код недействителен или истёк. Запросите новый.".to_owned(),
        };
    }

    if action == "/rooms" {
        let items = bound_rooms(conn, user_id);
        if items.is_empty() {
            return "🔗 Нет привязанных кабинетов. Введите /bind КОД.".to_owned();
        }
        let mut lines = vec!["🏫 Ваши кабинеты:".to_owned()];
        for (id, building, name) in items {
            lines.push(format!("ID {id}: {building} / {name}"));
        }
        return lines.join("\n");
    }

    if action == "/today" {
        let items = bound_rooms(conn, user_id);
        if items.is_empty() {
            return "🔗 Нет привязанных кабинетов. Введите /bind КОД.".to_owned();
        }
        let tz = offline_http::local_time::local_zone(conn).unwrap_or_else(|_| "UTC".to_owned());
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let today = offline_http::local_time::local_day(&tz, now_secs).unwrap_or_else(|_| "1970-01-01".to_owned());
        let (start_epoch, end_epoch) = offline_http::local_time::day_bounds(&tz, now_secs).unwrap_or((0, now_secs));
        let start_iso = offline_http::updates_http::unix_to_iso(start_epoch);
        let end_iso = offline_http::updates_http::unix_to_iso(end_epoch);

        let mut lines = vec![format!("📅 Показания за {today}:")];
        for (id, building, name) in items {
            let latest: Option<f64> = conn
                .query_row(
                    "SELECT value FROM readings WHERE room_id=?1 AND observed_at >= ?2 AND observed_at < ?3 ORDER BY observed_at DESC, id DESC LIMIT 1",
                    params![id, start_iso, end_iso],
                    |r| r.get(0),
                )
                .ok();
            if let Some(temp) = latest {
                lines.push(format!("✅ {temp} °C — {building} / {name}"));
            } else {
                lines.push(format!("⏳ Нет показаний — {building} / {name}"));
            }
        }
        return lines.join("\n");
    }

    if action == "/unbind" {
        if parts.len() != 2 || !parts[1].bytes().all(|b| b.is_ascii_digit()) {
            return "⚠️ Формат: /unbind ID".to_owned();
        }
        let Ok(room_id) = parts[1].parse::<i64>() else {
            return "⚠️ Формат: /unbind ID".to_owned();
        };
        let Ok(removed) = unbind(conn,user_id,room_id) else {
            return "Не удалось отвязать кабинет. Повторите позже.".into();
        };
        return if removed > 0 {
            "✅ Кабинет отвязан.".to_owned()
        } else {
            "ℹ️ Этот кабинет не привязан.".to_owned()
        };
    }

    let is_bare_temp = parse_temp(text).is_some() && parts.len() == 1;
    if action == "/temp" || is_bare_temp {
        let values: &[&str] = if action == "/temp" { &parts[1..] } else { &parts[..] };
        let allowed = bound_rooms(conn, user_id);
        if allowed.is_empty() {
            return "🔗 Сначала привяжите кабинет: /bind КОД".to_owned();
        }
        if values.len() == 1 {
            if allowed.len() != 1 {
                return "🏫 Укажите кабинет: /temp ID 21,5".to_owned();
            }
            return write_temp_reading(conn, user_id, allowed[0].0, values[0], &format!("max:message:{event_id}"));
        }
        if values.len() == 2 && values[0].bytes().all(|b| b.is_ascii_digit()) {
            let Ok(target_id) = values[0].parse::<i64>() else {
                return "⚠️ Формат: /temp 21,5 или /temp ID 21,5".to_owned();
            };
            if !allowed.iter().any(|r| r.0 == target_id) {
                return "⛔ Этот кабинет не привязан к вашему аккаунту.".to_owned();
            }
            return write_temp_reading(conn, user_id, target_id, values[1], &format!("max:message:{event_id}"));
        }
        return "⚠️ Формат: /temp 21,5 или /temp ID 21,5".to_owned();
    }

    HELP_TEXT.to_owned()
}

pub(crate) fn process_update(conn: &Connection, update: &Value) -> Option<(String, String)> {
    let kind = update.get("update_type").and_then(Value::as_str)?;
    if kind == "bot_started" {
        let user = update.get("user")?;
        if user.get("is_bot").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let uid = user.get("user_id").and_then(|v| {
            v.as_i64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(str::to_owned))
        })?;
        remember_max_user(conn, user);
        return Some((uid, HELP_TEXT.to_owned()));
    }
    if kind == "message_callback" {
        let callback = update.get("callback")?;
        let user = callback.get("user")?;
        let chat_type = update
            .get("message")
            .and_then(|m| m.get("recipient"))
            .and_then(|r| r.get("chat_type"))
            .and_then(Value::as_str);
        if user.get("is_bot").and_then(Value::as_bool) == Some(true) || chat_type != Some("dialog") {
            return None;
        }
        let uid = user.get("user_id").and_then(|v| {
            v.as_i64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(str::to_owned))
        })?;
        remember_max_user(conn, user);
        let payload = callback.get("payload").and_then(Value::as_str).unwrap_or("");
        let cb_id = callback.get("callback_id").and_then(Value::as_str).unwrap_or("");
        let reply = menu::callback(conn, &uid, payload, cb_id).ok()?;
        return Some((uid, reply));
    }
    if kind == "message_created" {
        let message = update.get("message")?;
        let sender = message.get("sender")?;
        let chat_type = message
            .get("recipient")
            .and_then(|r| r.get("chat_type"))
            .and_then(Value::as_str);
        if sender.get("is_bot").and_then(Value::as_bool) == Some(true) || chat_type != Some("dialog") {
            return None;
        }
        let uid = sender.get("user_id").and_then(|v| {
            v.as_i64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(str::to_owned))
        })?;
        let body = message.get("body")?;
        let text = body.get("text").and_then(Value::as_str)?;
        let mid = body.get("mid").and_then(Value::as_str)?;
        remember_max_user(conn, sender);
        let reply = menu::message(conn, &uid, text, mid).ok()?;
        return Some((uid, reply));
    }
    None
}

async fn drain_outbox(client: &reqwest::Client, db_path: &Path, token: &str) {
    drain_outbox_with_api(client, API, db_path, token).await;
}

async fn drain_outbox_with_api(client: &reqwest::Client, api_base: &str, db_path: &Path, token: &str) {
    let pending: Vec<(String, String, String, i64)> = {
        let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
            return;
        };
        let now = utc_now_iso();
        let Ok(mut stmt) = conn.prepare(
            "SELECT event_id, user_id, text, attempts FROM max_outbox
             WHERE delivered_at IS NULL AND next_retry_at <= ?1
             AND NOT EXISTS (SELECT 1 FROM max_delivery_failures f WHERE f.event_id=max_outbox.event_id)
             ORDER BY next_retry_at, rowid LIMIT 20",
        ) else {
            return;
        };
        stmt.query_map([now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|r| r.ok())
            .collect()
    };

    for (event_id, user_id, text, attempts) in pending {
        if event_id.starts_with("reminder:") {
            let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else { continue };
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
            if !matches!(offline_http::scheduled_alerts::reminder_current(
                &conn, &event_id, &user_id, &text, now
            ), Ok(true)) { continue; }
        }
        let mut payload = json!({"text":text});
        if let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
            let is_menu = conn.query_row("SELECT delivery_mode='menu' FROM max_outbox_ui WHERE event_id=?",
                [&event_id], |r| r.get::<_,bool>(0)).unwrap_or(false);
            if is_menu {
                if let Ok(buttons) = menu::keyboard(&conn,&user_id) { payload["attachments"] = buttons; }
            }
        }
        let resp = client
            .post(format!("{api_base}/messages"))
            .header("Authorization", token)
            .query(&[("user_id", user_id.as_str())])
            .json(&payload)
            .send()
            .await;

        let Ok(_guard) = write_gate::activity(db_path) else {
            continue;
        };
        let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE) else {
            continue;
        };
        let _ = conn.busy_timeout(Duration::from_secs(15));
        let now = utc_now_iso();
        match resp {
            Ok(r) if r.status().is_success() => {
                let _ = conn.execute(
                    "UPDATE max_outbox SET delivered_at=?1 WHERE event_id=?2",
                    params![now, event_id],
                );
            }
            Ok(r) if r.status().is_client_error() && r.status() != reqwest::StatusCode::TOO_MANY_REQUESTS => {
                let status_code = i64::from(r.status().as_u16());
                let _ = conn.execute(
                    "UPDATE max_outbox SET attempts=attempts+1 WHERE event_id=?1 AND delivered_at IS NULL",
                    params![event_id],
                );
                let _ = conn.execute(
                    "INSERT OR IGNORE INTO max_delivery_failures(event_id, status_code, failed_at) VALUES(?1, ?2, ?3)",
                    params![event_id, status_code, now],
                );
            }
            _ => {
                let next_attempts = attempts + 1;
                let delay = (15_i64 << next_attempts.min(6)).min(1800);
                let delay = if event_id.starts_with("reminder:") { delay.max(300) } else { delay };
                let next_retry = utc_offset_iso(delay);
                let _ = conn.execute(
                    "UPDATE max_outbox SET attempts=?1, next_retry_at=?2 WHERE event_id=?3",
                    params![next_attempts, next_retry, event_id],
                );
            }
        }
    }
}

pub async fn run(db_path: PathBuf) -> Result<(), Box<dyn Error>> {
    {
        let _guard = write_gate::startup(&db_path)?;
        db_init::initialize(&db_path)?;
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(45))
        .connect_timeout(Duration::from_secs(12))
        .build()?;

    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let signal_task = tokio::spawn(async move {
        #[cfg(unix)]
        {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut sigterm) => {
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {}
                        _ = sigterm.recv() => {}
                    }
                }
                Err(_) => {
                    let _ = tokio::signal::ctrl_c().await;
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        let _ = stop_tx.send(true);
    });

    let mut backoff = Duration::from_secs(2);
    let mut seen_events: HashSet<String> = HashSet::new();

    loop {
        if *stop_rx.borrow() {
            break;
        }

        let (token, mode, marker) = {
            let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            let _ = conn.busy_timeout(Duration::from_secs(15));
            let token = get_setting(&conn, "max_token").unwrap_or_default();
            let mode = get_setting(&conn, "max_mode").unwrap_or_else(|| "polling".to_owned());
            let marker = get_state(&conn, "max_marker");
            heartbeat(&conn, &mode);
            (token, mode, marker)
        };

        if token.is_empty() {
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(10)) => {}
                _ = stop_rx.changed() => break,
            }
            continue;
        }

        tokio::select! {
            () = drain_outbox(&client, &db_path, &token) => {}
            _ = stop_rx.changed() => break,
        }

        if mode != "polling" {
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(2)) => {}
                _ = stop_rx.changed() => break,
            }
            continue;
        }

        let mut req = client
            .get(format!("{API}/updates"))
            .header("Authorization", &token)
            .query(&[("timeout", "30")]);
        if let Some(m) = marker.as_deref() {
            req = req.query(&[("marker", m)]);
        }

        let send_res = tokio::select! {
            res = req.send() => res,
            _ = stop_rx.changed() => break,
        };

        match send_res {
            Ok(resp) if resp.status().is_success() => {
                let body_res = tokio::select! {
                    res = resp.json::<Value>() => res,
                    _ = stop_rx.changed() => break,
                };
                if let Ok(body) = body_res {
                    let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
                    let _ = conn.busy_timeout(Duration::from_secs(15));
                    set_state(&conn, "max_poll_last_success_at", &utc_now_iso());
                    set_state(&conn, "max_poll_last_error", "");
                    if let Some(next_marker) = body.get("marker").and_then(|v| {
                        v.as_i64().map(|n| n.to_string()).or_else(|| v.as_str().map(str::to_owned))
                    }) {
                        set_state(&conn, "max_marker", &next_marker);
                    }
                    let updates = body.get("updates").and_then(Value::as_array).cloned().unwrap_or_default();
                    drop(conn);

                    for upd in updates {
                        if *stop_rx.borrow() {
                            break;
                        }
                        let key = upd.to_string();
                        if !seen_events.insert(key) {
                            continue;
                        }
                        if seen_events.len() > 2000 {
                            seen_events.clear();
                        }
                        let reply = {
                            let Ok(_guard) = write_gate::activity(&db_path) else {
                                continue;
                            };
                            let Ok(conn) = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE) else {
                                continue;
                            };
                            let _ = conn.busy_timeout(Duration::from_secs(15));
                            process_update(&conn, &upd).map(|(user, text)| {
                                let mut payload = json!({"text":text});
                                if let Ok(buttons) = menu::keyboard(&conn,&user) { payload["attachments"] = buttons; }
                                (user,payload)
                            })
                        };
                        if let Some((uid, payload)) = reply {
                            let _ = client
                                .post(format!("{API}/messages"))
                                .header("Authorization", &token)
                                .query(&[("user_id", uid.as_str())])
                                .json(&payload)
                                .send()
                                .await;
                        }
                    }
                    backoff = Duration::from_secs(2);
                }
            }
            Ok(resp) => {
                let code = match resp.status().as_u16() {
                    401 | 403 => "authorization",
                    429 => "rate_limit",
                    _ => "api_error",
                };
                if let Ok(conn) = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE) {
                    let _ = conn.busy_timeout(Duration::from_secs(15));
                    set_state(&conn, "max_poll_last_error", code);
                }
                tokio::select! {
                    () = tokio::time::sleep(backoff) => {}
                    _ = stop_rx.changed() => break,
                }
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
            Err(_) => {
                if let Ok(conn) = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE) {
                    let _ = conn.busy_timeout(Duration::from_secs(15));
                    set_state(&conn, "max_poll_last_error", "connection");
                }
                tokio::select! {
                    () = tokio::time::sleep(backoff) => {}
                    _ = stop_rx.changed() => break,
                }
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
        }
    }

    signal_task.abort();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn interpret_commands_and_temp_write() {
        let dir = std::env::temp_dir().join(format!("tk_bot_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("termokontur.sqlite3");
        db_init::initialize(&db).unwrap();

        let conn = Connection::open(&db).unwrap();
        assert_eq!(interpret(&conn, "42", "/help", "e1"), HELP_TEXT);
        assert!(interpret(&conn, "42", "/rooms", "e2").contains("Нет привязанных кабинетов"));

        conn.execute("INSERT INTO rooms(building, name, created_at) VALUES('Корпус А', '101', '2026-01-01T00:00:00+00:00')", [])
            .unwrap();
        let room_id: i64 = conn.query_row("SELECT id FROM rooms LIMIT 1", [], |r| r.get(0)).unwrap();
        conn.execute(
            "INSERT INTO max_bindings(room_id, user_id) VALUES(?1, '42')",
            [room_id],
        )
        .unwrap();

        assert!(parse_temp("-40").is_some() && parse_temp("-40.1").is_none());
        conn.execute("INSERT INTO max_binding_periods(user_id,room_id,starts_at) VALUES('42',?,?)",params![room_id,utc_now_iso()]).unwrap();
        assert!(interpret(&conn, "42", "/rooms", "e3").contains("Корпус А / 101"));
        assert!(interpret(&conn, "42", "/temp 21,5", "e4").contains("21.5 °C"));
        assert!(interpret(&conn, "42", "/today", "e5").contains("21.5 °C"));
        assert!(interpret(&conn, "42", &format!("/unbind {room_id}"), "e6").contains("отвязан"));
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM max_binding_periods WHERE ends_at IS NULL",[],|r|r.get::<_,i64>(0)).unwrap(),0);
        assert!(interpret(&conn, "42", "/rooms", "e7").contains("Нет привязанных кабинетов"));

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn drain_outbox_records_4xx_permanent_failure_and_skips_retry() {
        use axum::{http::StatusCode, routing::post, Router};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let dir = std::env::temp_dir().join(format!(
            "tk_bot_outbox_4xx_{}_{}",
            std::process::id(),
            crate::auth::random_hex(4).unwrap()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("termokontur.sqlite3");
        db_init::initialize(&db).unwrap();

        let now = "2026-01-01T00:00:00+00:00";
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "INSERT INTO max_inbox(event_id, state, updated_at, bot_scope)
                 VALUES('evt-403', 'complete', ?1, 'bot1'),
                        ('evt-429', 'complete', ?1, 'bot1')",
                params![now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO max_outbox(event_id, user_id, text, attempts, next_retry_at)
                 VALUES('evt-403', 'user-forbidden', 'hello', 0, ?1),
                        ('evt-429', 'user-ratelimit', 'hello', 0, ?1)",
                params![now],
            )
            .unwrap();
        }

        let hits_403 = Arc::new(AtomicUsize::new(0));
        let hits_429 = Arc::new(AtomicUsize::new(0));
        let h403 = hits_403.clone();
        let h429 = hits_429.clone();

        let app = Router::new().route(
            "/messages",
            post(move |axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| {
                let h403 = h403.clone();
                let h429 = h429.clone();
                async move {
                    if q.get("user_id").map(String::as_str) == Some("user-forbidden") {
                        h403.fetch_add(1, Ordering::SeqCst);
                        StatusCode::FORBIDDEN
                    } else {
                        h429.fetch_add(1, Ordering::SeqCst);
                        StatusCode::TOO_MANY_REQUESTS
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();
        let api_base = format!("http://{addr}");

        drain_outbox_with_api(&client, &api_base, &db, "test-token").await;
        assert_eq!(hits_403.load(Ordering::SeqCst), 1);
        assert_eq!(hits_429.load(Ordering::SeqCst), 1);

        {
            let conn = Connection::open(&db).unwrap();
            let (status_code, failed_at): (i64, String) = conn
                .query_row(
                    "SELECT status_code, failed_at FROM max_delivery_failures WHERE event_id='evt-403'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(status_code, 403);
            assert!(!failed_at.is_empty());

            let (attempts_403, delivered_403): (i64, Option<String>) = conn
                .query_row(
                    "SELECT attempts, delivered_at FROM max_outbox WHERE event_id='evt-403'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(attempts_403, 1);
            assert!(delivered_403.is_none());

            // 429 must NOT be marked as permanent failure
            let count_429: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM max_delivery_failures WHERE event_id='evt-429'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count_429, 0);
            let attempts_429: i64 = conn
                .query_row(
                    "SELECT attempts FROM max_outbox WHERE event_id='evt-429'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(attempts_429, 1);
        }

        // Second drain must NOT re-select evt-403
        drain_outbox_with_api(&client, &api_base, &db, "test-token").await;
        assert_eq!(hits_403.load(Ordering::SeqCst), 1);

        srv.abort();
        let _ = fs::remove_dir_all(&dir);
    }
}
