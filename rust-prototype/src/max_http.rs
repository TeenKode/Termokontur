//! MAX platform API and webhook routes for the offline HTTP prototype.
use super::*;
use axum::{
    body::Bytes,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

fn no_store(value: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(value)).into_response()
}

fn get_setting(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row(
        "SELECT value FROM settings WHERE key = ?",
        params![key],
        |row| row.get(0),
    )
    .ok()
}

fn set_setting(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO settings(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value],
    )?;
    Ok(())
}

fn increment_generation(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO settings(key, value) VALUES('max_generation', '1') ON CONFLICT(key) DO UPDATE SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT)",
        [],
    )?;
    Ok(())
}

fn get_state(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row(
        "SELECT value FROM app_state WHERE key = ?",
        params![key],
        |row| row.get(0),
    )
    .ok()
    .filter(|s: &String| !s.is_empty())
}

/// 1. GET /api/max/diagnostics
pub(super) async fn diagnostics(state: Snapshot) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let conn = Connection::open_with_flags(&state.path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;

    let token = get_setting(&conn, "max_token").unwrap_or_default();
    let mode = get_setting(&conn, "max_mode").unwrap_or_else(|| "polling".to_owned());
    let poll_last_success_at = get_state(&conn, "max_poll_last_success_at");
    let poll_last_error = get_state(&conn, "max_poll_last_error");
    let heartbeat = get_state(&conn, "max_worker_heartbeat").unwrap_or_default();

    let scope = get_state(&conn, "max_bot_id")
        .or_else(|| {
            if token.is_empty() {
                None
            } else {
                Some("legacy".to_owned())
            }
        })
        .unwrap_or_default();

    let undelivered: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM max_outbox JOIN max_inbox USING(event_id) WHERE delivered_at IS NULL AND bot_scope=? AND NOT EXISTS (SELECT 1 FROM max_delivery_failures f WHERE f.event_id=max_outbox.event_id)",
            params![scope],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let repeatedly_failed: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(CASE WHEN attempts >= 10 THEN 1 ELSE 0 END), 0) FROM max_outbox JOIN max_inbox USING(event_id) WHERE delivered_at IS NULL AND bot_scope=? AND NOT EXISTS (SELECT 1 FROM max_delivery_failures f WHERE f.event_id=max_outbox.event_id)",
            params![scope],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let ready: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM max_outbox JOIN max_inbox USING(event_id) WHERE delivered_at IS NULL AND bot_scope=? AND next_retry_at <= strftime('%Y-%m-%dT%H:%M:%S+00:00','now') AND NOT EXISTS (SELECT 1 FROM max_delivery_failures f WHERE f.event_id=max_outbox.event_id)",
            params![scope],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let stalled_events: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM max_inbox WHERE state='processing' AND updated_at < strftime('%Y-%m-%dT%H:%M:%S+00:00','now','-5 minutes') AND bot_scope=?",
            params![scope],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let permanently_failed: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM max_delivery_failures JOIN max_inbox USING(event_id) WHERE bot_scope=?",
            params![scope],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let parked_other_bots: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM max_outbox o JOIN max_inbox i USING(event_id) WHERE o.delivered_at IS NULL AND i.bot_scope<>? AND NOT EXISTS (SELECT 1 FROM max_delivery_failures f WHERE f.event_id=o.event_id)",
            params![scope],
            |r| r.get(0),
        )
        .unwrap_or(0);

    let mut worker_running = false;
    let mut worker_mode: Option<String> = None;
    let mut worker_last_seen: Option<String> = None;
    if let Some((ts, wmode)) = heartbeat.split_once('|') {
        worker_last_seen = Some(ts.to_owned());
        worker_mode = Some(wmode.to_owned());
        if let Some(last_epoch) = parse_iso_utc_epoch(ts) {
            let now_epoch = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let diff = now_epoch - last_epoch;
            if (-30..120).contains(&diff) {
                worker_running = true;
            }
        }
    }

    let mut token_valid: Option<bool> = None;
    let mut api_check_error = false;
    let mut bot_username: Option<String> = None;
    let mut subscription_count: Option<usize> = None;
    let webhook_registered: Option<bool> = None;
    let webhook_check_error = false;
    let polling_blocked_by_webhook = false;

    if !token.is_empty() {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .build()?;
        match client
            .get("https://platform-api2.max.ru/me")
            .header("Authorization", &token)
            .send()
            .await
        {
            Ok(resp) => {
                if resp.status().is_success() {
                    if let Ok(identity) = resp.json::<Value>().await {
                        if identity.get("is_bot").and_then(Value::as_bool) == Some(true) {
                            token_valid = Some(true);
                            if let Some(u) = identity.get("username").and_then(Value::as_str) {
                                bot_username = Some(u.chars().take(128).collect());
                            }
                        } else {
                            api_check_error = true;
                        }
                    } else {
                        api_check_error = true;
                    }
                } else if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
                    token_valid = Some(false);
                } else {
                    api_check_error = true;
                }
            }
            Err(_) => {
                api_check_error = true;
            }
        }
        if token_valid == Some(true) {
            if let Ok(resp) = client
                .get("https://platform-api2.max.ru/subscriptions")
                .header("Authorization", &token)
                .send()
                .await
            {
                if resp.status().is_success() {
                    if let Ok(body) = resp.json::<Value>().await {
                        if let Some(subs) = body.get("subscriptions").and_then(Value::as_array) {
                            subscription_count = Some(subs.len());
                        }
                    }
                }
            }
        }
    }

    let payload = json!({
        "undelivered": undelivered,
        "repeatedly_failed": repeatedly_failed,
        "ready": ready,
        "stalled_events": stalled_events,
        "permanently_failed": permanently_failed,
        "parked_other_bots": parked_other_bots,
        "mode": mode,
        "token_configured": !token.is_empty(),
        "token_valid": token_valid,
        "api_check_error": api_check_error,
        "bot_username": bot_username,
        "worker_running": worker_running,
        "worker_mode": worker_mode,
        "worker_last_seen": worker_last_seen,
        "webhook_registered": webhook_registered,
        "webhook_check_error": webhook_check_error,
        "polling_blocked_by_webhook": polling_blocked_by_webhook,
        "subscription_count": subscription_count,
        "poll_last_success_at": poll_last_success_at,
        "poll_last_error": poll_last_error,
    });

    Ok(no_store(payload))
}

fn parse_iso_utc_epoch(s: &str) -> Option<i64> {
    let date_part = s.get(0..10)?;
    let time_part = s.get(11..19)?;
    let mut dp = date_part.split('-');
    let y: i64 = dp.next()?.parse().ok()?;
    let m: i64 = dp.next()?.parse().ok()?;
    let d: i64 = dp.next()?.parse().ok()?;
    let mut tp = time_part.split(':');
    let hh: i64 = tp.next()?.parse().ok()?;
    let mm: i64 = tp.next()?.parse().ok()?;
    let ss: i64 = tp.next()?.parse().ok()?;
    // Days since 1970-01-01 using civil_from_days inverse
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = y_adj.div_euclid(400);
    let yoe = y_adj.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + hh * 3600 + mm * 60 + ss)
}

/// 2. POST /api/max/users/{user_id}/refresh
pub(super) async fn refresh_user(state: Snapshot, user_id: String) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let conn = Connection::open_with_flags(&state.path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    
    let exists: bool = conn.query_row(
        "SELECT COUNT(*) FROM max_users WHERE user_id = ?",
        params![user_id],
        |r| Ok(r.get::<_, i64>(0)? > 0),
    ).unwrap_or(false);

    if !exists {
        return Ok(error(StatusCode::NOT_FOUND, "User not found"));
    }

    let max_token = match get_setting(&conn, "max_token") {
        Some(t) if !t.is_empty() => t,
        _ => return Ok(error(StatusCode::CONFLICT, "MAX token not configured")),
    };

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;

    let url = format!("https://platform-api2.max.ru/users/{}", user_id);
    let resp = match client
        .get(&url)
        .header("Authorization", format!("Bearer {max_token}"))
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => {
            return Ok(error(StatusCode::SERVICE_UNAVAILABLE, "Failed to reach MAX API"));
        }
    };

    if !resp.status().is_success() {
        return Ok(error(StatusCode::BAD_GATEWAY, "MAX API error"));
    }

    let user_data: Value = match resp.json().await {
        Ok(v) => v,
        Err(_) => return Ok(error(StatusCode::BAD_GATEWAY, "Invalid JSON from MAX API")),
    };

    let first_name = user_data["first_name"].as_str().unwrap_or("");
    let last_name = user_data["last_name"].as_str().unwrap_or("");
    let username = user_data["username"].as_str().unwrap_or("");

    conn.execute(
        "UPDATE max_users SET first_name = ?, last_name = ?, username = ?, seen_at = datetime('now') WHERE user_id = ?",
        params![first_name, last_name, username, user_id],
    )?;

    let updated = json!({
        "user_id": user_id,
        "first_name": first_name,
        "last_name": last_name,
        "username": username,
    });

    Ok(no_store(updated))
}

/// 3. PUT /api/settings/max-token
pub(super) async fn set_max_token(state: Snapshot, input: Value) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let token = match input["token"].as_str() {
        Some(t) => t.trim(),
        None => return Ok(error(StatusCode::UNPROCESSABLE_ENTITY, "Missing token")),
    };

    if token.len() < 20 || token.starts_with("REPLACE_WITH_") {
        return Ok(error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid token format"));
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;

    let resp = match client
        .get("https://platform-api2.max.ru/me")
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return Ok(error(StatusCode::SERVICE_UNAVAILABLE, "Failed to reach MAX API")),
    };

    if resp.status() == StatusCode::UNAUTHORIZED || resp.status() == StatusCode::FORBIDDEN {
        return Ok(error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid MAX token"));
    }
    if !resp.status().is_success() {
        return Ok(error(StatusCode::BAD_GATEWAY, "MAX API error"));
    }

    let me_data: Value = match resp.json().await {
        Ok(v) => v,
        Err(_) => return Ok(error(StatusCode::BAD_GATEWAY, "Invalid JSON from MAX API")),
    };

    let bot_id = me_data["id"].as_str()
        .or_else(|| me_data["bot_id"].as_str())
        .or_else(|| me_data["user_id"].as_str())
        .unwrap_or("unknown");

    let conn = Connection::open_with_flags(&state.path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    set_setting(&conn, "max_token", token)?;
    set_setting(&conn, "max_bot_id", bot_id)?;
    increment_generation(&conn)?;

    Ok(no_store(json!({"ok": true, "bot_id": bot_id})))
}

/// 4. POST /api/settings/max-webhook
pub(super) async fn set_max_webhook(state: Snapshot, input: Value) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let url = match input["url"].as_str() {
        Some(u) => u.trim(),
        None => return Ok(error(StatusCode::UNPROCESSABLE_ENTITY, "Missing URL")),
    };
    let secret = match input["secret"].as_str() {
        Some(s) => s.trim(),
        None => return Ok(error(StatusCode::UNPROCESSABLE_ENTITY, "Missing secret")),
    };

    if !url.starts_with("https://") || secret.is_empty() {
        return Ok(error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid URL or secret"));
    }

    let conn = Connection::open_with_flags(&state.path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let max_token = match get_setting(&conn, "max_token") {
        Some(t) if !t.is_empty() => t,
        _ => return Ok(error(StatusCode::CONFLICT, "MAX token not configured")),
    };

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;

    let sub_payload = json!({
        "url": url,
        "secret": secret,
    });

    let resp = match client
        .post("https://platform-api2.max.ru/subscriptions")
        .header("Authorization", format!("Bearer {max_token}"))
        .json(&sub_payload)
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return Ok(error(StatusCode::SERVICE_UNAVAILABLE, "Failed to reach MAX API")),
    };

    if !resp.status().is_success() {
        return Ok(error(StatusCode::BAD_GATEWAY, "Failed to register webhook subscription"));
    }

    set_setting(&conn, "max_mode", "webhook")?;
    set_setting(&conn, "max_webhook_url", url)?;
    set_setting(&conn, "max_webhook_secret", secret)?;
    increment_generation(&conn)?;

    Ok(no_store(json!({"ok": true, "mode": "webhook", "url": url})))
}

/// 5. POST /api/settings/max-polling
pub(super) async fn set_max_polling(state: Snapshot) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let conn = Connection::open_with_flags(&state.path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    set_setting(&conn, "max_mode", "polling")?;
    let _ = conn.execute("DELETE FROM settings WHERE key IN ('max_webhook_url', 'max_webhook_secret')", []);
    increment_generation(&conn)?;

    Ok(no_store(json!({"ok": true, "mode": "polling"})))
}

/// 6. POST /api/max/webhook
pub(super) async fn webhook(state: Snapshot, headers: HeaderMap, body: Bytes) -> Response {
    if body.len() > 65536 {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }

    let conn = match Connection::open_with_flags(&state.path, OpenFlags::SQLITE_OPEN_READ_WRITE) {
        Ok(c) => c,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };

    let mode = get_setting(&conn, "max_mode").unwrap_or_else(|| "polling".to_owned());
    let secret = get_setting(&conn, "max_webhook_secret").unwrap_or_default();
    let provided = headers
        .get("x-max-bot-api-secret")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if mode != "webhook" || secret.is_empty() || provided.is_empty() || !super::same_secret(&secret, provided) {
        return error(StatusCode::FORBIDDEN, "Webhook не настроен или неверный секрет");
    }

    if body.len() > 65536 {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "Слишком большой webhook-запрос");
    }

    let update_json: Value = match serde_json::from_slice::<Value>(&body) {
        Ok(v) if v.is_object() => v,
        _ => return error(StatusCode::UNPROCESSABLE_ENTITY, "Некорректное событие MAX"),
    };

    let bot_id = match get_state(&conn, "max_bot_id") {
        Some(b) if !b.is_empty() => b,
        _ => return error(StatusCode::SERVICE_UNAVAILABLE, "Идентификатор бота MAX пока не подтверждён"),
    };

    let update_id = update_json["update_id"].as_i64()
        .or_else(|| update_json["id"].as_i64())
        .unwrap_or_else(|| {
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64
        });

    let payload_str = match serde_json::to_string(&update_json) {
        Ok(s) => s,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };

    let res = conn.execute(
        "INSERT OR IGNORE INTO max_inbox(update_id, bot_id, payload, created_at) VALUES(?1, ?2, ?3, datetime('now'))",
        params![update_id, bot_id, payload_str],
    );

    if res.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    no_store(json!({"ok": true})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);
    impl TestDir {
        fn new(name: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let id = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("tk_max_test_{name}_{}_{id}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn tempdir() -> Result<TestDir, std::io::Error> {
        Ok(TestDir::new("d"))
    }

    fn test_snapshot(path: PathBuf) -> Snapshot {
        Snapshot {
            path,
            secret: Arc::from("test-secret"),
            writable: true,
            failed_logins: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    fn init_db(conn: &Connection) {
        conn.execute("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT)", []).unwrap();
        conn.execute("CREATE TABLE max_outbox (event_id TEXT PRIMARY KEY)", []).unwrap();
        conn.execute("CREATE TABLE max_inbox (update_id INTEGER PRIMARY KEY, bot_id TEXT, payload TEXT, created_at TEXT)", []).unwrap();
    }

    #[tokio::test]
    async fn test_webhook_validation() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let conn = Connection::open(&db_path).unwrap();
        init_db(&conn);
        conn.execute("CREATE TABLE IF NOT EXISTS app_state (key TEXT PRIMARY KEY, value TEXT)", []).unwrap();
        set_setting(&conn, "max_mode", "webhook").unwrap();
        set_setting(&conn, "max_webhook_secret", "my-secret").unwrap();
        conn.execute("INSERT INTO app_state(key, value) VALUES('max_bot_id', 'bot123')", []).unwrap();
        drop(conn);

        let snap = test_snapshot(db_path);

        // 1. Missing secret in DB -> 403
        let dir2 = tempdir().unwrap();
        let db_path2 = dir2.path().join("test2.db");
        let conn2 = Connection::open(&db_path2).unwrap();
        init_db(&conn2);
        drop(conn2);
        let snap2 = test_snapshot(db_path2);
        let resp = webhook(snap2.clone(), HeaderMap::new(), Bytes::from("{}")).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // 2. Forbidden on wrong secret
        let mut headers = HeaderMap::new();
        headers.insert("X-Max-Bot-Api-Secret", "wrong-secret".parse().unwrap());
        let resp = webhook(snap.clone(), headers, Bytes::from("{}")).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // 3. Payload too large (> 65536) with valid secret -> 413
        let mut headers = HeaderMap::new();
        headers.insert("X-Max-Bot-Api-Secret", "my-secret".parse().unwrap());
        let large_body = Bytes::from(vec![b'a'; 65537]);
        let resp = webhook(snap.clone(), headers, large_body).await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // 4. Success 200
        let mut headers = HeaderMap::new();
        headers.insert("X-Max-Bot-Api-Secret", "my-secret".parse().unwrap());
        let resp = webhook(snap.clone(), headers, Bytes::from(r#"{"update_id": 1, "message": {}}"#)).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_set_max_polling() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let conn = Connection::open(&db_path).unwrap();
        init_db(&conn);
        set_setting(&conn, "max_mode", "webhook").unwrap();
        set_setting(&conn, "max_webhook_url", "https://example.com/hook").unwrap();
        set_setting(&conn, "max_webhook_secret", "secret").unwrap();
        drop(conn);

        let snap = test_snapshot(db_path);
        let resp = set_max_polling(snap.clone()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let conn = Connection::open(&snap.path).unwrap();
        assert_eq!(get_setting(&conn, "max_mode").as_deref(), Some("polling"));
        assert!(get_setting(&conn, "max_webhook_url").is_none());
        assert!(get_setting(&conn, "max_webhook_secret").is_none());
    }

    #[tokio::test]
    async fn test_diagnostics_without_token() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let conn = Connection::open(&db_path).unwrap();
        init_db(&conn);
        drop(conn);

        let snap = test_snapshot(db_path);
        let resp = diagnostics(snap).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
}
