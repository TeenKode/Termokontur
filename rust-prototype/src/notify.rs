use super::*;
use rusqlite::OptionalExtension;
use serde_json::Value;
use std::collections::HashSet;

fn failure(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({"detail":detail}))).into_response()
}
pub(super) fn sha256(text: &str) -> String {
    use std::fmt::Write;
    let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest.as_ref() {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub(super) fn send(conn: &Connection, input: &Value, now: i64) -> Result<Response, Box<dyn Error>> {
    let request_id = input
        .get("request_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let text = input.get("text").and_then(Value::as_str).unwrap_or("");
    let user_ids = input
        .get("user_ids")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let Some(silent) = input.get("silent").map_or(Some(false), input_bool) else {
        return Ok(invalid(vec![
            json!({"type":"bool_parsing","loc":["body","silent"],"msg":"Input should be a valid boolean","input":input["silent"]}),
        ]));
    };
    if !(12..=80).contains(&request_id.len())
        || !request_id.is_ascii()
        || !request_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Ok(failure(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid request id",
        ));
    }
    if text.is_empty() || text.chars().count() > 2000 {
        return Ok(failure(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Введите сообщение от 1 до 2000 символов",
        ));
    }
    if user_ids.is_empty() || user_ids.len() > 250 || user_ids.iter().any(|v| !v.is_string()) {
        return Ok(failure(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Выберите от 1 до 250 разных сотрудников",
        ));
    }
    let mut ids = user_ids
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    let unique = ids.iter().collect::<HashSet<_>>();
    if unique.len() != ids.len() {
        return Ok(failure(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Выберите от 1 до 250 разных сотрудников",
        ));
    }
    let cleaned = text.trim();
    if cleaned.is_empty() || cleaned.chars().count() > 2000 {
        return Ok(failure(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Введите сообщение от 1 до 2000 символов",
        ));
    }
    ids.sort();
    let payload = format!(
        "[{}, {}, {}]",
        serde_json::to_string(cleaned)?,
        format_args!(
            "[{}]",
            ids.iter()
                .map(serde_json::to_string)
                .collect::<Result<Vec<_>, _>>()?
                .join(", ")
        ),
        if silent { "true" } else { "false" }
    );
    let payload_hash = sha256(&payload);
    let has_token: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM settings WHERE key='max_token' AND value!='')",
        [],
        |r| r.get(0),
    )?;
    if !has_token {
        return Ok(failure(StatusCode::CONFLICT, "Сначала настройте токен MAX"));
    }
    let previous: Option<(i64, String)> = conn
        .query_row(
            "SELECT recipients,payload_hash FROM notification_batches WHERE id=?",
            [request_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((recipients, old_hash)) = previous {
        return if old_hash == payload_hash {
            Ok(
                Json(json!({"id":request_id,"queued":recipients,"already_queued":true}))
                    .into_response(),
            )
        } else {
            Ok(failure(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Этот идентификатор отправки уже использован для другого сообщения",
            ))
        };
    }
    let mut placeholders = String::new();
    for i in 1..=ids.len() {
        if i > 1 {
            placeholders.push(',')
        }
        placeholders.push('?');
    }
    let sql=format!("SELECT DISTINCT b.user_id FROM max_bindings b JOIN rooms r ON r.id=b.room_id WHERE r.active=1 AND b.user_id IN ({placeholders})");
    let eligible = conn
        .prepare(&sql)?
        .query_map(rusqlite::params_from_iter(ids.iter()), |r| {
            r.get::<_, String>(0)
        })?
        .collect::<Result<HashSet<_>, _>>()?;
    if eligible != ids.iter().cloned().collect() {
        return Ok(failure(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Список сотрудников изменился. Обновите получателей.",
        ));
    }
    let stamp: String = conn.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%S+00:00',?,'unixepoch')",
        [now],
        |r| r.get(0),
    )?;
    let inserted=conn.execute("INSERT INTO notification_batches(id,created_at,text,recipients,silent,payload_hash) VALUES(?,?,?,?,?,?)",rusqlite::params![request_id,stamp,cleaned,ids.len() as i64,i64::from(silent),payload_hash]);
    if let Err(err) = inserted {
        if err.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
            return Ok(failure(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Этот идентификатор отправки уже использован для другого сообщения",
            ));
        }
        return Err(Box::new(err));
    }
    let rendered = format!("📣 Термоконтур · Сообщение администрации\n\n{cleaned}");
    for uid in &ids {
        let event = sha256(&format!("admin:{request_id}:{uid}"));
        queue_notice(conn, &event, uid, &rendered, &stamp, !silent)?;
        conn.execute(
            "INSERT INTO notification_recipients(batch_id,user_id,event_id) VALUES(?,?,?)",
            rusqlite::params![request_id, uid, event],
        )?;
    }
    Ok(Json(json!({"id":request_id,"queued":ids.len(),"already_queued":false})).into_response())
}

pub(crate) fn queue_notice(
    conn: &Connection,
    event: &str,
    user: &str,
    text: &str,
    stamp: &str,
    notify: bool,
) -> rusqlite::Result<bool> {
    let bot_id: Option<String> = conn
        .query_row(
            "SELECT value FROM app_state WHERE key='max_bot_id'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let scope = match bot_id.filter(|s| !s.is_empty()) {
        Some(id) => format!("bot:{id}"),
        None => {
            let token: String = conn.query_row(
                "SELECT value FROM settings WHERE key='max_token'",
                [],
                |r| r.get(0),
            )?;
            format!("token:{}", sha256(&token))
        }
    };
    if conn.execute("INSERT OR IGNORE INTO max_inbox(event_id,state,updated_at,bot_scope) VALUES(?,'complete',?,?)",rusqlite::params![event,stamp,scope])?==0 {return Ok(false);}
    conn.execute(
        "INSERT INTO max_outbox(event_id,user_id,text,next_retry_at) VALUES(?,?,?,?)",
        rusqlite::params![event, user, text, stamp],
    )?;
    conn.execute(
        "INSERT INTO max_outbox_ui(event_id,delivery_mode,notify) VALUES(?,'notice',?)",
        rusqlite::params![event, i64::from(notify)],
    )?;
    Ok(true)
}
