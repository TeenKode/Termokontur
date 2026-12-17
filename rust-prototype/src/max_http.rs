//! MAX platform API and webhook routes for the offline HTTP prototype.
use super::*;
use crate::max_bot::EnqueueOutcome;
use crate::max_ui::{self, ConnectionError};
use axum::{
    body::Bytes,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

fn no_store(value: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(value)).into_response()
}

fn set_setting(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO settings(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// 1. GET /api/max/diagnostics
pub(super) async fn diagnostics(state: Snapshot) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let db_path = state.path.clone();
    let (
        active,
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

        let active = max_ui::current_connection(&conn)?;
        let scope = active.scope();
        let poll_last_success_at = max_ui::get_state(&conn, "max_poll_last_success_at");
        let poll_last_error = max_ui::get_state(&conn, "max_poll_last_error");
        let heartbeat = max_ui::get_state(&conn, "max_worker_heartbeat").unwrap_or_default();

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
            active,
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
        if let Some(last_epoch) = max_ui::parse_iso_utc_epoch(ts) {
            let diff = max_ui::utc_now_secs() - last_epoch;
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

    if !active.token.is_empty() {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .build()?;
        match client
            .get("https://platform-api2.max.ru/me")
            .header("Authorization", &active.token)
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
            match client
                .get("https://platform-api2.max.ru/subscriptions")
                .header("Authorization", &active.token)
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    if let Some(subs) = resp
                        .json::<Value>()
                        .await
                        .ok()
                        .and_then(|body| body.get("subscriptions").and_then(Value::as_array).cloned())
                    {
                        subscription_count = Some(subs.len());
                        if active.mode == "polling" {
                            polling_blocked_by_webhook = !subs.is_empty();
                        } else {
                            webhook_registered = Some(subs.iter().any(|item| {
                                item.get("url").and_then(Value::as_str)
                                    == Some(active.webhook_url.as_str())
                            }));
                        }
                    } else {
                        webhook_check_error = true;
                    }
                }
                _ => {
                    webhook_check_error = true;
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
        "mode": active.mode,
        "token_configured": !active.token.is_empty(),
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

/// 2. POST /api/max/users/{user_id}/refresh
pub(super) async fn refresh_user(
    state: Snapshot,
    user_id: String,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    if user_id.is_empty()
        || user_id.len() > 64
        || !user_id.bytes().all(|b| b.is_ascii_digit())
    {
        return Ok(error(StatusCode::NOT_FOUND, "Пользователь MAX не найден"));
    }

    let db_path = state.path.clone();
    let uid_check = user_id.clone();
    let precheck = tokio::task::spawn_blocking(
        move || -> Result<Result<(max_ui::ActiveConnection, String), Response>, Box<dyn Error + Send + Sync>> {
            let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            conn.busy_timeout(Duration::from_secs(15))?;
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM max_users WHERE user_id=?1)
                     OR EXISTS(SELECT 1 FROM max_bindings b JOIN rooms r ON r.id=b.room_id WHERE b.user_id=?1)",
                    params![uid_check],
                    |r| r.get(0),
                )
                .unwrap_or(false);
            if !exists {
                return Ok(Err(error(
                    StatusCode::NOT_FOUND,
                    "Пользователь MAX не найден",
                )));
            }
            let active = max_ui::current_connection(&conn)?;
            let chat_id: Option<String> = conn
                .query_row(
                    "SELECT ui.chat_id
                     FROM max_outbox o
                     JOIN max_outbox_ui ui ON ui.event_id=o.event_id
                     JOIN max_inbox i ON i.event_id=o.event_id
                     WHERE o.user_id=?1 AND i.bot_scope=?2 AND ui.chat_id IS NOT NULL
                     ORDER BY o.rowid DESC LIMIT 1",
                    params![uid_check, active.scope()],
                    |r| r.get(0),
                )
                .optional()?
                .filter(|s: &String| !s.is_empty());
            let Some(cid) = chat_id else {
                return Ok(Err(error(
                    StatusCode::CONFLICT,
                    "Нет ID диалога. Попросите сотрудника отправить боту /start, затем обновите список.",
                )));
            };
            if active.token.is_empty() {
                return Ok(Err(error(
                    StatusCode::CONFLICT,
                    "Сначала настройте токен MAX",
                )));
            }
            Ok(Ok((active, cid)))
        },
    )
    .await??;

    let (expected, chat_id) = match precheck {
        Ok(pair) => pair,
        Err(resp) => return Ok(resp),
    };

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()?;
    let url = format!("https://platform-api2.max.ru/chats/{chat_id}");
    let resp = match client
        .get(&url)
        .header("Authorization", &expected.token)
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        _ => {
            return Ok(error(
                StatusCode::BAD_GATEWAY,
                "Не удалось получить профиль из MAX. Повторите позже.",
            ));
        }
    };

    let Ok(chat) = resp.json::<Value>().await else {
        return Ok(error(
            StatusCode::BAD_GATEWAY,
            "Не удалось получить профиль из MAX. Повторите позже.",
        ));
    };
    if chat.get("type").and_then(Value::as_str) != Some("dialog") {
        return Ok(error(
            StatusCode::BAD_GATEWAY,
            "MAX не вернул данные личного диалога",
        ));
    }
    let Some(profile) = chat.get("dialog_with_user").filter(|v| v.is_object()) else {
        return Ok(error(
            StatusCode::BAD_GATEWAY,
            "MAX не подтвердил профиль выбранного пользователя",
        ));
    };
    if profile.get("is_bot").and_then(Value::as_bool) == Some(true)
        || max_ui::json_id_str(profile.get("user_id")).as_deref() != Some(user_id.as_str())
    {
        return Ok(error(
            StatusCode::BAD_GATEWAY,
            "MAX не подтвердил профиль выбранного пользователя",
        ));
    }
    let has_name = ["first_name", "last_name", "name", "username"].iter().any(|k| {
        profile
            .get(*k)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    });
    if !has_name {
        return Ok(error(
            StatusCode::CONFLICT,
            "MAX не передал имя пользователя. Попросите его проверить профиль.",
        ));
    }

    let db_path = state.path.clone();
    let uid_upd = user_id.clone();
    let profile_clone = profile.clone();
    let stored_profile = tokio::task::spawn_blocking(
        move || -> Result<Result<Value, Response>, Box<dyn Error + Send + Sync>> {
            let mut conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            conn.busy_timeout(Duration::from_secs(15))?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            match max_ui::require_current(&tx, &expected) {
                Ok(_) => {}
                Err(max_ui::ConnectionError::Changed) => return Ok(Err(error(
                    StatusCode::CONFLICT, "Подключение MAX изменилось. Повторите запрос.",
                ))),
                Err(err) => return Err(Box::new(err)),
            }
            max_ui::save_profile(&tx, &uid_upd, &profile_clone, false)?;
            tx.commit()?;
            let (first, last, username, seen_at): (String, String, String, Option<String>) = conn
                .query_row(
                    "SELECT first_name, last_name, username, seen_at FROM max_users WHERE user_id=?1",
                    [&uid_upd],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, Some(r.get(3)?))),
                )
                .optional()?
                .unwrap_or_else(|| (String::new(), String::new(), String::new(), None));
            let mut stmt = conn.prepare(
                "SELECT r.id,r.building,r.name,r.active FROM max_bindings b
                 JOIN rooms r ON r.id=b.room_id WHERE b.user_id=?1
                 ORDER BY r.building COLLATE NOCASE, r.name COLLATE NOCASE, r.id",
            )?;
            let rooms: Vec<Value> = stmt
                .query_map([&uid_upd], |r| {
                    Ok(json!({
                        "id": r.get::<_, i64>(0)?,
                        "building": r.get::<_, String>(1)?,
                        "name": r.get::<_, String>(2)?,
                        "active": r.get::<_, bool>(3)?,
                    }))
                })?
                .filter_map(|r| r.ok())
                .collect();
            Ok(Ok(json!({
                "user_id": uid_upd,
                "first_name": first,
                "last_name": last,
                "username": username,
                "seen_at": seen_at,
                "rooms": rooms,
            })))
        },
    )
    .await??;

    match stored_profile {
        Ok(profile) => Ok(no_store(json!({"ok": true, "profile": profile}))),
        Err(response) => Ok(response),
    }
}

/// 3. PUT /api/settings/max-token
pub(super) async fn set_max_token(
    state: Snapshot,
    input: Value,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let raw_value = match input.get("value") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim().to_owned();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        Some(_) => {
            return Ok(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Input should be a valid string",
            ))
        }
    };

    if let Some(ref token) = raw_value {
        if !max_ui::valid_secret(token) {
            return Ok(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Ключ должен содержать минимум 20 символов",
            ));
        }
    }

    let configured = raw_value.is_some();
    let db_path = state.path.clone();
    let res = tokio::task::spawn_blocking(move || -> Result<Result<(), Response>, Box<dyn Error + Send + Sync>> {
        let mut conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.busy_timeout(Duration::from_secs(15))?;
        match max_ui::replace_token(&mut conn, raw_value.as_deref()) {
            Ok(()) => Ok(Ok(())),
            Err(ConnectionError::WebhookActive(msg)) => Ok(Err(error(StatusCode::CONFLICT, &msg))),
            Err(err) => Err(Box::new(err)),
        }
    })
    .await??;

    if let Err(resp) = res {
        return Ok(resp);
    }

    Ok(no_store(json!({"configured": configured})))
}

fn is_global_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    let cgnat = a == 100 && (64..=127).contains(&b);
    let ietf = a == 192 && b == 0;
    let bench = a == 198 && (b == 18 || b == 19);
    !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_broadcast()
        && !ip.is_documentation()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !cgnat
        && !ietf
        && !bench
        && a != 0
        && a < 240
}

fn is_global_ipv6(ip: Ipv6Addr) -> bool {
    let seg0 = ip.segments()[0];
    let seg1 = ip.segments()[1];
    let is_global_unicast = (seg0 & 0xe000) == 0x2000;
    let is_doc = seg0 == 0x2001 && seg1 == 0x0db8;
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_global_ipv4(v4);
    }
    is_global_unicast && !is_doc
}

fn validate_max_webhook_url(raw: &str) -> Result<String, Response> {
    let invalid_url = || {
        error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Укажите публичный HTTPS-адрес вида https://domain.example/api/max/webhook (порт 443)",
        )
    };
    let len = raw.chars().count();
    if !(20..=255).contains(&len) {
        return Err(invalid_url());
    }
    let trimmed = raw.trim();
    let Ok(parsed) = reqwest::Url::parse(trimmed) else {
        return Err(invalid_url());
    };
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || parsed.path() != "/api/max/webhook"
        || !matches!(parsed.port(), None | Some(443))
    {
        return Err(invalid_url());
    }
    let Some(host) = parsed.host_str() else {
        return Err(invalid_url());
    };
    let host_unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    if host_unbracketed == "localhost"
        || host_unbracketed.ends_with(".local")
        || host_unbracketed.ends_with(".internal")
    {
        return Err(invalid_url());
    }
    if let Ok(ip) = host_unbracketed.parse::<IpAddr>() {
        let global = match ip {
            IpAddr::V4(v4) => is_global_ipv4(v4),
            IpAddr::V6(v6) => is_global_ipv6(v6),
        };
        if !global {
            return Err(invalid_url());
        }
    }
    Ok(trimmed.to_owned())
}

/// 4. POST /api/settings/max-webhook
pub(super) async fn set_max_webhook(
    state: Snapshot,
    input: Value,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let Some(raw_url) = input.get("url").and_then(Value::as_str) else {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Укажите публичный HTTPS-адрес вида https://domain.example/api/max/webhook (порт 443)",
        ));
    };
    let url = match validate_max_webhook_url(raw_url) {
        Ok(u) => u,
        Err(resp) => return Ok(resp),
    };

    let db_path = state.path.clone();
    let mut active = tokio::task::spawn_blocking(
        move || -> Result<max_ui::ActiveConnection, Box<dyn Error + Send + Sync>> {
            let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            conn.busy_timeout(Duration::from_secs(15))?;
            Ok(max_ui::current_connection(&conn)?)
        },
    )
    .await??;

    if active.token.is_empty() {
        return Ok(error(StatusCode::CONFLICT, "Сначала сохраните токен MAX"));
    }

    let secret = max_ui::random_urlsafe_token(32)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()?;

    if active.bot_id.is_empty() {
        let me_resp = match client
            .get("https://platform-api2.max.ru/me")
            .header("Authorization", &active.token)
            .timeout(Duration::from_secs(8))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                return Ok(error(
                    StatusCode::BAD_GATEWAY,
                    &format!("Не удалось зарегистрировать webhook в MAX: HTTP {}", r.status()),
                ))
            }
            Err(_) => {
                return Ok(error(
                    StatusCode::BAD_GATEWAY,
                    "Не удалось зарегистрировать webhook в MAX: network error",
                ))
            }
        };
        let Ok(identity) = me_resp.json::<Value>().await else {
            return Ok(error(
                StatusCode::BAD_GATEWAY,
                "Не удалось зарегистрировать webhook в MAX: invalid JSON",
            ));
        };
        let db_path = state.path.clone();
        let expected = active.clone();
        let id_res = tokio::task::spawn_blocking(
            move || -> Result<Result<max_ui::ActiveConnection, Response>, Box<dyn Error + Send + Sync>> {
                let mut conn =
                    Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
                conn.busy_timeout(Duration::from_secs(15))?;
                match max_ui::identify_bot(&mut conn, &expected, &identity) {
                    Ok(a) => Ok(Ok(a)),
                    Err(ConnectionError::Changed) => Ok(Err(error(
                        StatusCode::CONFLICT,
                        "Настройки MAX изменились. Повторите операцию.",
                    ))),
                    Err(ConnectionError::InvalidIdentity(msg)) => {
                        Ok(Err(error(StatusCode::BAD_GATEWAY, &format!("Не удалось зарегистрировать webhook в MAX: {msg}"))))
                    }
                    Err(err) => Err(Box::new(err)),
                }
            },
        )
        .await??;
        active = match id_res {
            Ok(a) => a,
            Err(resp) => return Ok(resp),
        };
    }

    let sub_payload = json!({
        "url": url,
        "update_types": ["message_created", "bot_started", "message_callback"],
        "secret": secret,
    });
    let resp = match client
        .post("https://platform-api2.max.ru/subscriptions")
        .header("Authorization", &active.token)
        .json(&sub_payload)
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            return Ok(error(
                StatusCode::BAD_GATEWAY,
                &format!("Не удалось зарегистрировать webhook в MAX: HTTP {}", r.status()),
            ))
        }
        Err(_) => {
            return Ok(error(
                StatusCode::BAD_GATEWAY,
                "Не удалось зарегистрировать webhook в MAX: network error",
            ))
        }
    };
    let sub_body: Value = match resp.json::<Value>().await {
        Ok(v) if v.get("success").and_then(Value::as_bool) == Some(true) => v,
        Ok(v) => {
            let msg = v
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("MAX отклонил подписку");
            return Ok(error(
                StatusCode::BAD_GATEWAY,
                &format!("Не удалось зарегистрировать webhook в MAX: {msg}"),
            ));
        }
        Err(_) => {
            return Ok(error(
                StatusCode::BAD_GATEWAY,
                "Не удалось зарегистрировать webhook в MAX: invalid response",
            ))
        }
    };
    let _ = sub_body;

    let url_owned = url.clone();
    let url_db = url.clone();
    let secret_db = secret;
    let expected = active;
    let db_path = state.path.clone();
    let save_res = tokio::task::spawn_blocking(
        move || -> Result<Result<(), Response>, Box<dyn Error + Send + Sync>> {
            let mut conn =
                Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            conn.busy_timeout(Duration::from_secs(15))?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if matches!(
                max_ui::require_current(&tx, &expected),
                Err(ConnectionError::Changed)
            ) {
                return Ok(Err(error(
                    StatusCode::CONFLICT,
                    "Настройки MAX изменились. Повторите операцию.",
                )));
            }
            set_setting(&tx, "max_mode", "webhook")?;
            set_setting(&tx, "max_webhook_url", &url_db)?;
            set_setting(&tx, "max_webhook_secret", &secret_db)?;
            max_ui::renew_generation(&tx)?;
            tx.commit()?;
            Ok(Ok(()))
        },
    )
    .await??;

    if let Err(resp) = save_res {
        return Ok(resp);
    }

    Ok(no_store(
        json!({"ok": true, "max_mode": "webhook", "url": url_owned}),
    ))
}

/// 5. POST /api/settings/max-polling
pub(super) async fn set_max_polling(state: Snapshot) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let db_path = state.path.clone();
    let active = tokio::task::spawn_blocking(
        move || -> Result<max_ui::ActiveConnection, Box<dyn Error + Send + Sync>> {
            let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            conn.busy_timeout(Duration::from_secs(15))?;
            Ok(max_ui::current_connection(&conn)?)
        },
    )
    .await??;

    if !active.webhook_url.is_empty() {
        if active.token.is_empty() {
            return Ok(error(
                StatusCode::CONFLICT,
                "Отсутствует токен для отмены webhook-подписки",
            ));
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()?;
        let resp = match client
            .delete("https://platform-api2.max.ru/subscriptions")
            .query(&[("url", active.webhook_url.as_str())])
            .header("Authorization", &active.token)
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                return Ok(error(
                    StatusCode::BAD_GATEWAY,
                    &format!("Не удалось отключить подписку MAX: HTTP {}", r.status()),
                ))
            }
            Err(_) => {
                return Ok(error(
                    StatusCode::BAD_GATEWAY,
                    "Не удалось отключить подписку MAX: network error",
                ))
            }
        };
        if resp
            .json::<Value>()
            .await
            .ok()
            .and_then(|v| v.get("success").and_then(Value::as_bool))
            != Some(true)
        {
            return Ok(error(
                StatusCode::BAD_GATEWAY,
                "Не удалось отключить подписку MAX: MAX не подтвердил отмену подписки",
            ));
        }
    }

    let db_path = state.path.clone();
    let expected = active;
    let res = tokio::task::spawn_blocking(
        move || -> Result<Result<(), Response>, Box<dyn Error + Send + Sync>> {
            let mut conn =
                Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            conn.busy_timeout(Duration::from_secs(15))?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if matches!(
                max_ui::require_current(&tx, &expected),
                Err(ConnectionError::Changed)
            ) {
                return Ok(Err(error(
                    StatusCode::CONFLICT,
                    "Настройки MAX изменились. Повторите операцию.",
                )));
            }
            tx.execute(
                "DELETE FROM settings WHERE key IN ('max_webhook_secret', 'max_webhook_url')",
                [],
            )?;
            set_setting(&tx, "max_mode", "polling")?;
            max_ui::renew_generation(&tx)?;
            tx.commit()?;
            Ok(Ok(()))
        },
    )
    .await??;

    if let Err(resp) = res {
        return Ok(resp);
    }

    Ok(no_store(json!({"ok": true, "max_mode": "polling"})))
}

/// 6. POST /api/max/webhook
pub(super) async fn webhook(state: Snapshot, headers: HeaderMap, body: Bytes) -> Response {
    let provided = headers
        .get("x-max-bot-api-secret")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let db_path = state.path.clone();

    tokio::task::spawn_blocking(move || -> Response {
        let mut conn = match Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        {
            Ok(c) => c,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
        let _ = conn.busy_timeout(Duration::from_secs(15));

        let Ok(active) = max_ui::current_connection(&conn) else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        if active.mode != "webhook"
            || active.webhook_secret.is_empty()
            || provided.is_empty()
            || !super::same_secret(&active.webhook_secret, &provided)
        {
            return error(
                StatusCode::FORBIDDEN,
                "Webhook не настроен или неверный секрет",
            );
        }

        if body.len() > 65536 {
            return error(StatusCode::PAYLOAD_TOO_LARGE, "Слишком большой webhook-запрос");
        }

        let update_json: Value = match serde_json::from_slice::<Value>(&body) {
            Ok(v) if v.is_object() => v,
            _ => {
                return error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Некорректное событие MAX",
                )
            }
        };

        if active.bot_id.is_empty() {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Идентификатор бота MAX пока не подтверждён",
            );
        }

        match crate::max_bot::enqueue_update(&mut conn, &update_json, Some(&active)) {
            Ok(EnqueueOutcome::Enqueued | EnqueueOutcome::Duplicate) => {
                no_store(json!({"ok": true}))
            }
            Ok(EnqueueOutcome::ProcessingPending | EnqueueOutcome::ConnectionChanged) => {
                error(StatusCode::SERVICE_UNAVAILABLE, "Событие ещё обрабатывается")
            }
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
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
            let dir = std::env::temp_dir()
                .join(format!("tk_max_test_{name}_{}_{id}", std::process::id()));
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
        max_ui::set_state(&conn, "max_bot_id", "bot123").unwrap();
        drop(conn);

        let snap = test_snapshot(db_path.clone());

        let dir2 = tempdir().unwrap();
        let db_path2 = dir2.path().join("test2.db");
        let _conn2 = init_db(&db_path2);
        drop(_conn2);
        let snap2 = test_snapshot(db_path2);
        let resp = webhook(snap2, HeaderMap::new(), Bytes::from("{}")).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        let mut headers = HeaderMap::new();
        headers.insert("X-Max-Bot-Api-Secret", "wrong-secret".parse().unwrap());
        let resp = webhook(snap.clone(), headers, Bytes::from("{}")).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        let unauth_large = webhook(snap.clone(), HeaderMap::new(), Bytes::from(vec![b'a'; 65537])).await;
        assert_eq!(unauth_large.status(), StatusCode::FORBIDDEN);

        let mut headers = HeaderMap::new();
        headers.insert("X-Max-Bot-Api-Secret", "my-secret".parse().unwrap());
        let large_body = Bytes::from(vec![b'a'; 65537]);
        let resp = webhook(snap.clone(), headers, large_body).await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let mut headers = HeaderMap::new();
        headers.insert("X-Max-Bot-Api-Secret", "my-secret".parse().unwrap());
        let resp = webhook(
            snap.clone(),
            headers.clone(),
            Bytes::from(r#"{"update_id": 1, "message": {}}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);

        let bot_started = Bytes::from(
            r#"{"update_type":"bot_started","timestamp":1700000000,"user":{"user_id":42,"first_name":"Test"}}"#,
        );
        let resp = webhook(snap.clone(), headers.clone(), bot_started.clone()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let dup = webhook(snap.clone(), headers.clone(), bot_started).await;
        assert_eq!(dup.status(), StatusCode::OK);

        let callback_upd = Bytes::from(
            r#"{"update_type":"message_callback","callback":{"callback_id":"cb-1","payload":"tk:send","user":{"user_id":42}},"message":{"body":{"mid":"mid-0"},"recipient":{"chat_type":"dialog","chat_id":777}}}"#,
        );
        let cb_resp = webhook(snap, headers, callback_upd).await;
        assert_eq!(cb_resp.status(), StatusCode::OK);

        let conn = Connection::open(&db_path).unwrap();
        let expected_id = max_ui::sha256_hex(b"bot:bot123:start:42:1700000000");
        let (state_val, scope): (String, String) = conn
            .query_row(
                "SELECT state, bot_scope FROM max_inbox WHERE event_id = ?1",
                params![expected_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state_val, "complete");
        assert_eq!(scope, "bot:bot123");
        let (outbox_count, buttons_json): (i64, String) = conn
            .query_row(
                "SELECT COUNT(*), COALESCE(MAX(ui.buttons_json), '')
                 FROM max_outbox o JOIN max_outbox_ui ui USING(event_id)
                 WHERE o.event_id = ?1 AND o.user_id = '42'",
                params![expected_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(outbox_count, 1);
        assert!(buttons_json.contains("tk:send"));

        let cb_event = max_ui::sha256_hex(b"bot:bot123:callback:cb-1");
        let (cb_id, origin_mid, chat_id): (Option<String>, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT callback_id, origin_mid, chat_id FROM max_outbox_ui WHERE event_id=?1",
                params![cb_event],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(cb_id.as_deref(), Some("cb-1"));
        assert_eq!(origin_mid.as_deref(), Some("mid-0"));
        assert_eq!(chat_id.as_deref(), Some("777"));
    }

    #[tokio::test]
    async fn test_set_max_token_uses_value_and_respects_webhook() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let conn = init_db(&db_path);
        drop(conn);
        let snap = test_snapshot(db_path.clone());

        let short = set_max_token(snap.clone(), json!({"value": "short"}))
            .await
            .unwrap();
        assert_eq!(short.status(), StatusCode::UNPROCESSABLE_ENTITY);

        let ok = set_max_token(
            snap.clone(),
            json!({"value": "valid-secret-token-123456"}),
        )
        .await
        .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let conn = Connection::open(&db_path).unwrap();
        assert_eq!(
            max_ui::get_setting(&conn, "max_token").as_deref(),
            Some("valid-secret-token-123456")
        );
        set_setting(&conn, "max_mode", "webhook").unwrap();
        drop(conn);

        let blocked = set_max_token(snap.clone(), json!({"value": null}))
            .await
            .unwrap();
        assert_eq!(blocked.status(), StatusCode::CONFLICT);

        let conn = Connection::open(&db_path).unwrap();
        set_setting(&conn, "max_mode", "polling").unwrap();
        drop(conn);

        let cleared = set_max_token(snap, json!({"value": null})).await.unwrap();
        assert_eq!(cleared.status(), StatusCode::OK);
        let conn = Connection::open(&db_path).unwrap();
        assert!(max_ui::get_setting(&conn, "max_token").is_none());
    }

    #[tokio::test]
    async fn test_set_max_polling() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let conn = init_db(&db_path);
        set_setting(&conn, "max_mode", "webhook").unwrap();
        drop(conn);

        let snap = test_snapshot(db_path);
        let resp = set_max_polling(snap.clone()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let conn = Connection::open(&snap.path).unwrap();
        assert_eq!(
            max_ui::get_setting(&conn, "max_mode").as_deref(),
            Some("polling")
        );
        assert!(max_ui::get_setting(&conn, "max_webhook_url").is_none());
        assert!(max_ui::get_setting(&conn, "max_webhook_secret").is_none());
    }

    #[tokio::test]
    async fn test_diagnostics_without_token() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let _conn = init_db(&db_path);
        drop(_conn);

        let snap = test_snapshot(db_path);
        let resp = diagnostics(snap).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[test]
    fn test_webhook_url_validation() {
        assert!(validate_max_webhook_url("https://panel.example.ru/api/max/webhook").is_ok());
        assert!(validate_max_webhook_url("https://192.168.1.10/api/max/webhook").is_err());
        assert!(validate_max_webhook_url("https://localhost/api/max/webhook").is_err());
        assert!(validate_max_webhook_url("https://example.com:8443/api/max/webhook").is_err());
        assert!(validate_max_webhook_url("http://example.com/api/max/webhook").is_err());
    }
}
