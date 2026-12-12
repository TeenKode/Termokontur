//! Administrator CRUD for scheduled report subscriptions.
use super::*;
use serde_json::{json, Value};

fn response(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({"detail": detail}))).into_response()
}

fn list(conn: &Connection, id: Option<i64>) -> Result<Vec<Value>, Box<dyn Error>> {
    let sql = "SELECT s.id, s.user_id, s.building, s.frequency, s.send_time,
        s.weekday, s.enabled, s.created_at,
        COALESCE(NULLIF(TRIM(COALESCE(u.first_name,'') || ' ' || COALESCE(u.last_name,'')), ''),
                 NULLIF(u.username,''), 'MAX ID ' || s.user_id) AS recipient,
        (SELECT COUNT(*) FROM report_dispatches d WHERE d.subscription_id=s.id) AS periods_queued,
        (SELECT COUNT(*) FROM report_waiting w WHERE w.subscription_id=s.id) AS periods_waiting,
        (SELECT MAX(o.delivered_at) FROM report_dispatches d JOIN max_outbox o ON o.event_id=d.event_id
         WHERE d.subscription_id=s.id) AS last_delivered_at
        FROM report_subscriptions s LEFT JOIN max_users u ON u.user_id=s.user_id
        WHERE (?1 IS NULL OR s.id=?1) ORDER BY s.id DESC";
    let mut statement = conn.prepare(sql)?;
    let names: Vec<String> = statement
        .column_names()
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    let mut rows = statement.query([id])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let mut item = serde_json::Map::new();
        for (i, name) in names.iter().enumerate() {
            let value = match row.get_ref(i)? {
                rusqlite::types::ValueRef::Null => Value::Null,
                rusqlite::types::ValueRef::Integer(v) => json!(v),
                rusqlite::types::ValueRef::Real(v) => json!(v),
                rusqlite::types::ValueRef::Text(v) => json!(std::str::from_utf8(v)?),
                rusqlite::types::ValueRef::Blob(_) => {
                    return Err("Unexpected binary subscription value".into())
                }
            };
            item.insert(name.clone(), value);
        }
        result.push(Value::Object(item));
    }
    Ok(result)
}

pub(super) fn create(conn: &Connection, input: &Value) -> Result<Response, Box<dyn Error>> {
    let Some(obj) = input.as_object() else {
        return Ok(response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Некорректные параметры",
        ));
    };
    let user_id = match obj.get("user_id") {
        Some(Value::String(value)) if !value.is_empty() && value.chars().count() <= 64 => value,
        _ => {
            return Ok(response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Некорректные MAX ID",
            ))
        }
    };
    let building = match obj.get("building") {
        None => "",
        Some(Value::String(value)) if value.chars().count() <= 100 => value.as_str(),
        _ => {
            return Ok(response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Некорректные параметры",
            ))
        }
    };
    let frequency = obj.get("frequency").and_then(Value::as_str).unwrap_or("");
    let send_time = obj.get("send_time").and_then(Value::as_str).unwrap_or("");
    let weekday = match obj.get("weekday") {
        None => 0,
        Some(Value::Number(value)) => value
            .as_i64()
            .or_else(|| {
                value
                    .as_f64()
                    .filter(|n| n.fract() == 0.0)
                    .map(|n| n as i64)
            })
            .filter(|n| (0..=6).contains(n))
            .unwrap_or(-1),
        Some(Value::String(value)) => value
            .parse::<i64>()
            .ok()
            .filter(|n| (0..=6).contains(n))
            .unwrap_or(-1),
        _ => -1,
    };
    let enabled = match obj.get("enabled") {
        None => true,
        Some(value) => match input_bool(value) {
            Some(v) => v,
            None => {
                return Ok(response(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Некорректные параметры",
                ))
            }
        },
    };
    let time = send_time.as_bytes();
    if !matches!(frequency, "daily" | "weekly")
        || time.len() != 5
        || time.get(2) != Some(&b':')
        || !time[..2].iter().all(u8::is_ascii_digit)
        || !time[3..].iter().all(u8::is_ascii_digit)
        || std::str::from_utf8(&time[..2])
            .ok()
            .and_then(|v| v.parse::<u8>().ok())
            .is_none_or(|h| h > 23)
        || std::str::from_utf8(&time[3..])
            .ok()
            .and_then(|v| v.parse::<u8>().ok())
            .is_none_or(|m| m > 59)
    {
        return Ok(response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Некорректное расписание",
        ));
    }
    if weekday < 0 {
        return Ok(response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Неверный день недели",
        ));
    }
    if obj.get("enabled").is_some() && input_bool(&obj["enabled"]).is_none()
        || building.chars().count() > 100
    {
        return Ok(response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Некорректные параметры",
        ));
    }
    let token: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key='max_token'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if token.as_deref().unwrap_or("").is_empty() {
        return Ok(response(
            StatusCode::CONFLICT,
            "Для автоматических отчётов сначала настройте токен MAX",
        ));
    }
    if !user_id.chars().all(|ch| ch.is_numeric()) {
        return Ok(response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Некорректный MAX ID",
        ));
    }
    if !conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM max_users WHERE user_id=?)",
        [user_id],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Сотрудник не найден. Сначала он должен обратиться к боту MAX",
        ));
    }
    if !building.is_empty()
        && !conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM rooms WHERE building=? AND active=1)",
            [building],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Ok(response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Здание не найдено",
        ));
    }
    conn.execute("INSERT INTO report_subscriptions(user_id,building,frequency,send_time,weekday,enabled,created_at)
        VALUES(?,?,?,?,?,?,strftime('%Y-%m-%dT%H:%M:%S+00:00','now'))",
        rusqlite::params![user_id, building, frequency, send_time, weekday, i64::from(enabled)])?;
    let id = conn.last_insert_rowid();
    let Some(value) = list(conn, Some(id))?.into_iter().next() else {
        return Err("Inserted subscription could not be loaded".into());
    };
    Ok((StatusCode::CREATED, Json(value)).into_response())
}

pub(super) fn change(
    conn: &Connection,
    raw_id: &str,
    input: Option<&Value>,
) -> Result<Response, Box<dyn Error>> {
    let id = match integer(raw_id) {
        Some(id) => id,
        _ => {
            return Ok(invalid(vec![integer_error(
                "path",
                "subscription_id",
                raw_id,
            )]))
        }
    };
    match input {
        Some(input) => {
            let enabled = input
                .as_object()
                .and_then(|obj| obj.get("enabled"))
                .and_then(input_bool);
            let Some(enabled) = enabled else {
                return Ok(response(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Некорректные параметры",
                ));
            };
            let changed = conn.execute(
                "UPDATE report_subscriptions SET enabled=? WHERE id=?",
                rusqlite::params![i64::from(enabled), id],
            )?;
            if changed == 0 {
                return Ok(response(StatusCode::NOT_FOUND, "Расписание не найдено"));
            }
            if !enabled {
                conn.execute("DELETE FROM report_waiting WHERE subscription_id=?", [id])?;
            }
            Ok(Json(json!({"ok": true, "enabled": enabled})).into_response())
        }
        None => {
            let changed = conn.execute("DELETE FROM report_subscriptions WHERE id=?", [id])?;
            if changed == 0 {
                return Ok(response(StatusCode::NOT_FOUND, "Расписание не найдено"));
            }
            Ok(Json(json!({"ok": true})).into_response())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON;
            CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT NOT NULL);
            CREATE TABLE rooms(id INTEGER PRIMARY KEY,building TEXT,active INTEGER);
            CREATE TABLE max_users(user_id TEXT PRIMARY KEY,first_name TEXT,last_name TEXT,username TEXT);
            CREATE TABLE report_subscriptions(id INTEGER PRIMARY KEY AUTOINCREMENT,user_id TEXT,building TEXT,frequency TEXT,send_time TEXT,weekday INTEGER,enabled INTEGER,created_at TEXT);
            CREATE TABLE report_dispatches(subscription_id INTEGER,event_id TEXT);
            CREATE TABLE report_waiting(subscription_id INTEGER);
            CREATE TABLE max_outbox(event_id TEXT,delivered_at TEXT);
            INSERT INTO settings VALUES('max_token','secret');
            INSERT INTO rooms VALUES(1,'School',1);
            INSERT INTO max_users VALUES('123','A','Person','aperson');").unwrap();
        conn
    }

    #[tokio::test]
    async fn creates_expanded_subscription_and_validates_dependencies() {
        let conn = db();
        let input =
            json!({"user_id":"123","building":"School","frequency":"weekly","send_time":"09:30"});
        let result = create(&conn, &input).unwrap();
        assert_eq!(result.status(), StatusCode::CREATED);
        let body = to_bytes(result.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["recipient"], "A Person");
        assert_eq!(value["weekday"], 0);
        assert_eq!(create(&conn, &json!({"user_id":"123","building":"School","frequency":"weekly","send_time":"25:00"})).unwrap().status(), StatusCode::UNPROCESSABLE_ENTITY);
        conn.execute("DELETE FROM settings WHERE key='max_token'", [])
            .unwrap();
        assert_eq!(
            create(&conn, &input).unwrap().status(),
            StatusCode::CONFLICT
        );
    }

    #[test]
    fn disable_cleans_waiting_and_delete_removes_schedule() {
        let conn = db();
        conn.execute("INSERT INTO report_subscriptions(user_id,building,frequency,send_time,weekday,enabled,created_at) VALUES('123','School','daily','08:00',0,1,'now')", []).unwrap();
        conn.execute("INSERT INTO report_waiting(subscription_id) VALUES(1)", [])
            .unwrap();
        let changed = change(&conn, "1", Some(&json!({"enabled":false}))).unwrap();
        assert_eq!(changed.status(), StatusCode::OK);
        let waiting: i64 = conn
            .query_row("SELECT COUNT(*) FROM report_waiting", [], |r| r.get(0))
            .unwrap();
        assert_eq!(waiting, 0);
        assert_eq!(change(&conn, "1", None).unwrap().status(), StatusCode::OK);
        assert_eq!(
            change(&conn, "1", None).unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }
}
