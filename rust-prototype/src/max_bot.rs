//! MAX bot runner (long polling, webhook worker, command interpreter, interactive UI outbox delivery).
use crate::{db_init, max_ui, offline_http, write_gate};
use reqwest::StatusCode;
use rusqlite::{params, Connection, OpenFlags, TransactionBehavior};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    error::Error,
    path::{Path, PathBuf},
    time::{Duration, Instant},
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

fn heartbeat(conn: &Connection, mode: &str) {
    let val = format!("{}|{mode}", max_ui::utc_now_iso());
    let _ = max_ui::set_state(conn, "max_worker_heartbeat", &val);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EnqueueOutcome {
    Enqueued,
    Duplicate,
    ProcessingPending,
    ConnectionChanged,
}

enum DeliveryError {
    Changed,
    HttpStatus(u16),
    Transient,
}

pub fn interpret(conn: &Connection, user_id: &str, command: &str, event_id: &str) -> String {
    let text = command.trim();
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts.is_empty()
        || matches!(
            parts[0].to_lowercase().as_str(),
            "/start" | "/help" | "помощь"
        )
    {
        return HELP_TEXT.to_owned();
    }
    let lower_first = parts[0].to_lowercase();
    let action = lower_first.split('@').next().unwrap_or("");

    if action == "/bind" {
        if parts.len() != 2 {
            return "🔗 Запросите код у администратора и отправьте /bind КОД.".to_owned();
        }
        return match max_ui::bind_code(conn, user_id, parts[1], Some(event_id)) {
            Some((room_id, building, name)) => {
                format!("✅ Кабинет привязан: {building} / {name} (ID {room_id}).")
            }
            None => "⚠️ Код недействителен или истёк. Запросите новый.".to_owned(),
        };
    }

    if action == "/rooms" {
        let items = max_ui::bound_rooms(conn, user_id);
        if items.is_empty() {
            return "🔗 Нет привязанных кабинетов. Введите /bind КОД.".to_owned();
        }
        let mut lines = vec!["🏫 Ваши кабинеты:".to_owned()];
        for room in items {
            lines.push(format!("ID {}: {} / {}", room.id, room.building, room.name));
        }
        return lines.join("\n");
    }

    if action == "/today" {
        let items = max_ui::bound_rooms(conn, user_id);
        if items.is_empty() {
            return "🔗 Нет привязанных кабинетов. Введите /bind КОД.".to_owned();
        }
        let selected_ids: HashSet<i64> = items.iter().map(|r| r.id).collect();
        let Ok(snapshot) = offline_http::daily::summary(conn, max_ui::utc_now_secs(), "") else {
            return "⚠️ Не удалось получить сводку за сегодня.".to_owned();
        };
        let local_date = snapshot["local_date"].as_str().unwrap_or("");
        let mut lines = vec![format!("📅 Показания за {local_date}:")];
        if let Some(rooms) = snapshot["rooms"].as_array() {
            for room in rooms {
                let Some(rid) = room["id"].as_i64() else {
                    continue;
                };
                if !selected_ids.contains(&rid) {
                    continue;
                }
                let name = format!(
                    "{} / {}",
                    room["building"].as_str().unwrap_or(""),
                    room["name"].as_str().unwrap_or("")
                );
                if let Some(temp) = room["measured_temp"].as_f64() {
                    lines.push(format!("✅ {} °C — {name}", max_ui::fmt_g(temp)));
                } else if room["daily_status"].as_str() == Some("awaiting") {
                    lines.push(format!("📶 Ожидаем выгрузку датчика — {name}"));
                } else if room["expected"].as_bool() == Some(true) {
                    lines.push(format!("⏳ Нет показаний — {name}"));
                } else {
                    lines.push(format!("📅 По графику свободно — {name}"));
                }
            }
        }
        return if lines.len() > 1 {
            lines.join("\n")
        } else {
            "ℹ️ Все привязанные кабинеты отключены.".to_owned()
        };
    }

    if action == "/unbind" {
        if parts.len() != 2 || !parts[1].bytes().all(|b| b.is_ascii_digit()) {
            return "⚠️ Формат: /unbind ID".to_owned();
        }
        let Ok(room_id) = parts[1].parse::<i64>() else {
            return "⚠️ Формат: /unbind ID".to_owned();
        };
        return if max_ui::unbind_room(conn, user_id, room_id) {
            "✅ Кабинет отвязан.".to_owned()
        } else {
            "ℹ️ Этот кабинет не привязан.".to_owned()
        };
    }

    let is_bare_temp = max_ui::is_bare_temp_number(text) && parts.len() == 1;
    if action == "/temp" || is_bare_temp {
        let values: &[&str] = if action == "/temp" {
            &parts[1..]
        } else {
            &parts[..]
        };
        let allowed = max_ui::bound_rooms(conn, user_id);
        if allowed.is_empty() {
            return "🔗 Сначала привяжите кабинет: /bind КОД".to_owned();
        }
        let (room_id, raw) = if values.len() == 1 {
            if allowed.len() != 1 {
                return "🏫 Укажите кабинет: /temp ID 21,5".to_owned();
            }
            (allowed[0].id, values[0])
        } else if values.len() == 2 && values[0].bytes().all(|b| b.is_ascii_digit()) {
            let Ok(target_id) = values[0].parse::<i64>() else {
                return "⚠️ Формат: /temp 21,5 или /temp ID 21,5".to_owned();
            };
            if !allowed.iter().any(|r| r.id == target_id) {
                return "⛔ Этот кабинет не привязан к вашему аккаунту.".to_owned();
            }
            (target_id, values[1])
        } else {
            return "⚠️ Формат: /temp 21,5 или /temp ID 21,5".to_owned();
        };
        return max_ui::write_temperature(
            conn,
            user_id,
            room_id,
            "s",
            raw,
            &format!("max:message:{event_id}"),
        );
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
        let uid = max_ui::json_id_str(user.get("user_id"))?;
        max_ui::remember_max_user(conn, user);
        let payload = update.get("payload").and_then(Value::as_str).unwrap_or("");
        let ts = max_ui::json_id_str(update.get("timestamp")).unwrap_or_default();
        return Some((
            uid.clone(),
            max_ui::handle_start(conn, &uid, payload, &format!("start:{ts}")),
        ));
    }
    if kind == "message_callback" {
        let callback = update.get("callback")?;
        let user = callback.get("user")?;
        let chat_type = update
            .pointer("/message/recipient/chat_type")
            .and_then(Value::as_str);
        if user.get("is_bot").and_then(Value::as_bool) == Some(true) || chat_type != Some("dialog") {
            return None;
        }
        let uid = max_ui::json_id_str(user.get("user_id"))?;
        let cb_id = max_ui::json_id_str(callback.get("callback_id"))?;
        max_ui::remember_max_user(conn, user);
        let payload = callback
            .get("payload")
            .and_then(Value::as_str)
            .unwrap_or("");
        let reply =
            max_ui::handle_callback(conn, &uid, payload, &cb_id, |c, u, eid| {
                interpret(c, u, "/today", eid)
            });
        return Some((uid, reply));
    }
    if kind != "message_created" {
        return None;
    }
    let message = update.get("message")?;
    let sender = message.get("sender")?;
    let chat_type = message
        .pointer("/recipient/chat_type")
        .and_then(Value::as_str);
    if sender.get("is_bot").and_then(Value::as_bool) == Some(true) || chat_type != Some("dialog") {
        return None;
    }
    let uid = max_ui::json_id_str(sender.get("user_id"))?;
    let body = message.get("body")?;
    let text = body.get("text").and_then(Value::as_str)?;
    let mid = max_ui::json_id_str(body.get("mid"))?;
    max_ui::remember_max_user(conn, sender);

    let stripped = text.trim();
    let mut split = stripped.splitn(2, char::is_whitespace);
    let first = split.next().unwrap_or("");
    if first == "/start" {
        let payload = split.next().unwrap_or("").trim();
        return Some((
            uid.clone(),
            max_ui::handle_start(conn, &uid, payload, &mid),
        ));
    }
    if let Some(interactive) = max_ui::handle_message(conn, &uid, text, &mid) {
        return Some((uid, interactive));
    }
    let result = interpret(conn, &uid, text, &mid);
    let lower = stripped.to_lowercase();
    if lower.starts_with("/bind ") || lower.starts_with("/unbind ") {
        max_ui::set_session(conn, &uid, "", None, 0);
    }
    Some((uid, result))
}

pub(crate) fn event_key(update: &Value) -> Option<String> {
    let kind = update.get("update_type").and_then(Value::as_str)?;
    match kind {
        "message_created" => {
            let mid = max_ui::json_id_str(update.pointer("/message/body/mid"))?;
            Some(format!("message:{mid}"))
        }
        "message_callback" => {
            let cb_id = max_ui::json_id_str(update.pointer("/callback/callback_id"))?;
            Some(format!("callback:{cb_id}"))
        }
        "bot_started" => {
            let uid = max_ui::json_id_str(update.pointer("/user/user_id"))?;
            let ts = max_ui::json_id_str(update.get("timestamp"))?;
            Some(format!("start:{uid}:{ts}"))
        }
        _ => None,
    }
}

fn dialog_chat_id(update: &Value) -> Option<String> {
    let recipient = update.pointer("/message/recipient")?;
    if recipient.get("chat_type").and_then(Value::as_str) != Some("dialog") {
        return None;
    }
    let raw = recipient.get("chat_id")?;
    if let Some(n) = raw.as_i64() {
        return Some(n.to_string());
    }
    let s = raw.as_str()?.trim();
    let digits = s.strip_prefix('-').unwrap_or(s);
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        Some(s.to_owned())
    } else {
        None
    }
}

pub(crate) fn enqueue_update(
    conn: &mut Connection,
    update: &Value,
    expected: Option<&max_ui::ActiveConnection>,
) -> Result<EnqueueOutcome, Box<dyn Error + Send + Sync>> {
    let Some(raw_key) = event_key(update) else {
        return Ok(EnqueueOutcome::Duplicate);
    };
    let legacy_key = max_ui::sha256_hex(raw_key.as_bytes());
    let now = max_ui::utc_now_iso();
    let stale = max_ui::utc_offset_iso(-300);

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let active = match expected {
        Some(exp) => match max_ui::require_current(&tx, exp) {
            Ok(a) => a,
            Err(max_ui::ConnectionError::Changed) => return Ok(EnqueueOutcome::ConnectionChanged),
            Err(err) => return Err(Box::new(err)),
        },
        None => max_ui::current_connection(&tx)?,
    };
    let scope = active.scope();
    let has_legacy: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM max_inbox WHERE event_id=?1 AND bot_scope=?2)",
            params![legacy_key, scope],
            |r| r.get(0),
        )
        .unwrap_or(false);
    let event_id = if !scope.is_empty() && !has_legacy {
        max_ui::sha256_hex(format!("{scope}:{raw_key}").as_bytes())
    } else {
        legacy_key
    };

    let claimed = tx.execute(
        "INSERT INTO max_inbox(event_id, state, updated_at, bot_scope)
         VALUES (?1, 'processing', ?2, ?3)
         ON CONFLICT(event_id) DO UPDATE SET updated_at=excluded.updated_at
         WHERE state='processing' AND max_inbox.updated_at < ?4",
        params![event_id, now, scope, stale],
    )?;

    if claimed == 0 {
        let state: Option<String> = tx
            .query_row(
                "SELECT state FROM max_inbox WHERE event_id=?1",
                params![event_id],
                |r| r.get(0),
            )
            .ok();
        if state.as_deref() == Some("processing") {
            return Ok(EnqueueOutcome::ProcessingPending);
        }
        return Ok(EnqueueOutcome::Duplicate);
    }

    if let Some((uid, reply)) = process_update(&tx, update) {
        let trimmed: String = reply.chars().take(4000).collect();
        tx.execute(
            "INSERT OR IGNORE INTO max_outbox(event_id, user_id, text, next_retry_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![event_id, uid, trimmed, now],
        )?;
        let is_callback = update.get("update_type").and_then(Value::as_str) == Some("message_callback");
        let callback_id = if is_callback {
            max_ui::json_id_str(update.pointer("/callback/callback_id"))
        } else {
            None
        };
        let origin_mid = if is_callback {
            max_ui::json_id_str(update.pointer("/message/body/mid"))
        } else {
            None
        };
        let chat_id = dialog_chat_id(update);
        let buttons_json = serde_json::to_string(&max_ui::keyboard(&tx, &uid))?;
        tx.execute(
            "INSERT OR IGNORE INTO max_outbox_ui(
                event_id, buttons_json, callback_id, origin_mid, chat_id
             ) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![event_id, buttons_json, callback_id, origin_mid, chat_id],
        )?;
    }

    tx.execute(
        "UPDATE max_inbox SET state='complete', updated_at=?1 WHERE event_id=?2",
        params![max_ui::utc_now_iso(), event_id],
    )?;
    tx.commit()?;
    Ok(EnqueueOutcome::Enqueued)
}

struct PendingOutboxItem {
    event_id: String,
    user_id: String,
    text: String,
    attempts: i64,
    buttons_json: Option<String>,
    callback_id: Option<String>,
    origin_mid: Option<String>,
    chat_id: Option<String>,
    delivery_mode: String,
    notify: i64,
}

fn load_pending_outbox(
    db_path: &Path,
    expected: &max_ui::ActiveConnection,
) -> Result<Vec<PendingOutboxItem>, DeliveryError> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| DeliveryError::Transient)?;
    let _ = conn.busy_timeout(Duration::from_secs(15));
    let active = max_ui::require_current(&conn, expected).map_err(|err| match err {
        max_ui::ConnectionError::Changed => DeliveryError::Changed,
        _ => DeliveryError::Transient,
    })?;
    let now = max_ui::utc_now_iso();
    let mut stmt = conn
        .prepare(
            "SELECT o.event_id, o.user_id, o.text, o.attempts,
                    u.buttons_json, u.callback_id, u.origin_mid, u.chat_id,
                    COALESCE(u.delivery_mode, 'menu') AS delivery_mode,
                    COALESCE(u.notify, 1) AS notify
             FROM max_outbox o
             JOIN max_inbox i ON i.event_id=o.event_id
             LEFT JOIN max_outbox_ui u ON u.event_id=o.event_id
             WHERE i.bot_scope=?1 AND o.delivered_at IS NULL AND o.next_retry_at<=?2
               AND NOT EXISTS (SELECT 1 FROM max_delivery_failures f WHERE f.event_id=o.event_id)
               AND (COALESCE(u.delivery_mode,'menu') <> 'menu' OR NOT EXISTS (
                   SELECT 1 FROM max_outbox earlier
                   JOIN max_inbox ei ON ei.event_id=earlier.event_id
                   LEFT JOIN max_outbox_ui eu ON eu.event_id=earlier.event_id
                   WHERE ei.bot_scope=i.bot_scope AND earlier.user_id=o.user_id AND earlier.rowid<o.rowid
                     AND earlier.delivered_at IS NULL AND earlier.next_retry_at>?3
                     AND COALESCE(eu.delivery_mode,'menu')='menu'
                     AND NOT EXISTS (SELECT 1 FROM max_delivery_failures f WHERE f.event_id=earlier.event_id)
               ))
             ORDER BY o.rowid LIMIT 20",
        )
        .map_err(|_| DeliveryError::Transient)?;
    let items = stmt
        .query_map(params![active.scope(), now, now], |r| {
            Ok(PendingOutboxItem {
                event_id: r.get(0)?,
                user_id: r.get(1)?,
                text: r.get(2)?,
                attempts: r.get(3)?,
                buttons_json: r.get(4)?,
                callback_id: r.get(5)?,
                origin_mid: r.get(6)?,
                chat_id: r.get(7)?,
                delivery_mode: r.get(8)?,
                notify: r.get(9)?,
            })
        })
        .map_err(|_| DeliveryError::Transient)?
        .filter_map(|r| r.ok())
        .collect();
    Ok(items)
}

fn verify_current_ro(
    db_path: &Path,
    expected: &max_ui::ActiveConnection,
) -> Result<(), DeliveryError> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| DeliveryError::Transient)?;
    let _ = conn.busy_timeout(Duration::from_secs(15));
    max_ui::require_current(&conn, expected).map_err(|err| match err {
        max_ui::ConnectionError::Changed => DeliveryError::Changed,
        _ => DeliveryError::Transient,
    })?;
    Ok(())
}

fn menu_message_id(db_path: &Path, uid: &str, expected: &max_ui::ActiveConnection) -> Result<Option<String>, DeliveryError> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| DeliveryError::Transient)?;
    let _ = conn.busy_timeout(Duration::from_secs(15));
    max_ui::require_current(&conn, expected).map_err(|err| match err {
        max_ui::ConnectionError::Changed => DeliveryError::Changed,
        _ => DeliveryError::Transient,
    })?;
    Ok(conn
        .query_row(
            "SELECT message_id FROM max_menu_messages WHERE user_id=?1",
            [uid],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .filter(|s| !s.is_empty()))
}

fn set_menu_message_id(
    db_path: &Path,
    uid: &str,
    mid: &str,
    expected: &max_ui::ActiveConnection,
) {
    if mid.is_empty() {
        return;
    }
    let Ok(_guard) = write_gate::activity(db_path) else {
        return;
    };
    let Ok(mut conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE) else {
        return;
    };
    let _ = conn.busy_timeout(Duration::from_secs(15));
    let Ok(tx) = conn.transaction_with_behavior(TransactionBehavior::Immediate) else {
        return;
    };
    if max_ui::require_current(&tx, expected).is_err() {
        return;
    }
    let _ = tx.execute(
        "INSERT INTO max_menu_messages(user_id, message_id) VALUES (?1, ?2)
         ON CONFLICT(user_id) DO UPDATE SET message_id=excluded.message_id",
        params![uid, mid],
    );
    let _ = tx.commit();
}

async fn send_typing(client: &reqwest::Client, api_base: &str, token: &str, chat_id: &str) {
    let _ = client
        .post(format!("{api_base}/chats/{chat_id}/actions"))
        .header("Authorization", token)
        .timeout(Duration::from_secs(2))
        .json(&json!({"action": "typing_on"}))
        .send()
        .await;
}

async fn edit_or_post(
    client: &reqwest::Client,
    api_base: &str,
    db_path: &Path,
    expected: &max_ui::ActiveConnection,
    uid: &str,
    message: &Value,
) -> Result<(), DeliveryError> {
    if let Some(mid) = menu_message_id(db_path, uid, expected)? {
        let mut put_body = message.clone();
        if let Some(obj) = put_body.as_object_mut() {
            obj.insert("notify".to_owned(), json!(false));
        }
        let resp = client
            .put(format!("{api_base}/messages"))
            .header("Authorization", &expected.token)
            .query(&[("message_id", mid.as_str())])
            .json(&put_body)
            .send()
            .await
            .map_err(|_| DeliveryError::Transient)?;
        let code = resp.status().as_u16();
        if resp.status().is_success() {
            return Ok(());
        }
        if !matches!(code, 400 | 404 | 410) {
            return Err(DeliveryError::HttpStatus(code));
        }
    }

    let resp = client
        .post(format!("{api_base}/messages"))
        .header("Authorization", &expected.token)
        .query(&[("user_id", uid)])
        .json(message)
        .send()
        .await
        .map_err(|_| DeliveryError::Transient)?;
    let code = resp.status().as_u16();
    if !resp.status().is_success() {
        return Err(DeliveryError::HttpStatus(code));
    }
    if let Ok(payload) = resp.json::<Value>().await {
        if let Some(new_mid) = max_ui::json_id_str(payload.pointer("/message/body/mid")) {
            set_menu_message_id(db_path, uid, &new_mid, expected);
        }
    }
    Ok(())
}

fn mark_sent(db_path: &Path, event_id: &str) {
    let Ok(_guard) = write_gate::activity(db_path) else {
        return;
    };
    let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE) else {
        return;
    };
    let _ = conn.busy_timeout(Duration::from_secs(15));
    let stamp = max_ui::utc_now_iso();
    let _ = conn.execute(
        "UPDATE max_outbox SET delivered_at=?1 WHERE event_id=?2",
        params![stamp, event_id],
    );
    let _ = conn.execute(
        "UPDATE notification_recipients SET delivered_at=?1 WHERE event_id=?2",
        params![stamp, event_id],
    );
}

fn mark_failed(db_path: &Path, event_id: &str, attempts: i64) {
    let Ok(_guard) = write_gate::activity(db_path) else {
        return;
    };
    let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE) else {
        return;
    };
    let _ = conn.busy_timeout(Duration::from_secs(15));
    let shift = u32::try_from(attempts.clamp(0, 8)).unwrap_or(0);
    let delay = (5_i64 << shift).min(900);
    let next_retry = max_ui::utc_offset_iso(delay);
    let _ = conn.execute(
        "UPDATE max_outbox SET attempts=attempts+1, next_retry_at=?1 WHERE event_id=?2 AND delivered_at IS NULL",
        params![next_retry, event_id],
    );
}

fn mark_permanent_failure(db_path: &Path, event_id: &str, status_code: u16) {
    let Ok(_guard) = write_gate::activity(db_path) else {
        return;
    };
    let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE) else {
        return;
    };
    let _ = conn.busy_timeout(Duration::from_secs(15));
    let now = max_ui::utc_now_iso();
    let _ = conn.execute(
        "UPDATE max_outbox SET attempts=attempts+1 WHERE event_id=?1 AND delivered_at IS NULL",
        params![event_id],
    );
    let _ = conn.execute(
        "INSERT OR IGNORE INTO max_delivery_failures(event_id, status_code, failed_at) VALUES(?1, ?2, ?3)",
        params![event_id, i64::from(status_code), now],
    );
}

pub(crate) async fn drain_outbox_with_api(
    client: &reqwest::Client,
    api_base: &str,
    db_path: &Path,
    expected: &max_ui::ActiveConnection,
) -> Result<(), max_ui::ConnectionError> {
    let pending = match load_pending_outbox(db_path, expected) {
        Ok(items) => items,
        Err(DeliveryError::Changed) => return Err(max_ui::ConnectionError::Changed),
        Err(_) => return Ok(()),
    };

    let mut blocked_users: HashSet<String> = HashSet::new();
    for item in pending {
        match verify_current_ro(db_path, expected) {
            Ok(()) => {}
            Err(DeliveryError::Changed) => return Err(max_ui::ConnectionError::Changed),
            Err(_) => return Ok(()),
        }
        if item.delivery_mode == "menu" && blocked_users.contains(&item.user_id) {
            continue;
        }

        let res = if item.delivery_mode == "notice" {
            let resp = client
                .post(format!("{api_base}/messages"))
                .header("Authorization", &expected.token)
                .query(&[("user_id", item.user_id.as_str())])
                .json(&json!({"text": item.text, "notify": item.notify != 0}))
                .send()
                .await;
            match resp {
                Ok(r) if r.status().is_success() => Ok(()),
                Ok(r) => Err(DeliveryError::HttpStatus(r.status().as_u16())),
                Err(_) => Err(DeliveryError::Transient),
            }
        } else {
            let attachments = item
                .buttons_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .unwrap_or_else(|| {
                    Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                        .map(|conn| max_ui::keyboard(&conn, &item.user_id))
                        .unwrap_or_else(|_| json!([]))
                });
            let message = json!({"text": item.text, "attachments": attachments});

            if item.attempts == 0 {
                if let Some(chat_id) = item.chat_id.as_deref().filter(|s| !s.is_empty()) {
                    send_typing(client, api_base, &expected.token, chat_id).await;
                }
            }

            if let Some(cb_id) = item.callback_id.as_deref().filter(|s| !s.is_empty()) {
                let ans = client
                    .post(format!("{api_base}/answers"))
                    .header("Authorization", &expected.token)
                    .query(&[("callback_id", cb_id)])
                    .json(&json!({"message": message}))
                    .send()
                    .await;
                match ans {
                    Ok(r) if r.status().is_success() => {
                        if let Some(mid) = item.origin_mid.as_deref() {
                            set_menu_message_id(db_path, &item.user_id, mid, expected);
                        }
                        Ok(())
                    }
                    Ok(r) if matches!(r.status().as_u16(), 400 | 404 | 410) => {
                        edit_or_post(client, api_base, db_path, expected, &item.user_id, &message)
                            .await
                    }
                    Ok(r) => Err(DeliveryError::HttpStatus(r.status().as_u16())),
                    Err(_) => Err(DeliveryError::Transient),
                }
            } else {
                edit_or_post(client, api_base, db_path, expected, &item.user_id, &message).await
            }
        };

        match res {
            Ok(()) => mark_sent(db_path, &item.event_id),
            Err(DeliveryError::Changed) => return Err(max_ui::ConnectionError::Changed),
            Err(DeliveryError::HttpStatus(code)) if matches!(code, 400 | 403 | 404 | 410) => {
                mark_permanent_failure(db_path, &item.event_id, code);
            }
            Err(_) => {
                mark_failed(db_path, &item.event_id, item.attempts);
                if item.delivery_mode == "menu" {
                    blocked_users.insert(item.user_id);
                }
            }
        }
    }
    Ok(())
}

pub(crate) async fn send_reminders_with_api(
    client: &reqwest::Client,
    api_base: &str,
    db_path: &Path,
    expected: &max_ui::ActiveConnection,
) -> Result<(), max_ui::ConnectionError> {
    let now_secs = max_ui::utc_now_secs();
    let (local_date, pending) = {
        let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
            return Ok(());
        };
        let _ = conn.busy_timeout(Duration::from_secs(15));
        if !offline_http::daily::reminders_due(&conn, now_secs).unwrap_or(false) {
            return Ok(());
        }
        let Ok(snapshot) = offline_http::daily::summary(&conn, now_secs, "") else {
            return Ok(());
        };
        let date = snapshot["local_date"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let users = offline_http::daily::pending_users(&conn, &snapshot).unwrap_or_default();
        (date, users)
    };

    for (uid, missing) in pending {
        let check = {
            let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
                continue;
            };
            let _ = conn.busy_timeout(Duration::from_secs(15));
            let Ok(current) = offline_http::daily::summary(&conn, max_ui::utc_now_secs(), "") else {
                continue;
            };
            if current["local_date"].as_str() != Some(local_date.as_str()) {
                continue;
            }
            let missing_now: HashSet<i64> = current["rooms"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|r| r["daily_status"].as_str() == Some("missing"))
                .filter_map(|r| r["id"].as_i64())
                .collect();
            let still_missing: Vec<Value> = missing
                .into_iter()
                .filter(|r| {
                    r["id"]
                        .as_i64()
                        .is_some_and(|id| missing_now.contains(&id))
                })
                .collect();
            if still_missing.is_empty() {
                None
            } else {
                let text = offline_http::daily::reminder_text(&still_missing);
                let attachments = max_ui::keyboard(&conn, &uid);
                Some((text, attachments))
            }
        };
        let Some((text, attachments)) = check else {
            continue;
        };

        let claimed = {
            let Ok(_guard) = write_gate::activity(db_path) else {
                continue;
            };
            let Ok(mut conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            else {
                continue;
            };
            let _ = conn.busy_timeout(Duration::from_secs(15));
            let Ok(tx) = conn.transaction_with_behavior(TransactionBehavior::Immediate) else {
                continue;
            };
            max_ui::require_current(&tx, expected)?;
            let ok = offline_http::daily::claim_reminder(
                &tx,
                &local_date,
                &uid,
                max_ui::utc_now_secs(),
            )
            .unwrap_or(false);
            if ok && tx.commit().is_err() {
                continue;
            }
            ok
        };
        if !claimed {
            continue;
        }

        let resp = client
            .post(format!("{api_base}/messages"))
            .header("Authorization", &expected.token)
            .query(&[("user_id", uid.as_str())])
            .json(&json!({"text": text, "attachments": attachments}))
            .send()
            .await;
        let sent = matches!(resp, Ok(r) if r.status().is_success());
        if let Ok(_guard) = write_gate::activity(db_path) {
            if let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            {
                let _ = conn.busy_timeout(Duration::from_secs(15));
                let _ = offline_http::daily::mark_reminder(
                    &conn,
                    &local_date,
                    &uid,
                    sent,
                    &max_ui::utc_now_iso(),
                );
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    Ok(())
}

pub(crate) fn queue_temperature_alerts(
    db_path: &Path,
    expected: Option<&max_ui::ActiveConnection>,
) -> Result<usize, max_ui::ConnectionError> {
    let Ok(_guard) = write_gate::activity(db_path) else {
        return Ok(0);
    };
    let mut conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let _ = conn.busy_timeout(Duration::from_secs(15));
    if max_ui::get_setting(&conn, "alerts_enabled").as_deref() != Some("1")
        || max_ui::get_setting(&conn, "max_token").is_none_or(|t| t.is_empty())
    {
        return Ok(0);
    }
    let cooldown_minutes: i64 = max_ui::get_setting(&conn, "alert_cooldown_minutes")
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);
    let freshness_hours: i64 = max_ui::get_setting(&conn, "stale_hours")
        .and_then(|s| s.parse().ok())
        .unwrap_or(26);

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let active = match expected {
        Some(exp) => max_ui::require_current(&tx, exp)?,
        None => max_ui::current_connection(&tx)?,
    };
    if active.token.is_empty() {
        return Ok(0);
    }
    let now_secs = max_ui::utc_now_secs();
    let stamp = max_ui::unix_to_iso(now_secs);

    struct AlertReadingRow {
        room_id: i64,
        name: String,
        building: String,
        min_temp: f64,
        max_temp: f64,
        user_id: String,
        reading_id: i64,
        value: f64,
        observed_at: String,
        source: String,
    }

    let rows: Vec<AlertReadingRow> = {
        let mut stmt = tx.prepare(
            "SELECT p.id, p.name, p.building, p.min_temp, p.max_temp,
                    b.user_id, x.id, x.value, x.observed_at, x.source
             FROM rooms p
             JOIN max_bindings b ON b.room_id=p.id
             JOIN readings x ON x.id=(
                 SELECT id FROM readings WHERE room_id=p.id
                 ORDER BY observed_at DESC, id DESC LIMIT 1
             )
             WHERE p.active=1",
        )?;
        let collected = stmt
            .query_map([], |r| {
                Ok(AlertReadingRow {
                    room_id: r.get(0)?,
                    name: r.get(1)?,
                    building: r.get(2)?,
                    min_temp: r.get(3)?,
                    max_temp: r.get(4)?,
                    user_id: r.get(5)?,
                    reading_id: r.get(6)?,
                    value: r.get(7)?,
                    observed_at: r.get(8)?,
                    source: r.get(9)?,
                })
            })?
            .filter_map(|r| r.ok())
            .collect();
        collected
    };

    let mut count = 0usize;
    for AlertReadingRow {
        room_id,
        name,
        building,
        min_temp,
        max_temp,
        user_id,
        reading_id,
        value,
        observed_at,
        source,
    } in rows
    {
        if source != "ha" {
            continue;
        }
        let Some(obs_secs) = max_ui::parse_iso_utc_epoch(&observed_at) else {
            continue;
        };
        if now_secs - obs_secs > freshness_hours.saturating_mul(3600) {
            continue;
        }
        let state = if value < min_temp {
            "below"
        } else if value > max_temp {
            "above"
        } else {
            "normal"
        };
        let old: Option<(String, Option<String>, Option<i64>)> = tx
            .query_row(
                "SELECT last_status, last_at, last_reading_id FROM temperature_alert_state
                 WHERE room_id=?1 AND user_id=?2",
                params![room_id, user_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok();
        if state == "normal" {
            if old.as_ref().is_some_and(|(s, _, _)| s != "normal") {
                tx.execute(
                    "UPDATE temperature_alert_state SET last_status='normal'
                     WHERE room_id=?1 AND user_id=?2",
                    params![room_id, user_id],
                )?;
            }
            continue;
        }
        if let Some((ref old_status, ref old_at, old_rid)) = old {
            if old_status == state {
                if old_rid == Some(reading_id) {
                    continue;
                }
                if old_at
                    .as_deref()
                    .and_then(max_ui::parse_iso_utc_epoch)
                    .is_some_and(|ts| now_secs - ts < cooldown_minutes.saturating_mul(60))
                {
                    continue;
                }
            }
        }
        let raw = format!("alert:{room_id}:{user_id}:{reading_id}:{stamp}");
        let key = max_ui::sha256_hex(raw.as_bytes());
        let label = if state == "below" {
            "ниже минимума"
        } else {
            "выше максимума"
        };
        let msg = format!(
            "⚠️ Термоконтур: температура {label}!\n{building} / {name}: {} °C\nДопустимый диапазон: {}–{} °C.",
            max_ui::fmt_g(value),
            max_ui::fmt_g(min_temp),
            max_ui::fmt_g(max_temp)
        );
        max_ui::queue_notice_conn(&tx, &key, &user_id, &msg, &stamp, true)?;
        tx.execute(
            "INSERT INTO temperature_alert_state(room_id,user_id,last_status,last_at,last_reading_id)
             VALUES(?1,?2,?3,?4,?5)
             ON CONFLICT(room_id,user_id) DO UPDATE SET
                 last_status=excluded.last_status, last_at=excluded.last_at,
                 last_reading_id=excluded.last_reading_id",
            params![room_id, user_id, state, stamp, reading_id],
        )?;
        count += 1;
    }
    tx.commit()?;
    Ok(count)
}

async fn ensure_webhook_subscription(
    client: &reqwest::Client,
    api_base: &str,
    db_path: &Path,
    expected: &max_ui::ActiveConnection,
) -> Result<bool, Box<dyn Error + Send + Sync>> {
    let active = {
        let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let _ = conn.busy_timeout(Duration::from_secs(15));
        max_ui::require_current(&conn, expected)?
    };
    if active.mode != "webhook"
        || active.token.is_empty()
        || active.webhook_url.is_empty()
        || active.webhook_secret.is_empty()
    {
        return Ok(false);
    }
    let resp = client
        .get(format!("{api_base}/subscriptions"))
        .header("Authorization", &active.token)
        .send()
        .await?
        .error_for_status()?;
    let body = resp.json::<Value>().await?;
    let subs = body
        .get("subscriptions")
        .and_then(Value::as_array)
        .ok_or("Invalid MAX subscriptions payload")?;
    let matching = subs.iter().find(|item| {
        item.get("url").and_then(Value::as_str) == Some(active.webhook_url.as_str())
    });
    if let Some(entry) = matching {
        let update_types = entry.get("update_types");
        let covers_all = update_types.is_none_or(Value::is_null)
            || update_types.and_then(Value::as_array).is_some_and(|arr| {
                ["message_created", "bot_started", "message_callback"]
                    .iter()
                    .all(|req| arr.iter().any(|v| v.as_str() == Some(*req)))
            });
        if covers_all {
            return Ok(true);
        }
    }
    {
        let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let _ = conn.busy_timeout(Duration::from_secs(15));
        max_ui::require_current(&conn, expected)?;
    }
    let post_resp = client
        .post(format!("{api_base}/subscriptions"))
        .header("Authorization", &active.token)
        .json(&json!({
            "url": active.webhook_url,
            "update_types": ["message_created", "bot_started", "message_callback"],
            "secret": active.webhook_secret,
        }))
        .send()
        .await?
        .error_for_status()?;
    let post_body = post_resp.json::<Value>().await?;
    if post_body.get("success").and_then(Value::as_bool) != Some(true) {
        return Err("MAX did not accept subscription refresh".into());
    }
    Ok(true)
}

async fn ensure_identified(
    client: &reqwest::Client,
    api_base: &str,
    db_path: &Path,
    active: max_ui::ActiveConnection,
) -> Result<max_ui::ActiveConnection, Box<dyn Error + Send + Sync>> {
    if !active.bot_id.is_empty() {
        return Ok(active);
    }
    let resp = client
        .get(format!("{api_base}/me"))
        .header("Authorization", &active.token)
        .timeout(Duration::from_secs(8))
        .send()
        .await?
        .error_for_status()?;
    let payload: Value = resp.json().await?;
    let _guard = write_gate::activity(db_path)?;
    let mut conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let _ = conn.busy_timeout(Duration::from_secs(15));
    Ok(max_ui::identify_bot(&mut conn, &active, &payload)?)
}

fn record_poll_error(db_path: &Path, active: &max_ui::ActiveConnection, reason: &str) {
    let Ok(_guard) = write_gate::activity(db_path) else {
        return;
    };
    let Ok(mut conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE) else {
        return;
    };
    let _ = conn.busy_timeout(Duration::from_secs(15));
    let _ = max_ui::poll_result(&mut conn, active, None, reason);
}

fn classify_reqwest_error(err: &reqwest::Error) -> &'static str {
    if let Some(status) = err.status() {
        return match status.as_u16() {
            401 | 403 => "authorization",
            429 => "rate_limit",
            _ => "api_error",
        };
    }
    let msg = err.to_string().to_lowercase();
    if msg.contains("certificate verify failed") {
        "tls_certificate"
    } else if err.is_connect() || err.is_timeout() || err.is_request() {
        "connection"
    } else {
        "invalid_response"
    }
}

#[cfg(unix)]
fn notify_systemd_ready() {
    let Ok(socket_path) = std::env::var("NOTIFY_SOCKET") else {
        return;
    };
    if socket_path.is_empty() || socket_path.starts_with('@') {
        return;
    }
    if let Ok(sock) = std::os::unix::net::UnixDatagram::unbound() {
        let _ = sock.send_to(b"READY=1", socket_path);
    }
}

pub async fn run(db_path: PathBuf) -> Result<(), Box<dyn Error>> {
    {
        let _guard = write_gate::startup(&db_path)?;
        db_init::initialize(&db_path)?;
    }
    #[cfg(unix)]
    notify_systemd_ready();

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
    let mut next_webhook_sync = Instant::now();
    let mut webhook_generation = String::new();

    loop {
        if *stop_rx.borrow() {
            break;
        }

        let active = {
            let Ok(_guard) = write_gate::activity(&db_path) else {
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_secs(1)) => {}
                    _ = stop_rx.changed() => break,
                }
                continue;
            };
            let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            let _ = conn.busy_timeout(Duration::from_secs(15));
            let active = max_ui::current_connection(&conn)?;
            if active.token.is_empty() {
                heartbeat(&conn, "waiting_for_token");
            } else {
                heartbeat(&conn, &active.mode);
            }
            active
        };

        if active.token.is_empty() {
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(10)) => {}
                _ = stop_rx.changed() => break,
            }
            continue;
        }

        if active.mode == "webhook" {
            if let Ok(identified) = ensure_identified(&client, API, &db_path, active.clone()).await
            {
                let now = Instant::now();
                if identified.generation != webhook_generation || now >= next_webhook_sync {
                    match ensure_webhook_subscription(&client, API, &db_path, &identified).await {
                        Ok(verified) => {
                            webhook_generation = identified.generation.clone();
                            next_webhook_sync =
                                now + Duration::from_secs(if verified { 3600 } else { 120 });
                        }
                        Err(_) => {
                            next_webhook_sync = now + Duration::from_secs(120);
                        }
                    }
                }
                let _ = queue_temperature_alerts(&db_path, Some(&identified));
                let _ = drain_outbox_with_api(&client, API, &db_path, &identified).await;
                let _ = send_reminders_with_api(&client, API, &db_path, &identified).await;
            }
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(3)) => {}
                _ = stop_rx.changed() => break,
            }
            continue;
        }

        let identified = match tokio::select! {
            res = ensure_identified(&client, API, &db_path, active.clone()) => res,
            _ = stop_rx.changed() => break,
        } {
            Ok(a) => a,
            Err(err) => {
                let reason = err
                    .downcast_ref::<reqwest::Error>()
                    .map(classify_reqwest_error)
                    .unwrap_or("invalid_response");
                record_poll_error(&db_path, &active, reason);
                tokio::select! {
                    () = tokio::time::sleep(backoff) => {}
                    _ = stop_rx.changed() => break,
                }
                backoff = (backoff * 2).min(Duration::from_secs(90));
                continue;
            }
        };

        if matches!(
            tokio::select! {
                res = send_reminders_with_api(&client, API, &db_path, &identified) => res,
                _ = stop_rx.changed() => break,
            },
            Err(max_ui::ConnectionError::Changed)
        ) {
            backoff = Duration::from_secs(2);
            continue;
        }
        if matches!(
            queue_temperature_alerts(&db_path, Some(&identified)),
            Err(max_ui::ConnectionError::Changed)
        ) {
            backoff = Duration::from_secs(2);
            continue;
        }
        if matches!(
            tokio::select! {
                res = drain_outbox_with_api(&client, API, &db_path, &identified) => res,
                _ = stop_rx.changed() => break,
            },
            Err(max_ui::ConnectionError::Changed)
        ) {
            backoff = Duration::from_secs(2);
            continue;
        }

        let marker = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .ok()
            .and_then(|conn| max_ui::marker(&conn, &identified));

        let mut req = client
            .get(format!("{API}/updates"))
            .header("Authorization", &identified.token)
            .query(&[("timeout", "30"), ("limit", "100")]);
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
                match body_res {
                    Ok(body) => {
                        let cursor = max_ui::json_id_str(body.get("marker"));
                        let updates = body
                            .get("updates")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();

                        let mut cycle_ok = true;
                        let mut connection_changed = false;
                        if let Ok(_guard) = write_gate::activity(&db_path) {
                            if let Ok(mut conn) = Connection::open_with_flags(
                                &db_path,
                                OpenFlags::SQLITE_OPEN_READ_WRITE,
                            ) {
                                let _ = conn.busy_timeout(Duration::from_secs(15));
                                for upd in updates {
                                    if *stop_rx.borrow() {
                                        cycle_ok = false;
                                        break;
                                    }
                                    match enqueue_update(&mut conn, &upd, Some(&identified)) {
                                        Ok(EnqueueOutcome::ConnectionChanged) => {
                                            connection_changed = true;
                                            cycle_ok = false;
                                            break;
                                        }
                                        Ok(EnqueueOutcome::ProcessingPending) => {
                                            let _ = max_ui::poll_result(
                                                &mut conn,
                                                &identified,
                                                None,
                                                "event_processing",
                                            );
                                            cycle_ok = false;
                                            break;
                                        }
                                        Ok(_) => {}
                                        Err(_) => {
                                            let _ = max_ui::poll_result(
                                                &mut conn,
                                                &identified,
                                                None,
                                                "invalid_response",
                                            );
                                            cycle_ok = false;
                                            break;
                                        }
                                    }
                                }
                                if cycle_ok
                                    && matches!(
                                        max_ui::poll_result(
                                            &mut conn,
                                            &identified,
                                            cursor.as_deref(),
                                            "",
                                        ),
                                        Err(max_ui::ConnectionError::Changed)
                                    )
                                {
                                    connection_changed = true;
                                }
                            }
                        }
                        if connection_changed {
                            backoff = Duration::from_secs(2);
                            continue;
                        }
                        if cycle_ok {
                            let _ = tokio::select! {
                                res = drain_outbox_with_api(&client, API, &db_path, &identified) => res,
                                _ = stop_rx.changed() => break,
                            };
                            backoff = Duration::from_secs(2);
                            continue;
                        }
                    }
                    Err(_) => {
                        record_poll_error(&db_path, &identified, "invalid_response");
                    }
                }
            }
            Ok(resp) => {
                let code = match resp.status() {
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => "authorization",
                    StatusCode::TOO_MANY_REQUESTS => "rate_limit",
                    _ => "api_error",
                };
                record_poll_error(&db_path, &identified, code);
            }
            Err(err) => {
                record_poll_error(&db_path, &identified, classify_reqwest_error(&err));
            }
        }

        tokio::select! {
            () = tokio::time::sleep(backoff) => {}
            _ = stop_rx.changed() => break,
        }
        backoff = (backoff * 2).min(Duration::from_secs(90));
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

        conn.execute(
            "INSERT INTO rooms(building, name, created_at) VALUES('Корпус А', '101', '2026-01-01T00:00:00+00:00')",
            [],
        )
        .unwrap();
        let room_id: i64 = conn
            .query_row("SELECT id FROM rooms LIMIT 1", [], |r| r.get(0))
            .unwrap();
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

    #[tokio::test]
    async fn drain_outbox_records_4xx_permanent_failure_and_skips_retry() {
        use axum::{http::StatusCode as AxumStatus, routing::post, Router};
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
        let expected = max_ui::ActiveConnection {
            token: "test-token".to_owned(),
            generation: String::new(),
            bot_id: "1".to_owned(),
            mode: "polling".to_owned(),
            webhook_url: String::new(),
            webhook_secret: String::new(),
        };
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "INSERT INTO settings(key,value) VALUES('max_token','test-token')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO app_state(key,value) VALUES('max_bot_id','1')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO max_inbox(event_id, state, updated_at, bot_scope)
                 VALUES('evt-403', 'complete', ?1, 'bot:1'),
                       ('evt-429', 'complete', ?1, 'bot:1')",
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
            post(
                move |axum::extract::Query(q): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >| {
                    let h403 = h403.clone();
                    let h429 = h429.clone();
                    async move {
                        if q.get("user_id").map(String::as_str) == Some("user-forbidden") {
                            h403.fetch_add(1, Ordering::SeqCst);
                            AxumStatus::FORBIDDEN
                        } else {
                            h429.fetch_add(1, Ordering::SeqCst);
                            AxumStatus::TOO_MANY_REQUESTS
                        }
                    }
                },
            ),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();
        let api_base = format!("http://{addr}");

        drain_outbox_with_api(&client, &api_base, &db, &expected)
            .await
            .unwrap();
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

        drain_outbox_with_api(&client, &api_base, &db, &expected)
            .await
            .unwrap();
        assert_eq!(hits_403.load(Ordering::SeqCst), 1);

        srv.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn interactive_callback_answers_typing_menu_reuse_and_notice() {
        use axum::{
            extract::Query,
            http::StatusCode as AxumStatus,
            routing::post,
            Json as AxumJson, Router,
        };
        use std::sync::{Arc, Mutex};

        let dir = std::env::temp_dir().join(format!(
            "tk_bot_ui_delivery_{}_{}",
            std::process::id(),
            crate::auth::random_hex(4).unwrap()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("termokontur.sqlite3");
        db_init::initialize(&db).unwrap();

        let expected = max_ui::ActiveConnection {
            token: "test-token-1234567890123".to_owned(),
            generation: String::new(),
            bot_id: "77".to_owned(),
            mode: "polling".to_owned(),
            webhook_url: String::new(),
            webhook_secret: String::new(),
        };
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "INSERT INTO settings(key,value) VALUES('max_token',?1)",
                params![expected.token],
            )
            .unwrap();
            max_ui::set_state(&conn, "max_bot_id", "77").unwrap();
            conn.execute(
                "INSERT INTO rooms(id,building,name,created_at) VALUES(1,'Главный','204','2026-01-01T00:00:00+00:00')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO max_bindings(user_id,room_id) VALUES('42',1)",
                [],
            )
            .unwrap();
        }

        #[derive(Clone, Default)]
        struct Calls {
            typing: Vec<String>,
            answers: Vec<(String, Value)>,
            posts: Vec<(String, Value)>,
            puts: Vec<(String, Value)>,
            fail_answers_with_404: bool,
            fail_puts_with_404: bool,
        }
        let state = Arc::new(Mutex::new(Calls::default()));

        let s_act = state.clone();
        let s_ans = state.clone();
        let s_post = state.clone();
        let s_put = state.clone();

        let app = Router::new()
            .route(
                "/chats/{chat_id}/actions",
                post(
                    move |axum::extract::Path(chat_id): axum::extract::Path<String>,
                          AxumJson(_body): AxumJson<Value>| {
                        let s = s_act.clone();
                        async move {
                            s.lock().unwrap().typing.push(chat_id);
                            AxumJson(json!({"success": true}))
                        }
                    },
                ),
            )
            .route(
                "/answers",
                post(
                    move |Query(q): Query<std::collections::HashMap<String, String>>,
                          AxumJson(body): AxumJson<Value>| {
                        let s = s_ans.clone();
                        async move {
                            let mut guard = s.lock().unwrap();
                            let cb_id = q.get("callback_id").cloned().unwrap_or_default();
                            guard.answers.push((cb_id, body));
                            if guard.fail_answers_with_404 {
                                (AxumStatus::NOT_FOUND, AxumJson(json!({"ok": false})))
                            } else {
                                (AxumStatus::OK, AxumJson(json!({"success": true})))
                            }
                        }
                    },
                ),
            )
            .route(
                "/messages",
                post(
                    move |Query(q): Query<std::collections::HashMap<String, String>>,
                          AxumJson(body): AxumJson<Value>| {
                        let s = s_post.clone();
                        async move {
                            let mut guard = s.lock().unwrap();
                            let uid = q.get("user_id").cloned().unwrap_or_default();
                            guard.posts.push((uid, body));
                            let idx = guard.posts.len();
                            (
                                AxumStatus::OK,
                                AxumJson(json!({"message": {"body": {"mid": format!("menu-mid-{idx}")}}})),
                            )
                        }
                    },
                )
                .put(
                    move |Query(q): Query<std::collections::HashMap<String, String>>,
                          AxumJson(body): AxumJson<Value>| {
                        let s = s_put.clone();
                        async move {
                            let mut guard = s.lock().unwrap();
                            let mid = q.get("message_id").cloned().unwrap_or_default();
                            guard.puts.push((mid, body));
                            if guard.fail_puts_with_404 {
                                AxumStatus::NOT_FOUND
                            } else {
                                AxumStatus::OK
                            }
                        }
                    },
                ),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();
        let api_base = format!("http://{addr}");

        // 1. /start creates the initial tracked menu message with inline_keyboard attachments.
        {
            let mut conn = Connection::open(&db).unwrap();
            let start_upd = json!({
                "update_type": "bot_started",
                "timestamp": 1700000001,
                "user": {"user_id": 42, "first_name": "Иван"}
            });
            assert_eq!(
                enqueue_update(&mut conn, &start_upd, Some(&expected)).unwrap(),
                EnqueueOutcome::Enqueued
            );
        }
        drain_outbox_with_api(&client, &api_base, &db, &expected)
            .await
            .unwrap();
        {
            let guard = state.lock().unwrap();
            assert_eq!(guard.posts.len(), 1);
            assert_eq!(guard.posts[0].1["attachments"][0]["type"], "inline_keyboard");
            let conn = Connection::open(&db).unwrap();
            let tracked: String = conn
                .query_row(
                    "SELECT message_id FROM max_menu_messages WHERE user_id='42'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(tracked, "menu-mid-1");
        }

        // 2. Pressing "Отправить" (tk:send) sends typing_on, answers via /answers with inline_keyboard, and records origin_mid.
        {
            let mut conn = Connection::open(&db).unwrap();
            let cb_upd = json!({
                "update_type": "message_callback",
                "callback": {"callback_id": "cb-send-1", "payload": "tk:send", "user": {"user_id": 42}},
                "message": {"body": {"mid": "origin-mid-99"}, "recipient": {"chat_type": "dialog", "chat_id": 9001}}
            });
            assert_eq!(
                enqueue_update(&mut conn, &cb_upd, Some(&expected)).unwrap(),
                EnqueueOutcome::Enqueued
            );
        }
        drain_outbox_with_api(&client, &api_base, &db, &expected)
            .await
            .unwrap();
        {
            let guard = state.lock().unwrap();
            assert_eq!(guard.typing, vec!["9001"]);
            assert_eq!(guard.answers.len(), 1);
            assert_eq!(guard.answers[0].0, "cb-send-1");
            assert_eq!(
                guard.answers[0].1["message"]["attachments"][0]["type"],
                "inline_keyboard"
            );
            let conn = Connection::open(&db).unwrap();
            let tracked: String = conn
                .query_row(
                    "SELECT message_id FROM max_menu_messages WHERE user_id='42'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(tracked, "origin-mid-99");
        }

        // 3. Expired callback (/answers -> 404) falls back to PUT /messages on origin-mid-99.
        state.lock().unwrap().fail_answers_with_404 = true;
        {
            let mut conn = Connection::open(&db).unwrap();
            let cb_expired = json!({
                "update_type": "message_callback",
                "callback": {"callback_id": "cb-home-2", "payload": "tk:home", "user": {"user_id": 42}},
                "message": {"body": {"mid": "origin-mid-99"}, "recipient": {"chat_type": "dialog", "chat_id": 9001}}
            });
            assert_eq!(
                enqueue_update(&mut conn, &cb_expired, Some(&expected)).unwrap(),
                EnqueueOutcome::Enqueued
            );
        }
        drain_outbox_with_api(&client, &api_base, &db, &expected)
            .await
            .unwrap();
        {
            let guard = state.lock().unwrap();
            assert_eq!(guard.puts.len(), 1);
            assert_eq!(guard.puts[0].0, "origin-mid-99");
            assert_eq!(guard.puts[0].1["notify"], json!(false));
            assert_eq!(guard.posts.len(), 1);
        }

        // 4. Notice delivery updates BOTH max_outbox and notification_recipients without editing menu.
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "INSERT INTO notification_batches(id,created_at,text,silent,recipients,payload_hash) VALUES('b1','2026-01-01','Alert',1,1,'hash-1')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO notification_recipients(batch_id,user_id,event_id) VALUES('b1','42','evt-notice-1')",
                [],
            )
            .unwrap();
            max_ui::queue_notice_conn(
                &conn,
                "evt-notice-1",
                "42",
                "Alert text",
                "2026-01-01T00:00:00+00:00",
                false,
            )
            .unwrap();
        }
        drain_outbox_with_api(&client, &api_base, &db, &expected)
            .await
            .unwrap();
        {
            let guard = state.lock().unwrap();
            assert_eq!(guard.posts.len(), 2);
            assert_eq!(guard.posts[1].1["notify"], json!(false));
            let conn = Connection::open(&db).unwrap();
            let delivered_rec: Option<String> = conn
                .query_row(
                    "SELECT delivered_at FROM notification_recipients WHERE event_id='evt-notice-1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(delivered_rec.is_some());
        }

        srv.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn identify_migrates_scope_reminders_include_keyboard_and_alerts_respect_cooldown() {
        use axum::{routing::{get, post}, Json as AxumJson, Router};
        use std::sync::{Arc, Mutex};

        let dir = std::env::temp_dir().join(format!(
            "tk_bot_ident_alerts_{}_{}",
            std::process::id(),
            crate::auth::random_hex(4).unwrap()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("termokontur.sqlite3");
        db_init::initialize(&db).unwrap();

        let token = "test-identify-token-123456";
        let initial = max_ui::ActiveConnection {
            token: token.to_owned(),
            generation: String::new(),
            bot_id: String::new(),
            mode: "polling".to_owned(),
            webhook_url: String::new(),
            webhook_secret: String::new(),
        };
        let old_scope = initial.scope();
        assert!(old_scope.starts_with("token:"));

        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "INSERT INTO settings(key,value) VALUES('max_token',?1),('reminders_enabled','1'),('reminder_time','00:00'),('reminder_window_minutes','240'),('reminder_days','0,1,2,3,4,5,6'),('alerts_enabled','1'),('alert_cooldown_minutes','60'),('stale_hours','26')",
                params![token],
            )
            .unwrap();
            max_ui::set_state(&conn, &format!("max_marker:{old_scope}"), "999").unwrap();
            conn.execute(
                "INSERT INTO max_inbox(event_id,state,updated_at,bot_scope) VALUES('evt-pre','complete','2026-01-01',?1)",
                params![old_scope],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO rooms(id,building,name,min_temp,max_temp,active,created_at) VALUES(1,'Школа','101',18,24,1,'2026-01-01T00:00:00+00:00')",
                [],
            )
            .unwrap();
            conn.execute("INSERT INTO max_bindings(user_id,room_id) VALUES('42',1)", [])
                .unwrap();
        }

        let posted: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let posted_c = posted.clone();
        let app = Router::new()
            .route(
                "/me",
                get(|| async { AxumJson(json!({"user_id": 777, "is_bot": true, "username": "tk_bot"})) }),
            )
            .route(
                "/messages",
                post(move |AxumJson(body): AxumJson<Value>| {
                    let p = posted_c.clone();
                    async move {
                        p.lock().unwrap().push(body);
                        AxumJson(json!({"message": {"body": {"mid": "rem-1"}}}))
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
        let identified = ensure_identified(&client, &api_base, &db, initial).await.unwrap();
        assert_eq!(identified.bot_id, "777");
        assert_eq!(identified.scope(), "bot:777");

        {
            let conn = Connection::open(&db).unwrap();
            assert_eq!(max_ui::marker(&conn, &identified).as_deref(), Some("999"));
            let scope: String = conn
                .query_row("SELECT bot_scope FROM max_inbox WHERE event_id='evt-pre'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(scope, "bot:777");
        }

        // Daily reminder when within window (if current UTC time < 04:00) OR test after updating reminder_time to cover current HH:MM.
        let now_secs = max_ui::utc_now_secs();
        let (_, hhmm, dow) = offline_http::local_time::local_date_hhmm_weekday("UTC", now_secs).unwrap();
        let cur_hour = &hhmm[..2];
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "INSERT INTO settings(key,value) VALUES('reminder_time',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![format!("{cur_hour}:00")],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO settings(key,value) VALUES('reminder_days',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![dow.to_string()],
            )
            .unwrap();
        }
        send_reminders_with_api(&client, &api_base, &db, &identified)
            .await
            .unwrap();
        {
            let msgs = posted.lock().unwrap();
            assert_eq!(msgs.len(), 1);
            assert_eq!(msgs[0]["attachments"][0]["type"], "inline_keyboard");
        }

        // Alerts: only 'ha' out of range triggers, repeating does not re-queue within cooldown.
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "INSERT INTO readings(id,room_id,value,source,reporter,observed_at)
                 VALUES(10,1,29.0,'ha','sensor-1',?1)",
                params![max_ui::utc_now_iso()],
            )
            .unwrap();
        }
        assert_eq!(queue_temperature_alerts(&db, Some(&identified)).unwrap(), 1);
        assert_eq!(queue_temperature_alerts(&db, Some(&identified)).unwrap(), 0);

        srv.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ensure_webhook_subscription_handles_null_complete_and_refresh() {
        use axum::{routing::get, Json as AxumJson, Router};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        };

        let dir = std::env::temp_dir().join(format!(
            "tk_bot_webhook_sub_{}_{}",
            std::process::id(),
            crate::auth::random_hex(4).unwrap()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("termokontur.sqlite3");
        db_init::initialize(&db).unwrap();

        let expected = max_ui::ActiveConnection {
            token: "test-webhook-token-123456".to_owned(),
            generation: "gen1".to_owned(),
            bot_id: "88".to_owned(),
            mode: "webhook".to_owned(),
            webhook_url: "https://panel.example.ru/api/max/webhook".to_owned(),
            webhook_secret: "secret-abc-123456789012345".to_owned(),
        };
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "INSERT INTO settings(key,value) VALUES('max_token',?1),('max_mode','webhook'),('max_webhook_url',?2),('max_webhook_secret',?3)",
                params![expected.token, expected.webhook_url, expected.webhook_secret],
            )
            .unwrap();
            max_ui::set_state(&conn, "max_bot_id", "88").unwrap();
            max_ui::set_state(&conn, "max_generation", "gen1").unwrap();
        }

        let current_subs: Arc<Mutex<Value>> = Arc::new(Mutex::new(json!([])));
        let post_calls = Arc::new(AtomicUsize::new(0));
        let last_secret: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));

        let s_get = current_subs.clone();
        let s_post_cnt = post_calls.clone();
        let s_post_sec = last_secret.clone();

        let app = Router::new().route(
            "/subscriptions",
            get(move || {
                let s = s_get.clone();
                async move { AxumJson(json!({"subscriptions": *s.lock().unwrap()})) }
            })
            .post(move |AxumJson(body): AxumJson<Value>| {
                let c = s_post_cnt.clone();
                let sec = s_post_sec.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    *sec.lock().unwrap() =
                        body["secret"].as_str().unwrap_or("").to_owned();
                    AxumJson(json!({"success": true}))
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

        // 1. update_types: null -> returns Ok(true) without POST.
        *current_subs.lock().unwrap() =
            json!([{"url": expected.webhook_url, "update_types": null}]);
        assert!(
            ensure_webhook_subscription(&client, &api_base, &db, &expected)
                .await
                .unwrap()
        );
        assert_eq!(post_calls.load(Ordering::SeqCst), 0);

        // 2. All 3 event types present -> Ok(true) without POST.
        *current_subs.lock().unwrap() = json!([{
            "url": expected.webhook_url,
            "update_types": ["message_created", "bot_started", "message_callback"]
        }]);
        assert!(
            ensure_webhook_subscription(&client, &api_base, &db, &expected)
                .await
                .unwrap()
        );
        assert_eq!(post_calls.load(Ordering::SeqCst), 0);

        // 3. Missing message_callback -> refreshes with POST and preserves webhook_secret.
        *current_subs.lock().unwrap() = json!([{
            "url": expected.webhook_url,
            "update_types": ["message_created", "bot_started"]
        }]);
        assert!(
            ensure_webhook_subscription(&client, &api_base, &db, &expected)
                .await
                .unwrap()
        );
        assert_eq!(post_calls.load(Ordering::SeqCst), 1);
        assert_eq!(*last_secret.lock().unwrap(), expected.webhook_secret);

        srv.abort();
        let _ = fs::remove_dir_all(&dir);
    }
}
