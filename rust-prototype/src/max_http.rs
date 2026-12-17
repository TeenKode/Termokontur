//! MAX platform API and webhook routes for the offline HTTP prototype.
use super::*;
use axum::{
    body::Bytes,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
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
    let db_path = state.path.clone();
    let (
        token,
        mode,
        configured_url,
        poll_last_success_at,
        poll_last_error,
        heartbeat,
        undelivered,
        repeatedly_failed,
        ready,
        stalled_events,
        permanently_failed,
        parked_other_bots,
    ) = tokio::task::spawn_blocking(move || -> Result<_, Box<dyn Error + Send + Sync>> {
        let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::from_secs(15))?;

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

        Ok((
            token,
            mode,
            get_setting(&conn,"max_webhook_url").unwrap_or_default(),
            poll_last_success_at,
            poll_last_error,
            heartbeat,
            undelivered,
            repeatedly_failed,
            ready,
            stalled_events,
            permanently_failed,
            parked_other_bots,
        ))
    })
    .await??;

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
    let mut webhook_registered: Option<bool> = None;
    let mut webhook_check_error = false;
    let mut polling_blocked_by_webhook = false;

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
            webhook_check_error = true;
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
                            webhook_check_error = false;
                            polling_blocked_by_webhook = mode == "polling" && !subs.is_empty();
                            webhook_registered = Some(!configured_url.is_empty() && subs.iter()
                                .any(|sub| sub["url"].as_str()==Some(&configured_url)));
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
    let db_path = state.path.clone();
    let uid_check = user_id.clone();
    let precheck = tokio::task::spawn_blocking(move || -> Result<Result<String, Response>, Box<dyn Error + Send + Sync>> {
        let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::from_secs(15))?;
        let exists: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM max_users WHERE user_id = ?",
                params![uid_check],
                |r| Ok(r.get::<_, i64>(0)? > 0),
            )
            .unwrap_or(false);
        if !exists {
            return Ok(Err(error(StatusCode::NOT_FOUND, "User not found")));
        }
        match get_setting(&conn, "max_token") {
            Some(t) if !t.is_empty() => Ok(Ok(t)),
            _ => Ok(Err(error(StatusCode::CONFLICT, "MAX token not configured"))),
        }
    })
    .await??;

    let max_token = match precheck {
        Ok(t) => t,
        Err(resp) => return Ok(resp),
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

    let first_name = user_data["first_name"].as_str().unwrap_or("").to_owned();
    let last_name = user_data["last_name"].as_str().unwrap_or("").to_owned();
    let username = user_data["username"].as_str().unwrap_or("").to_owned();

    let db_path = state.path.clone();
    let uid_upd = user_id.clone();
    let first_upd = first_name.clone();
    let last_upd = last_name.clone();
    let user_upd = username.clone();
    tokio::task::spawn_blocking(move || -> Result<(), Box<dyn Error + Send + Sync>> {
        let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.busy_timeout(Duration::from_secs(15))?;
        conn.execute(
            "UPDATE max_users SET first_name = ?, last_name = ?, username = ?, seen_at = datetime('now') WHERE user_id = ?",
            params![first_upd, last_upd, user_upd, uid_upd],
        )?;
        Ok(())
    })
    .await??;

    let updated = json!({
        "user_id": user_id,
        "first_name": first_name,
        "last_name": last_name,
        "username": username,
    });

    Ok(no_store(updated))
}

const MAX_API: &str = "https://platform-api2.max.ru";
type MaxResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(PartialEq)]
struct MaxConfig {
    token: String,
    mode: String,
    url: String,
    generation: String,
    bot: String,
}

impl MaxConfig {
    fn read(conn: &Connection) -> Self {
        Self {
            token: get_setting(conn,"max_token").unwrap_or_default(),
            mode: get_setting(conn,"max_mode").unwrap_or_else(|| "polling".to_owned()),
            url: get_setting(conn,"max_webhook_url").unwrap_or_default(),
            generation: get_state(conn,"max_generation").unwrap_or_default(),
            bot: get_state(conn,"max_bot_id").unwrap_or_default(),
        }
    }

    async fn load(path: PathBuf) -> MaxResult<Self> {
        tokio::task::spawn_blocking(move || -> MaxResult<Self> {
            let conn = Connection::open_with_flags(path,OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            conn.busy_timeout(Duration::from_secs(15))?;
            conn.execute_batch("BEGIN")?;
            Ok(Self::read(&conn))
        }).await?
    }

    async fn save(self, path: PathBuf, apply: impl FnOnce(&Connection) -> MaxResult<Value> + Send + 'static) -> MaxResult<Response> {
        tokio::task::spawn_blocking(move || {
            let mut conn = Connection::open_with_flags(path,OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            conn.busy_timeout(Duration::from_secs(15))?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if Self::read(&tx) != self {
                return Ok(error(StatusCode::CONFLICT,"Настройки MAX изменились. Повторите операцию."));
            }
            let result = apply(&tx)?;
            tx.commit()?;
            Ok(no_store(result))
        }).await?
    }
}

fn store_state(conn: &Connection, name: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute("INSERT INTO app_state(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [name,value])?;
    Ok(())
}

fn verified_bot_id(body: &Value) -> Option<String> {
    if body["is_bot"] != true { return None; }
    let id = &body["user_id"];
    id.as_u64().or_else(|| id.as_str()?.parse().ok()).filter(|v| *v>0).map(|v| v.to_string())
}

async fn identify(client: &reqwest::Client, base: &str, token: &str) -> Result<String,Response> {
    let response = client.get(format!("{base}/me")).header("Authorization",token).send().await
        .map_err(|_| error(StatusCode::SERVICE_UNAVAILABLE,"Нет связи с MAX"))?;
    if matches!(response.status(), StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED) {
        return Err(error(StatusCode::UNPROCESSABLE_ENTITY,"MAX не принял токен бота"));
    }
    let body = max_response(response).await?;
    verified_bot_id(&body).ok_or_else(|| error(StatusCode::BAD_GATEWAY,"MAX не подтвердил профиль бота"))
}

async fn max_response(response: reqwest::Response) -> Result<Value,Response> {
    let bad = || error(StatusCode::BAD_GATEWAY,"MAX не подтвердил операцию");
    if !response.status().is_success() { return Err(bad()); }
    response.json().await.map_err(|_| bad())
}

pub(super) async fn set_max_token(state: Snapshot, input: Value) -> MaxResult<Response> {
    set_token_at(state,input,MAX_API).await
}

async fn set_token_at(state: Snapshot, input: Value, base: &str) -> MaxResult<Response> {
    // The panel uses {value: null} to disconnect. Keep the old string alias.
    let token = match input.get("value").or_else(|| input.get("token")) {
        Some(Value::Null) => "",
        Some(Value::String(s)) => s.trim(),
        _ => return Ok(error(StatusCode::UNPROCESSABLE_ENTITY,"Укажите токен MAX")),
    }.to_owned();
    if !token.is_empty() && (token.len()<20 || token.len()>4096 || token.starts_with("REPLACE_WITH_") || !token.bytes().all(|b| b.is_ascii_graphic())) {
        return Ok(error(StatusCode::UNPROCESSABLE_ENTITY,"Неверный формат токена MAX"));
    }
    let current = MaxConfig::load(state.path.clone()).await?;
    if current.mode=="webhook" {
        return Ok(error(StatusCode::CONFLICT,"Сначала отключите webhook MAX, чтобы изменить токен"));
    }
    let bot = if token.is_empty() {
        String::new()
    } else {
        let client = reqwest::Client::builder().timeout(Duration::from_secs(10)).build()?;
        match identify(&client,base,&token).await { Ok(id)=>id, Err(r)=>return Ok(r) }
    };
    let changed = token != current.token || bot != current.bot;
    current.save(state.path,move |tx| {
        if changed {
            if token.is_empty() {
                tx.execute("DELETE FROM settings WHERE key='max_token'",[])?;
            } else {
                set_setting(tx,"max_token",&token)?;
            }
            tx.execute("DELETE FROM settings WHERE key='max_bot_id'",[])?;
            tx.execute("DELETE FROM app_state WHERE key IN ('max_marker','max_poll_last_success_at','max_poll_last_error')",[])?;
            tx.execute("DELETE FROM max_menu_messages",[])?;
            store_state(tx,"max_bot_id",&bot)?;
            store_state(tx,"max_generation",&crate::auth::random_hex(16)?)?;
        }
        Ok(json!({"configured":!token.is_empty(),"ok":true}))
    }).await
}

fn webhook_url(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw) else { return false; };
    if url.scheme()!="https" || url.port_or_known_default()!=Some(443) || !url.username().is_empty()
        || url.password().is_some() || url.query().is_some() || url.fragment().is_some() || url.path()!="/api/max/webhook" {
        return false;
    }
    let Some(host) = url.host_str() else { return false; };
    let host = host.trim_matches(['[',']']).trim_end_matches('.');
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => !ip.is_private() && !ip.is_loopback() && !ip.is_link_local()
            && !ip.is_multicast() && !ip.is_documentation() && ip.octets()[0]!=0 && ip.octets()[0]<240
            && !(ip.octets()[0]==100 && (64..=127).contains(&ip.octets()[1])),
        Ok(std::net::IpAddr::V6(ip)) => (ip.segments()[0] & 0xe000)==0x2000 && !ip.segments().starts_with(&[0x2001,0x0db8]),
        Err(_) => host.contains('.') && !host.ends_with(".local") && !host.ends_with(".internal") && !host.ends_with(".localhost"),
    }
}

pub(super) async fn set_max_webhook(state: Snapshot, input: Value) -> MaxResult<Response> {
    let url = input["url"].as_str().unwrap_or_default().trim();
    if !webhook_url(url) {
        return Ok(error(StatusCode::UNPROCESSABLE_ENTITY,"Укажите публичный HTTPS-адрес вида https://domain.example/api/max/webhook (порт 443)"));
    }
    change_mode(state,Some(url.to_owned()),MAX_API).await
}

pub(super) async fn set_max_polling(state: Snapshot) -> MaxResult<Response> {
    change_mode(state,None,MAX_API).await
}

async fn change_mode(state: Snapshot, target: Option<String>, base: &str) -> MaxResult<Response> {
    let current = MaxConfig::load(state.path.clone()).await?;
    let mut secret = String::new();
    let mut bot = current.bot.clone();
    if target.is_some() || !current.url.is_empty() {
        if current.token.is_empty() {
            return Ok(error(StatusCode::CONFLICT,"Сначала настройте токен MAX"));
        }
        let client = reqwest::Client::builder().timeout(Duration::from_secs(20)).build()?;
        let endpoint = format!("{base}/subscriptions");
        let req = if let Some(url) = target.as_ref() {
            if !current.url.is_empty() && current.url != *url {
                return Ok(error(StatusCode::CONFLICT,"Сначала отключите текущий webhook MAX"));
            }
            if bot.is_empty() {
                bot = match identify(&client,base,&current.token).await { Ok(id)=>id, Err(r)=>return Ok(r) };
            }
            secret = crate::auth::random_hex(24)?;
            client.post(endpoint).json(&json!({"url":url,"secret":secret,
                "update_types":["message_created","bot_started","message_callback"]}))
        } else {
            client.delete(endpoint).query(&[("url",&current.url)])
        };
        let response = match req.header("Authorization",&current.token).send().await {
            Ok(resp)=>resp,
            Err(_)=>return Ok(error(StatusCode::BAD_GATEWAY,"Не удалось изменить подписку MAX")),
        };
        match max_response(response).await {
            Ok(body) if body["success"]==true => {},
            _ => return Ok(error(StatusCode::BAD_GATEWAY,"MAX не подтвердил изменение подписки")),
        }
    }
    current.save(state.path,move |tx| {
        let mode = if target.is_some() {"webhook"} else {"polling"};
        if let Some(url) = target.as_ref() {
            store_state(tx,"max_bot_id",&bot)?;
            set_setting(tx,"max_webhook_url",url)?;
            set_setting(tx,"max_webhook_secret",&secret)?;
        } else {
            tx.execute("DELETE FROM settings WHERE key IN ('max_webhook_url','max_webhook_secret')",[])?;
        }
        set_setting(tx,"max_mode",mode)?;
        store_state(tx,"max_generation",&crate::auth::random_hex(16)?)?;
        Ok(json!({"ok":true,"mode":mode,"max_mode":mode,"url":target}))
    }).await
}

fn json_id_str(val: Option<&Value>) -> Option<String> {
    let v = val?;
    v.as_i64()
        .map(|n| n.to_string())
        .or_else(|| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned))
}

fn webhook_event_key(update: &Value) -> Option<String> {
    let kind = update.get("update_type").and_then(Value::as_str);
    match kind {
        Some("message_created") => {
            let mid = json_id_str(update.pointer("/message/body/mid"))?;
            Some(format!("message:{mid}"))
        }
        Some("message_callback") => {
            let cid = json_id_str(update.pointer("/callback/callback_id"))?;
            Some(format!("callback:{cid}"))
        }
        Some("bot_started") => {
            let uid = json_id_str(update.pointer("/user/user_id"))?;
            let ts = json_id_str(update.get("timestamp"))?;
            Some(format!("start:{uid}:{ts}"))
        }
        _ => json_id_str(update.get("update_id").or_else(|| update.get("id")))
            .map(|id| format!("update:{id}")),
    }
}

/// 6. POST /api/max/webhook
pub(super) async fn webhook(state: Snapshot, headers: HeaderMap, body: Bytes) -> Response {
    if body.len() > 65536 {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }

    let provided = headers
        .get("x-max-bot-api-secret")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let db_path = state.path.clone();

    tokio::task::spawn_blocking(move || -> Response {
        let mut conn = match Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE) {
            Ok(c) => c,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
        let _ = conn.busy_timeout(Duration::from_secs(15));

        let mode = get_setting(&conn, "max_mode").unwrap_or_else(|| "polling".to_owned());
        let secret = get_setting(&conn, "max_webhook_secret").unwrap_or_default();
        if mode != "webhook" || secret.is_empty() || provided.is_empty() || !super::same_secret(&secret, &provided) {
            return error(StatusCode::FORBIDDEN, "Webhook не настроен или неверный секрет");
        }

        let update_json: Value = match serde_json::from_slice::<Value>(&body) {
            Ok(v) if v.is_object() => v,
            _ => return error(StatusCode::UNPROCESSABLE_ENTITY, "Некорректное событие MAX"),
        };

        let bot_id = match get_state(&conn, "max_bot_id") {
            Some(b) if !b.is_empty() => b,
            _ => return error(StatusCode::SERVICE_UNAVAILABLE, "Идентификатор бота MAX пока не подтверждён"),
        };

        let Some(raw_key) = webhook_event_key(&update_json) else {
            return no_store(json!({"ok": true}));
        };

        let event_id = super::firmware_kit::sha256(format!("{bot_id}:{raw_key}").as_bytes());
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let now = super::updates_http::unix_to_iso(now_secs);
        let stale = super::updates_http::unix_to_iso(now_secs - 300);

        let Ok(tx) = conn.transaction_with_behavior(TransactionBehavior::Immediate) else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };

        let Ok(claimed) = tx.execute(
            "INSERT INTO max_inbox(event_id, state, updated_at, bot_scope)
             VALUES (?1, 'processing', ?2, ?3)
             ON CONFLICT(event_id) DO UPDATE SET updated_at=excluded.updated_at
             WHERE state='processing' AND max_inbox.updated_at < ?4",
            params![event_id, now, bot_id, stale],
        ) else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };

        if claimed == 0 {
            let state_val: Option<String> = tx
                .query_row(
                    "SELECT state FROM max_inbox WHERE event_id = ?1",
                    params![event_id],
                    |row| row.get(0),
                )
                .optional()
                .ok()
                .flatten();
            if state_val.as_deref() == Some("processing") {
                return error(StatusCode::SERVICE_UNAVAILABLE, "Событие ещё обрабатывается");
            }
            return no_store(json!({"ok": true}));
        }

        if let Some((uid, reply)) = crate::max_bot::process_update(&tx, &update_json) {
            let trimmed: String = reply.chars().take(4000).collect();
            if tx
                .execute(
                    "INSERT OR IGNORE INTO max_outbox(event_id, user_id, text, attempts, next_retry_at)
                     VALUES (?1, ?2, ?3, 0, ?4)",
                    params![event_id, uid, trimmed, now],
                )
                .is_err()
                || tx
                    .execute(
                        "INSERT OR IGNORE INTO max_outbox_ui(event_id, delivery_mode, notify)
                         VALUES (?1, 'menu', 1)",
                        params![event_id],
                    )
                    .is_err()
            {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        }

        let done_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let done_ts = super::updates_http::unix_to_iso(done_secs);
        if tx
            .execute(
                "UPDATE max_inbox SET state='complete', updated_at=?1 WHERE event_id=?2",
                params![done_ts, event_id],
            )
            .is_err()
            || tx.commit().is_err()
        {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }

        no_store(json!({"ok": true}))
    })
    .await
    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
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
            tls_runtime: None,
        }
    }

    fn init_db(db_path: &Path) -> Connection {
        crate::db_init::initialize(db_path).unwrap();
        Connection::open(db_path).unwrap()
    }

    #[tokio::test]
    async fn test_webhook_validation() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let conn = init_db(&db_path);
        set_setting(&conn, "max_mode", "webhook").unwrap();
        set_setting(&conn, "max_webhook_secret", "my-secret").unwrap();
        conn.execute(
            "INSERT INTO app_state(key, value) VALUES('max_bot_id', 'bot123')
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [],
        )
        .unwrap();
        drop(conn);

        let snap = test_snapshot(db_path.clone());

        // 1. Missing secret in DB -> 403
        let dir2 = tempdir().unwrap();
        let db_path2 = dir2.path().join("test2.db");
        let _conn2 = init_db(&db_path2);
        drop(_conn2);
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

        // 4. Success 200 on legacy update_id payload
        let mut headers = HeaderMap::new();
        headers.insert("X-Max-Bot-Api-Secret", "my-secret".parse().unwrap());
        let resp = webhook(
            snap.clone(),
            headers.clone(),
            Bytes::from(r#"{"update_id": 1, "message": {}}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);

        // 5. Real bot_started event enqueues outbox message and marks inbox complete (deduped on retry)
        let bot_started = Bytes::from(
            r#"{"update_type":"bot_started","timestamp":1700000000,"user":{"user_id":42,"first_name":"Test"}}"#,
        );
        let resp = webhook(snap.clone(), headers.clone(), bot_started.clone()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let dup = webhook(snap.clone(), headers, bot_started).await;
        assert_eq!(dup.status(), StatusCode::OK);

        let conn = Connection::open(&db_path).unwrap();
        let expected_id = super::super::firmware_kit::sha256(b"bot123:start:42:1700000000");
        let (state_val, scope): (String, String) = conn
            .query_row(
                "SELECT state, bot_scope FROM max_inbox WHERE event_id = ?1",
                params![expected_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state_val, "complete");
        assert_eq!(scope, "bot123");
        let outbox_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM max_outbox WHERE event_id = ?1 AND user_id = '42'",
                params![expected_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(outbox_count, 1);
    }

    #[tokio::test]
    async fn test_set_max_polling() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let conn = init_db(&db_path);
        set_setting(&conn, "max_mode", "webhook").unwrap();
        set_setting(&conn, "max_webhook_url", "https://example.com/hook").unwrap();
        set_setting(&conn, "max_webhook_secret", "secret").unwrap();
        drop(conn);

        let snap = test_snapshot(db_path);
        let resp = set_max_polling(snap.clone()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let conn = Connection::open(&snap.path).unwrap();
        assert_eq!(get_setting(&conn,"max_mode").as_deref(),Some("webhook"));
        conn.execute("DELETE FROM settings WHERE key='max_webhook_url'",[]).unwrap();
        let resp = set_max_polling(snap.clone()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(get_setting(&conn, "max_mode").as_deref(), Some("polling"));
        assert!(get_setting(&conn, "max_webhook_url").is_none());
        assert!(get_setting(&conn, "max_webhook_secret").is_none());
    }

    #[tokio::test]
    async fn panel_token_and_webhook_lifecycle_round_trip() {
        use axum::{routing::{get,post},Router};
        const TOKEN: &str = "local-fixture-abc-123456789";
        const URL: &str = "https://school.example/api/max/webhook";
        assert!(webhook_url(URL));
        assert!(!webhook_url("http://school.example/api/max/webhook"));
        assert!(!webhook_url("https://school.example/other"));
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.db");
        let conn = init_db(&path);
        let snap = test_snapshot(path);
        let mock = Router::new()
            .route("/me",get(|headers: HeaderMap| async move {
                assert_eq!(headers[header::AUTHORIZATION],TOKEN);
                Json(json!({"user_id":123,"is_bot":true}))
            }))
            .route("/subscriptions",post(|Json(input):Json<Value>| async move {
                assert_eq!(input["url"],URL);
                assert!(input["secret"].as_str().unwrap().len()>=32);
                assert_eq!(input["update_types"].as_array().unwrap().len(),3);
                Json(json!({"success":true}))
            }).delete(|axum::extract::Query(q):axum::extract::Query<HashMap<String,String>>| async move {
                Json(json!({"success":q["url"]==URL}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}",listener.local_addr().unwrap());
        let server=tokio::spawn(async move {axum::serve(listener,mock).await.unwrap();});
        let response = set_token_at(snap.clone(),json!({"value":TOKEN}),&base).await.unwrap();
        assert_eq!(response.status(),StatusCode::OK);
        assert_eq!(get_state(&conn,"max_bot_id").as_deref(),Some("123"));
        let response = change_mode(snap.clone(),Some(URL.into()),&base).await.unwrap();
        assert_eq!(response.status(),StatusCode::OK);
        assert_eq!(get_setting(&conn,"max_mode").as_deref(),Some("webhook"));
        let response = set_token_at(snap.clone(),json!({"value":null}),&base).await.unwrap();
        assert_eq!(response.status(),StatusCode::CONFLICT);
        set_setting(&conn,"max_webhook_url","https://old.example/api/max/webhook").unwrap();
        let response = change_mode(snap.clone(),None,&base).await.unwrap();
        assert_eq!(response.status(),StatusCode::BAD_GATEWAY);
        assert_eq!(get_setting(&conn,"max_mode").as_deref(),Some("webhook"));
        set_setting(&conn,"max_webhook_url",URL).unwrap();
        let response = change_mode(snap.clone(),None,&base).await.unwrap();
        assert_eq!(response.status(),StatusCode::OK);
        assert_eq!(get_setting(&conn,"max_mode").as_deref(),Some("polling"));
        let response = set_token_at(snap,json!({"value":null}),&base).await.unwrap();
        assert_eq!(response.status(),StatusCode::OK);
        assert!(get_setting(&conn,"max_token").is_none());
        assert!(get_state(&conn,"max_bot_id").is_none());
        server.abort();
    }

    #[tokio::test]
    async fn test_diagnostics_without_token() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let conn = init_db(&db_path);
        drop(conn);

        let snap = test_snapshot(db_path);
        let resp = diagnostics(snap).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
}
