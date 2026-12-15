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
    if (-50.0..=60.0).contains(&val) {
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
    let Some(temp_c) = parse_temp(raw_temp) else {
        return "⚠️ Укажите температуру числом от -50 до 60 (например: 21,5).".to_owned();
    };
    let now = utc_now_iso();
    let reporter = format!("MAX:{user_id}");
    let res = conn.execute(
        "INSERT INTO readings(room_id, value, observed_at, source, reporter, external_id)
         VALUES(?1, ?2, ?3, 'max', ?4, ?5)",
        params![room_id, temp_c, now, reporter, event_id],
    );
    match res {
        Ok(_) => format!("✅ Записано: {temp_c:.1} °C"),
        Err(_) => "⚠️ Не удалось сохранить показание.".to_owned(),
    }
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
        let removed = conn
            .execute(
                "DELETE FROM max_bindings WHERE user_id=?1 AND room_id=?2",
                params![user_id, room_id],
            )
            .unwrap_or(0);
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

fn process_update(conn: &Connection, update: &Value) -> Option<(String, String)> {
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
        // Preserve existing callback payload contracts
        let reply = interpret(conn, &uid, payload, cb_id);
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
        let reply = interpret(conn, &uid, text, mid);
        return Some((uid, reply));
    }
    None
}

async fn drain_outbox(client: &reqwest::Client, db_path: &Path, token: &str) {
    let pending: Vec<(String, String, String, i64)> = {
        let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
            return;
        };
        let now = utc_now_iso();
        let Ok(mut stmt) = conn.prepare(
            "SELECT event_id, user_id, text, attempts FROM max_outbox
             WHERE delivered_at IS NULL AND next_retry_at <= ?1
             AND NOT EXISTS (SELECT 1 FROM max_delivery_failures f WHERE f.event_id=max_outbox.event_id)
             ORDER BY created_at LIMIT 20",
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
        let resp = client
            .post(format!("{API}/messages"))
            .header("Authorization", token)
            .query(&[("user_id", user_id.as_str())])
            .json(&json!({"text": text}))
            .send()
            .await;

        let Ok(_guard) = write_gate::activity(db_path) else {
            continue;
        };
        let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE) else {
            continue;
        };
        let now = utc_now_iso();
        match resp {
            Ok(r) if r.status().is_success() => {
                let _ = conn.execute(
                    "UPDATE max_outbox SET delivered_at=?1 WHERE event_id=?2",
                    params![now, event_id],
                );
            }
            Ok(r) if r.status().is_client_error() && r.status() != reqwest::StatusCode::TOO_MANY_REQUESTS => {
                let reason = format!("HTTP {}", r.status().as_u16());
                let _ = conn.execute(
                    "INSERT OR IGNORE INTO max_delivery_failures(event_id, failed_at, error) VALUES(?1, ?2, ?3)",
                    params![event_id, now, reason],
                );
            }
            _ => {
                let next_attempts = attempts + 1;
                let delay = (15_i64 << next_attempts.min(6)).min(1800);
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

    let mut backoff = Duration::from_secs(2);
    let mut seen_events: HashSet<String> = HashSet::new();

    loop {
        let (token, mode, marker) = {
            let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            let token = get_setting(&conn, "max_token").unwrap_or_default();
            let mode = get_setting(&conn, "max_mode").unwrap_or_else(|| "polling".to_owned());
            let marker = get_state(&conn, "max_marker");
            heartbeat(&conn, &mode);
            (token, mode, marker)
        };

        if token.is_empty() {
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        }

        drain_outbox(&client, &db_path, &token).await;

        if mode != "polling" {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }

        let mut req = client
            .get(format!("{API}/updates"))
            .header("Authorization", &token)
            .query(&[("timeout", "30")]);
        if let Some(m) = marker.as_deref() {
            req = req.query(&[("marker", m)]);
        }

        match req.send().await {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(body) = resp.json::<Value>().await {
                    let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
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
                            process_update(&conn, &upd)
                        };
                        if let Some((uid, text)) = reply {
                            let _ = client
                                .post(format!("{API}/messages"))
                                .header("Authorization", &token)
                                .query(&[("user_id", uid.as_str())])
                                .json(&json!({"text": text}))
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
                    set_state(&conn, "max_poll_last_error", code);
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
            Err(_) => {
                if let Ok(conn) = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE) {
                    set_state(&conn, "max_poll_last_error", "connection");
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
        }
    }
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

        assert!(interpret(&conn, "42", "/rooms", "e3").contains("Корпус А / 101"));
        assert!(interpret(&conn, "42", "/temp 21,5", "e4").contains("21.5 °C"));
        assert!(interpret(&conn, "42", "/today", "e5").contains("21.5 °C"));
        assert!(interpret(&conn, "42", &format!("/unbind {room_id}"), "e6").contains("отвязан"));
        assert!(interpret(&conn, "42", "/rooms", "e7").contains("Нет привязанных кабинетов"));

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }
}
