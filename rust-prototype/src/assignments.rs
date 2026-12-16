//! MAX user room assignment endpoint and its durable notification enqueue.
use super::*;
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use std::collections::HashSet;

fn api_error(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({"detail":detail}))).into_response()
}

pub(super) fn assign(
    conn: &Connection,
    user: &str,
    input: &Value,
) -> Result<Response, Box<dyn Error>> {
    if user.is_empty() || user.len() > 64 || !user.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(api_error(
            StatusCode::NOT_FOUND,
            "Пользователь MAX не найден",
        ));
    }
    let empty = Vec::new();
    let list = input
        .get("room_ids")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let mut errors = Vec::new();
    if list.len() > 250 {
        errors.push(json!({"type":"too_long","loc":["body","room_ids"],"msg":format!("List should have at most 250 items after validation, not {}",list.len()),"input":list,"ctx":{"field_type":"List","max_length":250,"actual_length":list.len()}}));
    }
    let mut chosen = Vec::new();
    if input.get("room_ids").is_some() && !input["room_ids"].is_array() {
        errors.push(json!({"type":"list_type","loc":["body","room_ids"],"msg":"Input should be a valid list","input":input["room_ids"]}));
    }
    for (index, value) in list.iter().enumerate() {
        let id = value
            .as_i64()
            .or_else(|| value.as_str().and_then(integer))
            .or_else(|| {
                value
                    .as_f64()
                    .filter(|n| {
                        n.is_finite()
                            && n.fract() == 0.0
                            && *n >= i64::MIN as f64
                            && *n <= i64::MAX as f64
                    })
                    .map(|n| n as i64)
            });
        if let Some(id) = id {
            chosen.push(id);
        } else {
            errors.push(json!({"type":"int_parsing","loc":["body","room_ids",index],"msg":"Input should be a valid integer, unable to parse string as an integer","input":value}));
        }
    }
    let notify = match input.get("notify") {
        None=>false,
        Some(v)=>input_bool(v).unwrap_or_else(||{
            errors.push(json!({"type":"bool_parsing","loc":["body","notify"],"msg":"Input should be a valid boolean","input":v}));
            false
        })
    };
    if !errors.is_empty() {
        return Ok(invalid(errors));
    }
    let mut unique = HashSet::new();
    chosen.retain(|id| unique.insert(*id));
    let token: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key='max_token'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if notify && token.as_deref().unwrap_or("").is_empty() {
        return Ok(api_error(
            StatusCode::CONFLICT,
            "Для уведомления сначала настройте токен MAX",
        ));
    }
    let known:i64=conn.query_row("SELECT EXISTS(SELECT 1 FROM max_users WHERE user_id=?1 UNION SELECT 1 FROM max_bindings WHERE user_id=?1)",[user],|r|r.get(0))?;
    if known == 0 {
        return Ok(api_error(
            StatusCode::NOT_FOUND,
            "Пользователь MAX не найден. Сначала он должен написать боту.",
        ));
    }
    let mut available = std::collections::HashMap::new();
    {
        let mut stmt=conn.prepare("SELECT id,building,name FROM rooms WHERE active=1 ORDER BY building COLLATE NOCASE,name COLLATE NOCASE")?;
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })? {
            let (id, building, name) = row?;
            available.insert(id, (building, name));
        }
    }
    if chosen.iter().any(|id| !available.contains_key(id)) {
        return Ok(api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Нельзя назначить несуществующее или отключённое помещение",
        ));
    }
    let old: HashSet<i64> = {
        let mut stmt=conn.prepare("SELECT b.room_id FROM max_bindings b JOIN rooms r ON r.id=b.room_id WHERE b.user_id=? AND r.active=1")?;
        let rows = stmt
            .query_map([user], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        rows
    };
    let added: Vec<i64> = chosen
        .iter()
        .copied()
        .filter(|id| !old.contains(id))
        .collect();
    let chosen_set: HashSet<i64> = chosen.iter().copied().collect();
    let mut removed: Vec<i64> = old
        .iter()
        .copied()
        .filter(|id| !chosen_set.contains(id))
        .collect();
    removed.sort_unstable();
    let now: i64 = conn.query_row("SELECT unixepoch()", [], |r| r.get(0))?;
    let stamp: String = conn.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%S+00:00',?,'unixepoch')",
        [now],
        |r| r.get(0),
    )?;
    for id in &removed {
        if conn.execute(
            "DELETE FROM max_bindings WHERE user_id=? AND room_id=?",
            params![user, id],
        )? != 0
        {
            conn.execute("UPDATE max_binding_periods SET ends_at=? WHERE user_id=? AND room_id=? AND ends_at IS NULL",params![stamp,user,id])?;
        }
    }
    for id in &added {
        if conn.execute(
            "INSERT OR IGNORE INTO max_bindings(user_id,room_id) VALUES(?,?)",
            params![user, id],
        )? != 0
        {
            conn.execute(
                "INSERT INTO max_binding_periods(user_id,room_id,starts_at) VALUES(?,?,?)",
                params![user, id, stamp],
            )?;
        }
    }
    let mut queued = false;
    if notify && !added.is_empty() {
        let mut names = added
            .iter()
            .take(40)
            .map(|id| {
                let (building, name) = &available[id];
                format!("• {building} / {name}")
            })
            .collect::<Vec<_>>()
            .join("\n");
        if added.len() > 40 {
            names.push_str(&format!("\n…и ещё {} помещений.", added.len() - 40));
        }
        let notice=format!("🏫 Вам назначены кабинеты в системе «Термоконтур»:\n{names}\n\nОткройте меню бота, чтобы передать показания температуры.");
        let mut key_bytes = [0u8; 16];
        SystemRandom::new()
            .fill(&mut key_bytes)
            .map_err(|_| "secure random unavailable")?;
        let key = format!(
            "max-admin-assign:{}",
            key_bytes
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        );
        queued = notify::queue_notice(
            conn,
            &key,
            user,
            &notice.chars().take(4000).collect::<String>(),
            &stamp,
            true,
        )?;
    }
    Ok(Json(json!({"user_id":user,"room_ids":chosen,"added":added,"removed":removed,"notification_queued":queued})).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE rooms(id INTEGER PRIMARY KEY,building TEXT,name TEXT,active INTEGER);
            CREATE TABLE max_users(user_id TEXT PRIMARY KEY);
            CREATE TABLE max_bindings(user_id TEXT,room_id INTEGER,PRIMARY KEY(user_id,room_id));
            CREATE TABLE max_binding_periods(id INTEGER PRIMARY KEY,user_id TEXT,room_id INTEGER,starts_at TEXT,ends_at TEXT);
            CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT);
            CREATE TABLE app_state(key TEXT PRIMARY KEY,value TEXT);
            CREATE TABLE max_inbox(event_id TEXT PRIMARY KEY,state TEXT,updated_at TEXT,bot_scope TEXT);
            CREATE TABLE max_outbox(event_id TEXT PRIMARY KEY,user_id TEXT,text TEXT,attempts INTEGER DEFAULT 0,next_retry_at TEXT,delivered_at TEXT);
            CREATE TABLE max_outbox_ui(event_id TEXT PRIMARY KEY,delivery_mode TEXT,notify INTEGER);
            INSERT INTO rooms VALUES(1,'Школа','101',1),(2,'Школа','102',0);
            INSERT INTO max_users VALUES('123');
            INSERT INTO settings VALUES('max_token','test-token');")
            .unwrap();
        conn
    }

    #[test]
    fn assigns_dedupes_and_queues_once_for_added_rooms() {
        let conn = database();
        let first = assign(&conn, "123", &json!({"room_ids":[1,1],"notify":true})).unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(
            conn.query_row("SELECT count(*) FROM max_bindings", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM max_outbox", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        let second = assign(&conn, "123", &json!({"room_ids":[1],"notify":true})).unwrap();
        assert_eq!(second.status(), StatusCode::OK);
        assert_eq!(
            conn.query_row("SELECT count(*) FROM max_outbox", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn rejects_inactive_rooms_and_unknown_users() {
        let conn = database();
        assert_eq!(
            assign(&conn, "123", &json!({"room_ids":[2]}))
                .unwrap()
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            assign(&conn, "999", &json!({"room_ids":[]}))
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }
}
