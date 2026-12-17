//! Administrator settings read/write endpoints and ingest-key rotation.
use super::*;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

const ENV_DEFAULTS: [(&str, &str, &str); 12] = [
    ("organization_name", "TERMOKONTUR_ORGANIZATION", "Термоконтур"),
    ("timezone", "TERMOKONTUR_TZ", "UTC"),
    ("stale_hours", "TERMOKONTUR_STALE_HOURS", "26"),
    ("reminders_enabled", "TERMOKONTUR_REMINDERS_ENABLED", "0"),
    ("reminder_time", "TERMOKONTUR_REMINDER_TIME", "09:00"),
    ("reminder_days", "TERMOKONTUR_REMINDER_DAYS", "0,1,2,3,4"),
    (
        "reminder_window_minutes",
        "TERMOKONTUR_REMINDER_WINDOW_MINUTES",
        "120",
    ),
    ("backup_interval_days", "TERMOKONTUR_BACKUP_INTERVAL_DAYS", "1"),
    ("backup_keep", "TERMOKONTUR_BACKUP_KEEP", "30"),
    ("retention_days", "TERMOKONTUR_RETENTION_DAYS", "0"),
    ("alerts_enabled", "TERMOKONTUR_ALERTS_ENABLED", "0"),
    (
        "alert_cooldown_minutes",
        "TERMOKONTUR_ALERT_COOLDOWN_MINUTES",
        "60",
    ),
];

fn is_env_default_key(key: &str) -> bool {
    ENV_DEFAULTS.iter().any(|(name, _, _)| *name == key)
}

pub(super) fn resolve_setting(stored: &HashMap<String, String>, key: &str) -> String {
    if let Some(value) = stored.get(key) {
        return value.clone();
    }
    if let Some((_, env, fallback)) = ENV_DEFAULTS.iter().find(|(name, _, _)| *name == key) {
        return std::env::var(env).unwrap_or_else(|_| (*fallback).to_owned());
    }
    String::new()
}

fn upsert_setting(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO settings(key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [key, value],
    )?;
    Ok(())
}

fn is_valid_hhmm(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' {
        return false;
    }
    if !bytes[0].is_ascii_digit()
        || !bytes[1].is_ascii_digit()
        || !bytes[3].is_ascii_digit()
        || !bytes[4].is_ascii_digit()
    {
        return false;
    }
    let hours = (bytes[0] - b'0') * 10 + (bytes[1] - b'0');
    let minutes = (bytes[3] - b'0') * 10 + (bytes[4] - b'0');
    hours <= 23 && minutes <= 59
}

fn public_value(conn: &Connection) -> Result<Value, Box<dyn Error + Send + Sync>> {
    let mut stmt = conn.prepare("SELECT key, value FROM settings")?;
    let mut stored = HashMap::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let value: String = row.get(1)?;
        stored.insert(key, value);
    }

    let organization_name = resolve_setting(&stored, "organization_name");
    let timezone = local_zone(conn)?;
    let stale_hours: i64 = resolve_setting(&stored, "stale_hours").trim().parse()?;
    let reminders_enabled = resolve_setting(&stored, "reminders_enabled") == "1";
    let reminder_time = resolve_setting(&stored, "reminder_time");
    let reminder_days: Vec<i64> = resolve_setting(&stored, "reminder_days")
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::parse::<i64>)
        .collect::<Result<Vec<_>, _>>()?;
    let reminder_window_minutes: i64 = resolve_setting(&stored, "reminder_window_minutes")
        .trim()
        .parse()?;
    let backup_interval_days: i64 = resolve_setting(&stored, "backup_interval_days")
        .trim()
        .parse()?;
    let backup_keep: i64 = resolve_setting(&stored, "backup_keep").trim().parse()?;
    let retention_days: i64 = resolve_setting(&stored, "retention_days").trim().parse()?;
    let alerts_enabled = resolve_setting(&stored, "alerts_enabled") == "1";
    let alert_cooldown_minutes: i64 = resolve_setting(&stored, "alert_cooldown_minutes")
        .trim()
        .parse()?;

    let max_mode = stored
        .get("max_mode")
        .cloned()
        .unwrap_or_else(|| "polling".to_owned());
    let max_webhook_url = stored
        .get("max_webhook_url")
        .cloned()
        .unwrap_or_default();
    let max_webhook_configured = stored
        .get("max_webhook_secret")
        .is_some_and(|v| !v.is_empty());
    let max_token_configured = stored.get("max_token").is_some_and(|v| !v.is_empty());
    let ingest_key_configured = stored.get("ingest_key").is_some_and(|v| !v.is_empty());

    Ok(json!({
        "organization_name": organization_name,
        "timezone": timezone,
        "stale_hours": stale_hours,
        "reminders_enabled": reminders_enabled,
        "reminder_time": reminder_time,
        "reminder_days": reminder_days,
        "reminder_window_minutes": reminder_window_minutes,
        "backup_interval_days": backup_interval_days,
        "backup_keep": backup_keep,
        "retention_days": retention_days,
        "alerts_enabled": alerts_enabled,
        "alert_cooldown_minutes": alert_cooldown_minutes,
        "max_mode": max_mode,
        "max_webhook_url": max_webhook_url,
        "max_webhook_configured": max_webhook_configured,
        "max_token_configured": max_token_configured,
        "ingest_key_configured": ingest_key_configured,
    }))
}

fn public_json(conn: &Connection) -> Result<Response, Box<dyn Error + Send + Sync>> {
    Ok(Json(public_value(conn)?).into_response())
}

fn opt_int(obj: &Map<String, Value>, key: &str, default: i64) -> Option<i64> {
    match obj.get(key) {
        None => Some(default),
        Some(value) => value.as_i64(),
    }
}

fn opt_bool(obj: &Map<String, Value>, key: &str, default: bool) -> Option<bool> {
    match obj.get(key) {
        None => Some(default),
        Some(value) => value.as_bool(),
    }
}

fn validate_settings(input: &Value) -> Result<Vec<(&'static str, String)>, ()> {
    let obj = input.as_object().ok_or(())?;

    let organization_name = obj
        .get("organization_name")
        .and_then(Value::as_str)
        .ok_or(())?
        .trim();
    if !(1..=100).contains(&organization_name.chars().count()) {
        return Err(());
    }

    let timezone = obj
        .get("timezone")
        .and_then(Value::as_str)
        .ok_or(())?
        .trim();
    if !(1..=64).contains(&timezone.chars().count()) || !super::local_time::is_valid_zone(timezone)
    {
        return Err(());
    }

    let stale_hours = obj.get("stale_hours").and_then(Value::as_i64).ok_or(())?;
    if !(1..=168).contains(&stale_hours) {
        return Err(());
    }

    let reminders_enabled = obj
        .get("reminders_enabled")
        .and_then(Value::as_bool)
        .ok_or(())?;

    let reminder_time = obj
        .get("reminder_time")
        .and_then(Value::as_str)
        .ok_or(())?;
    if !is_valid_hhmm(reminder_time) {
        return Err(());
    }

    let days_arr = obj
        .get("reminder_days")
        .and_then(Value::as_array)
        .ok_or(())?;
    if days_arr.is_empty() {
        return Err(());
    }
    let mut days_set = BTreeSet::new();
    for item in days_arr {
        let day = item.as_i64().ok_or(())?;
        if !(0..=6).contains(&day) {
            return Err(());
        }
        days_set.insert(day);
    }
    let reminder_days = days_set
        .into_iter()
        .map(|d| d.to_string())
        .collect::<Vec<_>>()
        .join(",");

    let reminder_window_minutes = obj
        .get("reminder_window_minutes")
        .and_then(Value::as_i64)
        .ok_or(())?;
    if !(1..=240).contains(&reminder_window_minutes) {
        return Err(());
    }

    let backup_interval_days = opt_int(obj, "backup_interval_days", 1).ok_or(())?;
    if !(0..=30).contains(&backup_interval_days) {
        return Err(());
    }

    let backup_keep = opt_int(obj, "backup_keep", 30).ok_or(())?;
    if !(1..=100).contains(&backup_keep) {
        return Err(());
    }

    let retention_days = opt_int(obj, "retention_days", 0).ok_or(())?;
    if retention_days != 0 && !(30..=3650).contains(&retention_days) {
        return Err(());
    }

    let alerts_enabled = opt_bool(obj, "alerts_enabled", false).ok_or(())?;

    let alert_cooldown_minutes = opt_int(obj, "alert_cooldown_minutes", 60).ok_or(())?;
    if !(5..=1440).contains(&alert_cooldown_minutes) {
        return Err(());
    }

    Ok(vec![
        ("organization_name", organization_name.to_owned()),
        ("timezone", timezone.to_owned()),
        ("stale_hours", stale_hours.to_string()),
        (
            "reminders_enabled",
            if reminders_enabled { "1" } else { "0" }.to_owned(),
        ),
        ("reminder_time", reminder_time.to_owned()),
        ("reminder_days", reminder_days),
        (
            "reminder_window_minutes",
            reminder_window_minutes.to_string(),
        ),
        ("backup_interval_days", backup_interval_days.to_string()),
        ("backup_keep", backup_keep.to_string()),
        ("retention_days", retention_days.to_string()),
        (
            "alerts_enabled",
            if alerts_enabled { "1" } else { "0" }.to_owned(),
        ),
        (
            "alert_cooldown_minutes",
            alert_cooldown_minutes.to_string(),
        ),
    ])
}

pub(super) fn get(
    conn: &Connection,
    _now: i64,
    _query: &HashMap<String, String>,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    public_json(conn)
}

pub(super) fn put(
    conn: &Connection,
    input: &Value,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let Ok(validated) = validate_settings(input) else {
        return Ok(super::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Проверьте название, часовой пояс и параметры расписания",
        ));
    };
    for (key, value) in validated {
        upsert_setting(conn, key, &value)?;
    }
    public_json(conn)
}

pub(super) fn patch(
    conn: &Connection,
    input: &Value,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let Some(obj) = input.as_object() else {
        return Ok(super::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Проверьте поля настроек",
        ));
    };
    let Some(changes) = obj.get("changes").and_then(Value::as_object) else {
        return Ok(super::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Проверьте поля настроек",
        ));
    };
    let Some(expected) = obj.get("expected").and_then(Value::as_object) else {
        return Ok(super::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Проверьте поля настроек",
        ));
    };

    if changes.is_empty()
        || changes.len() != expected.len()
        || !changes
            .keys()
            .all(|k| expected.contains_key(k) && is_env_default_key(k))
    {
        return Ok(super::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Проверьте поля настроек",
        ));
    }

    let current = public_value(conn)?;
    let current_obj = current.as_object().expect("public_value returns object");
    if changes
        .keys()
        .any(|key| current_obj.get(key) != expected.get(key))
    {
        return Ok(super::error(
            StatusCode::CONFLICT,
            "Настройки изменены в другой сессии. Обновите страницу и проверьте значения.",
        ));
    }

    let mut merged = current_obj.clone();
    for (key, value) in changes {
        merged.insert(key.clone(), value.clone());
    }
    let Ok(validated) = validate_settings(&Value::Object(merged)) else {
        return Ok(super::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Проверьте значения настроек",
        ));
    };

    for (key, value) in validated {
        if changes.contains_key(key) {
            upsert_setting(conn, key, &value)?;
        }
    }
    public_json(conn)
}

pub(super) fn rotate_ingest_key(
    conn: &Connection,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let key = super::super::auth::base64url_random(36)?;
    upsert_setting(conn, "ingest_key", &key)?;
    Ok(Json(json!({
        "key": key,
        "warning": "Старый ключ недействителен. Обновите настройки Home Assistant."
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        conn
    }

    async fn json_body(response: Response) -> Value {
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn get_returns_defaults_and_configured_flags() {
        let conn = db();
        let response = get(&conn, 0, &HashMap::new()).unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert_eq!(body["organization_name"], json!("Термоконтур"));
        assert_eq!(body["timezone"], json!("UTC"));
        assert_eq!(body["stale_hours"], json!(26));
        assert_eq!(body["reminders_enabled"], json!(false));
        assert_eq!(body["reminder_time"], json!("09:00"));
        assert_eq!(body["reminder_days"], json!([0, 1, 2, 3, 4]));
        assert_eq!(body["reminder_window_minutes"], json!(120));
        assert_eq!(body["backup_interval_days"], json!(1));
        assert_eq!(body["backup_keep"], json!(30));
        assert_eq!(body["retention_days"], json!(0));
        assert_eq!(body["alerts_enabled"], json!(false));
        assert_eq!(body["alert_cooldown_minutes"], json!(60));
        assert_eq!(body["max_mode"], json!("polling"));
        assert_eq!(body["max_webhook_url"], json!(""));
        assert_eq!(body["max_webhook_configured"], json!(false));
        assert_eq!(body["max_token_configured"], json!(false));
        assert_eq!(body["ingest_key_configured"], json!(false));

        conn.execute_batch(
            "INSERT INTO settings(key, value) VALUES
             ('timezone', 'Bad/Zone'),
             ('max_mode', 'webhook'),
             ('max_webhook_url', 'https://example.com/hook'),
             ('max_webhook_secret', 'secret_value_1234567890'),
             ('max_token', 'token_value_1234567890'),
             ('ingest_key', 'ingest_value_1234567890');",
        )
        .unwrap();
        let body = json_body(get(&conn, 0, &HashMap::new()).unwrap()).await;
        assert_eq!(body["timezone"], json!("UTC"));
        assert_eq!(body["max_mode"], json!("webhook"));
        assert_eq!(body["max_webhook_url"], json!("https://example.com/hook"));
        assert_eq!(body["max_webhook_configured"], json!(true));
        assert_eq!(body["max_token_configured"], json!(true));
        assert_eq!(body["ingest_key_configured"], json!(true));
    }

    #[tokio::test]
    async fn put_validates_and_persists_settings() {
        let conn = db();
        let response = put(
            &conn,
            &json!({
                "organization_name": "  Лицей 1  ",
                "timezone": " UTC ",
                "stale_hours": 12,
                "reminders_enabled": true,
                "reminder_time": "08:30",
                "reminder_days": [4, 0, 2, 0],
                "reminder_window_minutes": 45
            }),
        )
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert_eq!(body["organization_name"], json!("Лицей 1"));
        assert_eq!(body["timezone"], json!("UTC"));
        assert_eq!(body["stale_hours"], json!(12));
        assert_eq!(body["reminders_enabled"], json!(true));
        assert_eq!(body["reminder_time"], json!("08:30"));
        assert_eq!(body["reminder_days"], json!([0, 2, 4]));
        assert_eq!(body["reminder_window_minutes"], json!(45));
        assert_eq!(body["backup_interval_days"], json!(1));
        assert_eq!(body["backup_keep"], json!(30));
        assert_eq!(body["retention_days"], json!(0));
        assert_eq!(body["alerts_enabled"], json!(false));
        assert_eq!(body["alert_cooldown_minutes"], json!(60));

        for bad_payload in [
            json!({
                "organization_name": "   ",
                "timezone": "UTC",
                "stale_hours": 12,
                "reminders_enabled": true,
                "reminder_time": "08:30",
                "reminder_days": [0],
                "reminder_window_minutes": 45
            }),
            json!({
                "organization_name": "Школа",
                "timezone": "Mars/Phobos",
                "stale_hours": 12,
                "reminders_enabled": true,
                "reminder_time": "08:30",
                "reminder_days": [0],
                "reminder_window_minutes": 45
            }),
            json!({
                "organization_name": "Школа",
                "timezone": "UTC",
                "stale_hours": 12,
                "reminders_enabled": true,
                "reminder_time": "24:00",
                "reminder_days": [0],
                "reminder_window_minutes": 45
            }),
            json!({
                "organization_name": "Школа",
                "timezone": "UTC",
                "stale_hours": 12,
                "reminders_enabled": true,
                "reminder_time": "08:30",
                "reminder_days": [7],
                "reminder_window_minutes": 45
            }),
            json!({
                "organization_name": "Школа",
                "timezone": "UTC",
                "stale_hours": 12,
                "reminders_enabled": true,
                "reminder_time": "08:30",
                "reminder_days": [0],
                "reminder_window_minutes": 45,
                "retention_days": 15
            }),
        ] {
            let err_resp = put(&conn, &bad_payload).unwrap();
            assert_eq!(err_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
            let err_body = json_body(err_resp).await;
            assert_eq!(
                err_body["detail"],
                json!("Проверьте название, часовой пояс и параметры расписания")
            );
        }
    }

    #[tokio::test]
    async fn patch_updates_checks_conflicts_and_validates() {
        let conn = db();

        // Successful partial update
        let ok_resp = patch(
            &conn,
            &json!({
                "changes": {"stale_hours": 48, "alerts_enabled": true},
                "expected": {"stale_hours": 26, "alerts_enabled": false}
            }),
        )
        .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let ok_body = json_body(ok_resp).await;
        assert_eq!(ok_body["stale_hours"], json!(48));
        assert_eq!(ok_body["alerts_enabled"], json!(true));
        assert_eq!(ok_body["organization_name"], json!("Термоконтур"));

        // 409 conflict when expected doesn't match current
        let conflict_resp = patch(
            &conn,
            &json!({
                "changes": {"stale_hours": 10},
                "expected": {"stale_hours": 26}
            }),
        )
        .unwrap();
        assert_eq!(conflict_resp.status(), StatusCode::CONFLICT);
        let conflict_body = json_body(conflict_resp).await;
        assert_eq!(
            conflict_body["detail"],
            json!("Настройки изменены в другой сессии. Обновите страницу и проверьте значения.")
        );

        // 422 bad field sets / unknown keys
        for bad_fields in [
            json!({"changes": {}, "expected": {}}),
            json!({"changes": {"stale_hours": 10}, "expected": {"backup_keep": 30}}),
            json!({"changes": {"ingest_key": "abc"}, "expected": {"ingest_key": ""}}),
        ] {
            let resp = patch(&conn, &bad_fields).unwrap();
            assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(json_body(resp).await["detail"], json!("Проверьте поля настроек"));
        }

        // 422 invalid value
        let bad_val = patch(
            &conn,
            &json!({
                "changes": {"stale_hours": 0},
                "expected": {"stale_hours": 48}
            }),
        )
        .unwrap();
        assert_eq!(bad_val.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            json_body(bad_val).await["detail"],
            json!("Проверьте значения настроек")
        );
    }

    #[tokio::test]
    async fn rotate_ingest_key_persists_new_key() {
        let conn = db();
        let resp1 = rotate_ingest_key(&conn).unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
        let body1 = json_body(resp1).await;
        let key1 = body1["key"].as_str().unwrap().to_owned();
        assert!(!key1.is_empty());
        assert_eq!(
            body1["warning"],
            json!("Старый ключ недействителен. Обновите настройки Home Assistant.")
        );

        let get_body = json_body(get(&conn, 0, &HashMap::new()).unwrap()).await;
        assert_eq!(get_body["ingest_key_configured"], json!(true));

        let stored: String = conn
            .query_row("SELECT value FROM settings WHERE key='ingest_key'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(stored, key1);

        let resp2 = rotate_ingest_key(&conn).unwrap();
        let body2 = json_body(resp2).await;
        let key2 = body2["key"].as_str().unwrap();
        assert_ne!(key1, key2);
    }
}
