//! Callback-driven MAX UI state machine and MAX connection identity tracking.
use crate::offline_http::{daily, local_time, updates_http};
use ring::{
    digest::{digest, SHA256},
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    error::Error,
    fmt,
    time::{SystemTime, UNIX_EPOCH},
};

const TEMPERATURES: [f64; 17] = [
    18.0, 18.5, 19.0, 19.5, 20.0, 20.5, 21.0, 21.5, 22.0, 22.5, 23.0, 23.5, 24.0, 24.5, 25.0,
    25.5, 26.0,
];
const PER_PAGE: usize = 20;

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    digest(&SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(crate) fn utc_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) fn unix_to_iso(secs: i64) -> String {
    updates_http::unix_to_iso(secs)
}

pub(crate) fn utc_now_iso() -> String {
    unix_to_iso(utc_now_secs())
}

pub(crate) fn utc_offset_iso(offset_secs: i64) -> String {
    unix_to_iso(utc_now_secs() + offset_secs)
}

pub(crate) fn parse_iso_utc_epoch(s: &str) -> Option<i64> {
    let s = s.trim();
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
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = y_adj.div_euclid(400);
    let yoe = y_adj.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + hh * 3600 + mm * 60 + ss)
}

pub(crate) fn fmt_g(v: f64) -> String {
    let normalized = if v == 0.0 { 0.0 } else { v };
    format!("{normalized}")
}

pub(crate) fn valid_secret(value: &str) -> bool {
    !value.is_empty() && value.chars().count() >= 20 && !value.starts_with("REPLACE_WITH_")
}

pub(crate) fn random_hex(bytes: usize) -> Result<String, Box<dyn Error + Send + Sync>> {
    let mut buf = vec![0u8; bytes];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| "RNG unavailable")?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

pub(crate) fn random_urlsafe_token(bytes: usize) -> Result<String, Box<dyn Error + Send + Sync>> {
    let mut buf = vec![0u8; bytes];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| "RNG unavailable")?;
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes * 4).div_ceil(3));
    for chunk in buf.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(n & 0x3f) as usize] as char);
        }
    }
    Ok(out)
}

pub(crate) fn get_setting(conn: &Connection, key: &str) -> Option<String> {
    if let Ok(val) = conn.query_row("SELECT value FROM settings WHERE key=?1", [key], |r| {
        r.get::<_, String>(0)
    }) {
        return Some(val);
    }
    match key {
        "timezone" => Some(std::env::var("TERMOKONTUR_TZ").unwrap_or_else(|_| "UTC".to_owned())),
        "stale_hours" => {
            Some(std::env::var("TERMOKONTUR_STALE_HOURS").unwrap_or_else(|_| "26".to_owned()))
        }
        "reminders_enabled" => {
            Some(std::env::var("TERMOKONTUR_REMINDERS_ENABLED").unwrap_or_else(|_| "0".to_owned()))
        }
        "alerts_enabled" => {
            Some(std::env::var("TERMOKONTUR_ALERTS_ENABLED").unwrap_or_else(|_| "0".to_owned()))
        }
        "alert_cooldown_minutes" => Some(
            std::env::var("TERMOKONTUR_ALERT_COOLDOWN_MINUTES").unwrap_or_else(|_| "60".to_owned()),
        ),
        _ => None,
    }
}

pub(crate) fn get_state(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM app_state WHERE key=?1", [key], |r| {
        r.get::<_, String>(0)
    })
    .optional()
    .ok()
    .flatten()
    .filter(|s| !s.is_empty())
}

pub(crate) fn set_state(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO app_state(key,value) VALUES(?1,?2)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value],
    )?;
    Ok(())
}

// --- MAX bot identity & connection scoping (port of termokontur/max_connection.py) ---

pub(crate) fn credential_scope(token: &str) -> String {
    if token.is_empty() {
        String::new()
    } else {
        format!("token:{}", sha256_hex(token.as_bytes()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActiveConnection {
    pub token: String,
    pub generation: String,
    pub bot_id: String,
    pub mode: String,
    pub webhook_url: String,
    pub webhook_secret: String,
}

impl ActiveConnection {
    pub(crate) fn scope(&self) -> String {
        if !self.bot_id.is_empty() {
            format!("bot:{}", self.bot_id)
        } else {
            credential_scope(&self.token)
        }
    }
}

#[derive(Debug)]
pub(crate) enum ConnectionError {
    Changed,
    WebhookActive(String),
    InvalidIdentity(String),
    Db(rusqlite::Error),
}

impl fmt::Display for ConnectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Changed => write!(f, "MAX connection changed"),
            Self::WebhookActive(msg) | Self::InvalidIdentity(msg) => write!(f, "{msg}"),
            Self::Db(err) => write!(f, "{err}"),
        }
    }
}

impl Error for ConnectionError {}

impl From<rusqlite::Error> for ConnectionError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Db(err)
    }
}

pub(crate) fn current_connection(conn: &Connection) -> rusqlite::Result<ActiveConnection> {
    let mut stmt = conn.prepare(
        "SELECT key,value FROM settings
         WHERE key IN ('max_token','max_mode','max_webhook_url','max_webhook_secret')
         UNION ALL
         SELECT key,value FROM app_state WHERE key IN ('max_generation','max_bot_id')",
    )?;
    let mut values: HashMap<String, String> = HashMap::new();
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (k, v) = row?;
        values.insert(k, v);
    }
    Ok(ActiveConnection {
        token: values.remove("max_token").unwrap_or_default(),
        generation: values.remove("max_generation").unwrap_or_default(),
        bot_id: values.remove("max_bot_id").unwrap_or_default(),
        mode: values
            .remove("max_mode")
            .unwrap_or_else(|| "polling".to_owned()),
        webhook_url: values.remove("max_webhook_url").unwrap_or_default(),
        webhook_secret: values.remove("max_webhook_secret").unwrap_or_default(),
    })
}

pub(crate) fn require_current(
    conn: &Connection,
    expected: &ActiveConnection,
) -> Result<ActiveConnection, ConnectionError> {
    let active = current_connection(conn)?;
    if active.token != expected.token
        || active.generation != expected.generation
        || (!expected.bot_id.is_empty() && active.bot_id != expected.bot_id)
    {
        return Err(ConnectionError::Changed);
    }
    Ok(active)
}

pub(crate) fn renew_generation(conn: &Connection) -> rusqlite::Result<()> {
    let gen = random_hex(16).map_err(|_| rusqlite::Error::InvalidQuery)?;
    set_state(conn, "max_generation", &gen)
}

pub(crate) fn replace_token(
    conn: &mut Connection,
    token: Option<&str>,
) -> Result<(), ConnectionError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let previous = current_connection(&tx)?;
    if previous.mode == "webhook" {
        return Err(ConnectionError::WebhookActive(
            "Сначала отключите webhook MAX, чтобы изменить токен".to_owned(),
        ));
    }
    if previous.token == token.unwrap_or("") {
        return Ok(());
    }
    match token {
        None => {
            tx.execute("DELETE FROM settings WHERE key='max_token'", [])?;
        }
        Some(t) => {
            tx.execute(
                "INSERT INTO settings(key,value) VALUES('max_token',?1)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![t],
            )?;
        }
    }
    renew_generation(&tx)?;
    for key in [
        "max_bot_id",
        "max_marker",
        "max_poll_last_success_at",
        "max_poll_last_error",
    ] {
        set_state(&tx, key, "")?;
    }
    tx.execute("DELETE FROM max_menu_messages", [])?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn parse_bot_user_id(payload: &Value) -> Option<String> {
    if payload.get("is_bot").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let raw = payload.get("user_id")?;
    let s = raw
        .as_u64()
        .map(|n| n.to_string())
        .or_else(|| {
            raw.as_str()
                .filter(|v| !v.is_empty() && v.len() <= 20 && v.bytes().all(|b| b.is_ascii_digit()))
                .map(str::to_owned)
        })?;
    let parsed: u64 = s.parse().ok()?;
    if parsed == 0 {
        return None;
    }
    Some(parsed.to_string())
}

pub(crate) fn identify_bot(
    conn: &mut Connection,
    expected: &ActiveConnection,
    payload: &Value,
) -> Result<ActiveConnection, ConnectionError> {
    let Some(bot_id) = (!expected.token.is_empty())
        .then(|| parse_bot_user_id(payload))
        .flatten()
    else {
        return Err(ConnectionError::InvalidIdentity(
            "Invalid MAX bot identity".to_owned(),
        ));
    };

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let active = require_current(&tx, expected)?;
    if !active.bot_id.is_empty() {
        if active.bot_id != bot_id {
            return Err(ConnectionError::InvalidIdentity(
                "MAX bot identity changed".to_owned(),
            ));
        }
        return Ok(active);
    }
    let scope = format!("bot:{bot_id}");
    let old_scope = active.scope();
    let digest = sha256_hex(active.token.as_bytes());
    // Older Rust databases saved the first eight bytes of this token digest
    // without a prefix. Only recover rows tied to the verified current token.
    let new_marker_key = format!("max_marker:{scope}");
    for previous_scope in [old_scope.as_str(), &digest[..16]] {
        tx.execute(
            "UPDATE max_inbox SET bot_scope=?1 WHERE bot_scope=?2",
            params![scope, previous_scope],
        )?;
        let old_marker_key = format!("max_marker:{previous_scope}");
        tx.execute(
            "INSERT OR IGNORE INTO app_state(key,value)
             SELECT ?1,value FROM app_state WHERE key=?2 AND value<>''",
            params![new_marker_key, old_marker_key],
        )?;
        tx.execute("DELETE FROM app_state WHERE key=?1", [&old_marker_key])?;
    }
    set_state(&tx, "max_bot_id", &bot_id)?;
    let updated = current_connection(&tx)?;
    tx.commit()?;
    Ok(updated)
}

pub(crate) fn marker(conn: &Connection, expected: &ActiveConnection) -> Option<String> {
    get_state(conn, &format!("max_marker:{}", expected.scope()))
}

pub(crate) fn poll_result(
    conn: &mut Connection,
    expected: &ActiveConnection,
    cursor: Option<&str>,
    error: &str,
) -> Result<(), ConnectionError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    require_current(&tx, expected)?;
    if let Some(c) = cursor {
        set_state(&tx, &format!("max_marker:{}", expected.scope()), c)?;
    }
    if error.is_empty() {
        set_state(&tx, "max_poll_last_success_at", &utc_now_iso())?;
    }
    set_state(&tx, "max_poll_last_error", error)?;
    tx.commit()?;
    Ok(())
}

// --- Common DB helpers for MAX (port of termokontur/db.py + queue_notice) ---

#[derive(Clone, Debug)]
pub(crate) struct BoundRoom {
    pub id: i64,
    pub building: String,
    pub name: String,
    pub min_temp: f64,
    pub max_temp: f64,
}

pub(crate) fn bound_rooms(conn: &Connection, uid: &str) -> Vec<BoundRoom> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT r.id, r.building, r.name, r.min_temp, r.max_temp
         FROM rooms r JOIN max_bindings b ON b.room_id=r.id
         WHERE b.user_id=?1 AND r.active=1 ORDER BY r.building, r.name",
    ) else {
        return Vec::new();
    };
    stmt.query_map([uid], |r| {
        Ok(BoundRoom {
            id: r.get(0)?,
            building: r.get(1)?,
            name: r.get(2)?,
            min_temp: r.get(3)?,
            max_temp: r.get(4)?,
        })
    })
    .ok()
    .into_iter()
    .flatten()
    .filter_map(|r| r.ok())
    .collect()
}

pub(crate) fn json_id_str(val: Option<&Value>) -> Option<String> {
    let v = val?;
    v.as_i64()
        .map(|n| n.to_string())
        .or_else(|| v.as_u64().map(|n| n.to_string()))
        .or_else(|| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned))
}

pub(crate) fn remember_max_user(conn: &Connection, user: &Value) {
    if !user.is_object() || user.get("is_bot").and_then(Value::as_bool) == Some(true) {
        return;
    }
    let Some(uid) = json_id_str(user.get("user_id")) else {
        return;
    };
    if uid.is_empty() || uid.chars().count() > 64 {
        return;
    }
    let _ = save_profile(conn, &uid, user, true);
}

pub(crate) fn save_profile(
    conn: &Connection,
    uid: &str,
    user: &Value,
    update_seen: bool,
) -> rusqlite::Result<()> {
    let profile_field = |key: &str| -> String {
        user.get(key)
            .and_then(Value::as_str)
            .map(|s| s.trim().chars().take(120).collect())
            .unwrap_or_default()
    };
    let mut first = profile_field("first_name");
    let last = profile_field("last_name");
    let username = profile_field("username");
    if first.is_empty() && last.is_empty() {
        first = profile_field("name");
    }
    conn.execute(
        "INSERT INTO max_users(user_id,first_name,last_name,username,seen_at)
         VALUES (?1,?2,?3,?4,?5)
         ON CONFLICT(user_id) DO UPDATE SET
           first_name=COALESCE(NULLIF(excluded.first_name,''),max_users.first_name),
           last_name=COALESCE(NULLIF(excluded.last_name,''),max_users.last_name),
           username=COALESCE(NULLIF(excluded.username,''),max_users.username),
           seen_at=CASE WHEN ?6 THEN excluded.seen_at ELSE max_users.seen_at END",
        params![uid,first,last,username,utc_now_iso(),update_seen],
    )?;
    Ok(())
}

pub(crate) fn bind_code(
    conn: &Connection,
    uid: &str,
    code: &str,
    event_id: Option<&str>,
) -> Option<(i64, String, String)> {
    let normalized = code.trim().to_ascii_uppercase();
    let digest = sha256_hex(normalized.as_bytes());
    let now = utc_now_iso();
    // SAVEPOINT works safely whether called standalone or inside enqueue_update's transaction.
    if conn.execute_batch("SAVEPOINT tk_bind_code").is_err() {
        return None;
    }
    let outcome = (|| -> rusqlite::Result<Option<(i64, String, String)>> {
        if let Some(eid) = event_id.filter(|s| !s.is_empty()) {
            if let Some(prev) = conn
                .query_row(
                    "SELECT r.id, r.building, r.name FROM max_bind_events e
                     JOIN rooms r ON r.id=e.room_id
                     WHERE e.event_id=?1 AND e.user_id=?2",
                    params![eid, uid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
            {
                return Ok(Some(prev));
            }
        }
        let Some((room_id, building, name)) = conn
            .query_row(
                "SELECT p.room_id, r.building, r.name FROM pairing_codes p
                 JOIN rooms r ON r.id=p.room_id
                 WHERE p.digest=?1 AND p.expires_at>?2 AND r.active=1",
                params![digest, now],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
            )
            .optional()?
        else {
            return Ok(None);
        };
        if conn.execute("DELETE FROM pairing_codes WHERE digest=?1", params![digest])? != 1 {
            return Ok(None);
        }
        if conn.execute(
            "INSERT OR IGNORE INTO max_bindings(user_id,room_id) VALUES(?1,?2)",
            params![uid, room_id],
        )? > 0
        {
            conn.execute(
                "INSERT INTO max_binding_periods(user_id,room_id,starts_at) VALUES(?1,?2,?3)",
                params![uid, room_id, now],
            )?;
        }
        if let Some(eid) = event_id.filter(|s| !s.is_empty()) {
            conn.execute(
                "INSERT OR IGNORE INTO max_bind_events(event_id,user_id,room_id,recorded_at) VALUES(?1,?2,?3,?4)",
                params![eid, uid, room_id, now],
            )?;
        }
        Ok(Some((room_id, building, name)))
    })();

    match outcome {
        Ok(res) => {
            let _ = conn.execute_batch("RELEASE SAVEPOINT tk_bind_code");
            res
        }
        Err(_) => {
            let _ = conn.execute_batch("ROLLBACK TO SAVEPOINT tk_bind_code; RELEASE SAVEPOINT tk_bind_code");
            None
        }
    }
}

pub(crate) fn unbind_room(conn: &Connection, uid: &str, room_id: i64) -> bool {
    let changed = conn
        .execute(
            "DELETE FROM max_bindings WHERE user_id=?1 AND room_id=?2",
            params![uid, room_id],
        )
        .unwrap_or(0);
    if changed > 0 {
        let _ = conn.execute(
            "UPDATE max_binding_periods SET ends_at=?1
             WHERE user_id=?2 AND room_id=?3 AND ends_at IS NULL",
            params![utc_now_iso(), uid, room_id],
        );
        true
    } else {
        false
    }
}

pub(crate) fn queue_notice_conn(
    conn: &Connection,
    event_id: &str,
    uid: &str,
    text: &str,
    stamp: &str,
    notify: bool,
) -> rusqlite::Result<bool> {
    let scope = current_connection(conn)?.scope();
    if conn.execute(
        "INSERT OR IGNORE INTO max_inbox(event_id,state,updated_at,bot_scope) VALUES(?1,'complete',?2,?3)",
        params![event_id, stamp, scope],
    )? == 0
    {
        return Ok(false);
    }
    conn.execute(
        "INSERT INTO max_outbox(event_id,user_id,text,next_retry_at) VALUES(?1,?2,?3,?4)",
        params![event_id, uid, text, stamp],
    )?;
    conn.execute(
        "INSERT INTO max_outbox_ui(event_id,delivery_mode,notify) VALUES(?1,'notice',?2)",
        params![event_id, i64::from(notify)],
    )?;
    Ok(true)
}

// --- Interactive UI state machine (port of termokontur/max_ui.py) ---

pub(crate) fn is_valid_temp_number(raw: &str) -> bool {
    parse_temp_shape(raw, 2)
}

pub(crate) fn is_bare_temp_number(raw: &str) -> bool {
    parse_temp_shape(raw, 1)
}

fn parse_temp_shape(raw: &str, max_frac_digits: usize) -> bool {
    let bytes = raw.trim().as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let rest = if bytes[0] == b'+' || bytes[0] == b'-' {
        &bytes[1..]
    } else {
        bytes
    };
    if rest.is_empty() {
        return false;
    }
    let dot_pos = rest.iter().position(|&b| b == b'.' || b == b',');
    match dot_pos {
        None => (1..=2).contains(&rest.len()) && rest.iter().all(|b| b.is_ascii_digit()),
        Some(pos) => {
            let int_part = &rest[..pos];
            let frac_part = &rest[pos + 1..];
            (1..=2).contains(&int_part.len())
                && int_part.iter().all(|b| b.is_ascii_digit())
                && (1..=max_frac_digits).contains(&frac_part.len())
                && frac_part.iter().all(|b| b.is_ascii_digit())
        }
    }
}

pub(crate) fn is_valid_code(raw: &str) -> bool {
    raw.len() == 16 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn today_bounds(conn: &Connection) -> (String, String, String) {
    let now = utc_now_secs();
    let zone = local_time::local_zone(conn).unwrap_or_else(|_| "UTC".to_owned());
    let day = local_time::local_day(&zone, now).unwrap_or_else(|_| "1970-01-01".to_owned());
    let (start, end) = local_time::day_bounds(&zone, now).unwrap_or((now, now + 86400));
    (
        day.replace('-', ""),
        unix_to_iso(start),
        unix_to_iso(end),
    )
}

#[derive(Clone, Debug, Default)]
pub(crate) struct UserSession {
    pub mode: String,
    pub room_id: Option<i64>,
    pub page: i64,
    pub local_day: String,
}

pub(crate) fn get_session(conn: &Connection, uid: &str) -> UserSession {
    conn.query_row(
        "SELECT mode, room_id, page, local_day FROM max_user_sessions WHERE user_id=?1",
        [uid],
        |r| {
            Ok(UserSession {
                mode: r.get(0)?,
                room_id: r.get(1)?,
                page: r.get(2)?,
                local_day: r.get(3)?,
            })
        },
    )
    .optional()
    .ok()
    .flatten()
    .unwrap_or_default()
}

pub(crate) fn set_session(
    conn: &Connection,
    uid: &str,
    mode: &str,
    room_id: Option<i64>,
    page: i64,
) {
    let (day, _, _) = today_bounds(conn);
    let _ = conn.execute(
        "INSERT INTO max_user_sessions(user_id, mode, room_id, page, local_day)
         VALUES(?1,?2,?3,?4,?5)
         ON CONFLICT(user_id) DO UPDATE SET mode=excluded.mode,
             room_id=excluded.room_id, page=excluded.page, local_day=excluded.local_day",
        params![uid, mode, room_id, page, day],
    );
}

fn btn(title: &str, payload: &str) -> Value {
    json!({"type": "callback", "text": title, "payload": payload})
}

pub(crate) fn menu_buttons(conn: &Connection, uid: &str) -> Vec<Vec<Value>> {
    let mut rows = vec![
        vec![btn("Отправить", "tk:send")],
        vec![
            btn("📊 Показания", "tk:today"),
            btn("🏫 Кабинеты", "tk:rooms"),
        ],
    ];
    let s = get_session(conn, uid);
    let (today_day, _, _) = today_bounds(conn);
    if s.local_day != today_day {
        return rows;
    }
    match s.mode.as_str() {
        "send_room" | "change_room" => {
            let rooms = bound_rooms(conn, uid);
            let page = usize::try_from(s.page.max(0)).unwrap_or(0);
            let summary = daily::summary(conn, utc_now_secs(), "").ok();
            let status_by_id: HashMap<i64, Value> = summary
                .as_ref()
                .and_then(|v| v.get("rooms"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|r| r.get("id").and_then(Value::as_i64).map(|id| (id, r.clone())))
                .collect();
            let sign = if s.mode == "send_room" { "s" } else { "c" };
            let start = page.saturating_mul(PER_PAGE);
            let end = (start + PER_PAGE).min(rooms.len());
            if start < rooms.len() {
                for room in &rooms[start..end] {
                    let mut label: String = format!("{} / {}", room.building, room.name)
                        .chars()
                        .take(42)
                        .collect();
                    if let Some(today) = status_by_id.get(&room.id) {
                        if let Some(temp) = today.get("measured_temp").and_then(Value::as_f64) {
                            label.push_str(&format!(" · ✅ {}°", fmt_g(temp)));
                        } else if today.get("daily_status").and_then(Value::as_str)
                            == Some("awaiting")
                        {
                            label.push_str(" · Ожидаем датчик");
                        } else if today.get("expected").and_then(Value::as_bool) == Some(false) {
                            label.push_str(" · По графику свободно");
                        } else {
                            label.push_str(" · ⏳ Не сдано");
                        }
                    } else {
                        label.push_str(" · ⏳ Не сдано");
                    }
                    rows.push(vec![btn(
                        &label,
                        &format!("tk:room:{sign}:{}:{}", room.id, s.local_day),
                    )]);
                }
            }
            let mut navigation = Vec::new();
            if page > 0 {
                navigation.push(btn(
                    "⬅️ Назад",
                    &format!("tk:page:{sign}:{}:{}", page - 1, s.local_day),
                ));
            }
            if rooms.len() > (page + 1).saturating_mul(PER_PAGE) {
                navigation.push(btn(
                    "Далее ➡️",
                    &format!("tk:page:{sign}:{}:{}", page + 1, s.local_day),
                ));
            }
            if !navigation.is_empty() {
                rows.push(navigation);
            }
        }
        "send_value" | "change_value" => {
            if let Some(room_id) = s.room_id {
                let sign = if s.mode == "send_value" { "s" } else { "c" };
                let vals: Vec<Value> = TEMPERATURES
                    .iter()
                    .map(|&v| {
                        let g = fmt_g(v);
                        btn(
                            &format!("{g}°"),
                            &format!("tk:value:{sign}:{room_id}:{}:{g}", s.local_day),
                        )
                    })
                    .collect();
                for chunk in vals.chunks(3) {
                    rows.push(chunk.to_vec());
                }
                rows.push(vec![btn(
                    "⌨️ Ввести вручную",
                    &format!("tk:manual:{sign}:{room_id}:{}", s.local_day),
                )]);
                rows.push(vec![btn(
                    "🏫 Выбрать кабинет",
                    if sign == "s" { "tk:send" } else { "tk:change" },
                )]);
            }
        }
        "send_manual" | "change_manual" | "bind" => {
            rows.push(vec![btn("✖️ Отмена", "tk:home")]);
        }
        _ => {}
    }
    rows
}

pub(crate) fn keyboard(conn: &Connection, uid: &str) -> Value {
    json!([{
        "type": "inline_keyboard",
        "payload": {"buttons": menu_buttons(conn, uid)},
    }])
}

struct CurrentReading {
    id: i64,
    value: f64,
    source: String,
    observed_at: String,
}

fn current_reading(
    conn: &Connection,
    room_id: i64,
    start: &str,
    end: &str,
) -> Option<CurrentReading> {
    conn.query_row(
        "SELECT id, value, source, observed_at FROM readings
         WHERE room_id=?1 AND observed_at>=?2 AND observed_at<?3
         ORDER BY observed_at DESC, id DESC LIMIT 1",
        params![room_id, start, end],
        |r| {
            Ok(CurrentReading {
                id: r.get(0)?,
                value: r.get(1)?,
                source: r.get(2)?,
                observed_at: r.get(3)?,
            })
        },
    )
    .optional()
    .ok()
    .flatten()
}

fn find_bound_room(conn: &Connection, uid: &str, room_id: i64) -> Option<BoundRoom> {
    bound_rooms(conn, uid)
        .into_iter()
        .find(|r| r.id == room_id)
}

fn select_room(conn: &Connection, uid: &str, change: bool) -> String {
    let rooms = bound_rooms(conn, uid);
    if rooms.is_empty() {
        set_session(conn, uid, "bind", None, 0);
        return "🔗 Отправьте код кабинета, полученный у администратора.".to_owned();
    }
    if rooms.len() == 1 {
        return choose_room(conn, uid, rooms[0].id, change);
    }
    set_session(
        conn,
        uid,
        if change { "change_room" } else { "send_room" },
        None,
        0,
    );
    if change {
        "✏️ Выберите кабинет для изменения показания за сегодня:".to_owned()
    } else {
        "🏫 Выберите кабинет для измерения:".to_owned()
    }
}

fn choose_room(conn: &Connection, uid: &str, room_id: i64, change: bool) -> String {
    let Some(room) = find_bound_room(conn, uid, room_id) else {
        set_session(conn, uid, "", None, 0);
        return "⚠️ Кабинет отключён или недоступен. Вернитесь в меню.".to_owned();
    };
    let (_, start, end) = today_bounds(conn);
    let previous = current_reading(conn, room_id, &start, &end);
    let room_label = format!("{} / {}", room.building, room.name);
    let Some(prev) = previous else {
        set_session(conn, uid, "send_value", Some(room_id), 0);
        if change {
            return format!(
                "ℹ️ За сегодня ещё не передавали показание для {room_label}.\nУкажите температуру."
            );
        }
        return format!(
            "🌡️ {room_label}\nВыберите температуру или введите вручную, например 21,5."
        );
    };
    let source_label = match prev.source.as_str() {
        "max" => "сотрудником через MAX",
        "manual" => "администратором",
        "ha" => "датчиком",
        _ => "другим способом",
    };
    if prev.source != "max" {
        set_session(conn, uid, "", None, 0);
        return format!(
            "ℹ️ Сегодня для {room_label} уже передано {} °C ({source_label}).\nЭто измерение нельзя изменять через MAX. Обратитесь к администратору.",
            fmt_g(prev.value)
        );
    }
    set_session(conn, uid, "change_value", Some(room_id), 0);
    format!(
        "ℹ️ Сегодня для {room_label} уже передано {} °C ({source_label}).\nУкажите новую температуру. Первое показание и авторы сохранятся в истории.",
        fmt_g(prev.value)
    )
}

pub(crate) fn write_temperature(
    conn: &Connection,
    uid: &str,
    room_id: i64,
    mode: &str,
    raw: &str,
    event_id: &str,
) -> String {
    let trimmed = raw.trim();
    if !is_valid_temp_number(trimmed) {
        return "⚠️ Укажите температуру числом, например 21,5.".to_owned();
    }
    let Ok(value) = trimmed.replace(',', ".").parse::<f64>() else {
        return "⚠️ Укажите температуру числом, например 21,5.".to_owned();
    };
    if !value.is_finite() || !(-40.0..=60.0).contains(&value) {
        return "⚠️ Температура должна быть в пределах −40…60 °C.".to_owned();
    }
    let Some(room) = find_bound_room(conn, uid, room_id) else {
        set_session(conn, uid, "", None, 0);
        return "⛔ Нет доступа к этому кабинету. Выберите действие в меню.".to_owned();
    };
    let (local_day, start, end) = today_bounds(conn);
    let now = utc_now_iso();
    let reporter = format!("MAX:{uid}");
    let notify_others = get_setting(conn, "alerts_enabled").as_deref() == Some("1")
        && get_setting(conn, "max_token").is_some_and(|t| !t.is_empty());

    if conn.execute_batch("SAVEPOINT tk_write_temp").is_err() {
        return "⚠️ Не удалось сохранить показание. Попробуйте ещё раз.".to_owned();
    }

    let mut message: Option<String> = None;
    let mut next_mode = "";

    let tx_res = (|| -> Result<(), Box<dyn Error>> {
        let bound: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM max_bindings b JOIN rooms r ON r.id=b.room_id
                 WHERE b.user_id=?1 AND b.room_id=?2 AND r.active=1)",
                params![uid, room_id],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if !bound {
            message = Some("⛔ Доступ к кабинету отозван.".to_owned());
        } else if mode != "s" && mode != "c" {
            return Err("Unknown MAX temperature action".into());
        } else if mode == "s"
            && conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM readings WHERE external_id=?1)",
                [event_id],
                |r| r.get::<_, bool>(0),
            )?
        {
            message = Some("ℹ️ Это измерение уже записано.".to_owned());
        } else if mode == "c"
            && conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM max_reading_corrections WHERE event_id=?1)",
                [event_id],
                |r| r.get::<_, bool>(0),
            )?
        {
            message = Some("ℹ️ Это исправление уже сохранено.".to_owned());
        } else {
            let previous = current_reading(conn, room_id, &start, &end);
            if mode == "s" {
                if let Some(prev) = previous {
                    if prev.source == "max" {
                        next_mode = "change_value";
                        message = Some(format!(
                            "ℹ️ Сегодня для {} / {} уже передано {} °C. Чтобы исправить общее показание, выберите новое значение.",
                            room.building,
                            room.name,
                            fmt_g(prev.value)
                        ));
                    } else {
                        message = Some(format!(
                            "⚠️ Сегодня для {} / {} уже есть показание {} °C от датчика или администратора. Изменить его через MAX нельзя.",
                            room.building,
                            room.name,
                            fmt_g(prev.value)
                        ));
                    }
                } else {
                    conn.execute(
                        "INSERT INTO readings(room_id, value, source, reporter, observed_at, external_id)
                         VALUES (?1, ?2, 'max', ?3, ?4, ?5)",
                        params![room_id, value, reporter, now, event_id],
                    )?;
                }
            } else {
                // mode == "c"
                let Some(prev) = previous else {
                    next_mode = "send_value";
                    message = Some(
                        "ℹ️ Показание за сегодня не найдено. Выберите температуру для первого замера."
                            .to_owned(),
                    );
                    return Ok(());
                };
                if prev.source != "max" {
                    message = Some(
                        "⛔ Это показание нельзя изменить через MAX. Обратитесь к администратору."
                            .to_owned(),
                    );
                } else if prev.value == value {
                    message = Some(format!(
                        "ℹ️ Показание не изменилось: {} — {} °C.",
                        room.name,
                        fmt_g(value)
                    ));
                } else {
                    conn.execute(
                        "INSERT INTO max_reading_corrections(
                            event_id, user_id, reading_id, old_value, new_value, old_observed_at, corrected_at
                        ) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                        params![event_id, uid, prev.id, prev.value, value, prev.observed_at, now],
                    )?;
                    conn.execute(
                        "UPDATE readings SET value=?1, observed_at=?2 WHERE id=?3",
                        params![value, now, prev.id],
                    )?;
                }
            }

            if message.is_none() && notify_others && (value < room.min_temp || value > room.max_temp)
            {
                let label = if value < room.min_temp {
                    "ниже нормы"
                } else {
                    "выше нормы"
                };
                let notice = format!(
                    "⚠️ Термоконтур: температура {label}!\n{} / {}: {} °C\nНорма: {}–{} °C.",
                    room.building,
                    room.name,
                    fmt_g(value),
                    fmt_g(room.min_temp),
                    fmt_g(room.max_temp)
                );
                let mut stmt = conn.prepare(
                    "SELECT user_id FROM max_bindings WHERE room_id=?1 AND user_id<>?2",
                )?;
                let colleagues: Vec<String> = stmt
                    .query_map(params![room_id, uid], |r| r.get(0))?
                    .filter_map(|r| r.ok())
                    .collect();
                for recipient in colleagues {
                    let token = format!("max-room-deviation:{room_id}:{local_day}:{recipient}");
                    let alert_id = sha256_hex(token.as_bytes());
                    queue_notice_conn(conn, &alert_id, &recipient, &notice, &now, true)?;
                }
            }
        }
        Ok(())
    })();

    if tx_res.is_err() {
        let _ = conn.execute_batch(
            "ROLLBACK TO SAVEPOINT tk_write_temp; RELEASE SAVEPOINT tk_write_temp",
        );
        set_session(conn, uid, "", None, 0);
        return "⚠️ Не удалось сохранить показание. Попробуйте ещё раз.".to_owned();
    }
    let _ = conn.execute_batch("RELEASE SAVEPOINT tk_write_temp");

    set_session(
        conn,
        uid,
        next_mode,
        if next_mode.is_empty() {
            None
        } else {
            Some(room_id)
        },
        0,
    );
    if let Some(msg) = message {
        return msg;
    }
    let verb = if mode == "c" {
        "Исправлено"
    } else {
        "Сохранено"
    };
    let mut result = format!(
        "✅ {verb}: {} / {} — {} °C.",
        room.building,
        room.name,
        fmt_g(value)
    );
    if value < room.min_temp || value > room.max_temp {
        result.push_str(&format!(
            "\n⚠️ Температура вне нормы ({}–{} °C).",
            fmt_g(room.min_temp),
            fmt_g(room.max_temp)
        ));
    }
    result
}

pub(crate) fn handle_callback(
    conn: &Connection,
    uid: &str,
    payload: &str,
    event_id: &str,
    interpret_today: impl FnOnce(&Connection, &str, &str) -> String,
) -> String {
    if !payload.starts_with("tk:") {
        return "⚠️ Кнопка не распознана. Используйте меню ниже.".to_owned();
    }
    let parts: Vec<&str> = payload.split(':').collect();
    let action = parts.get(1).copied().unwrap_or("");
    match action {
        "home" => {
            set_session(conn, uid, "", None, 0);
            "📋 Выберите действие:".to_owned()
        }
        "send" => select_room(conn, uid, false),
        "change" => select_room(conn, uid, true),
        "rooms" => {
            set_session(conn, uid, "", None, 0);
            let rooms = bound_rooms(conn, uid);
            if rooms.is_empty() {
                set_session(conn, uid, "bind", None, 0);
                return "🔗 Кабинеты не подключены. Отправьте код от администратора.".to_owned();
            }
            let lines: Vec<String> = rooms
                .iter()
                .take(25)
                .map(|r| format!("• {} / {} (ID {})", r.building, r.name, r.id))
                .collect();
            format!("🏫 Ваши кабинеты:\n{}", lines.join("\n"))
        }
        "today" => {
            set_session(conn, uid, "", None, 0);
            interpret_today(conn, uid, event_id)
        }
        "bind" => {
            set_session(conn, uid, "bind", None, 0);
            "🔗 Отправьте код подключения, выданный администратором.".to_owned()
        }
        "page" | "room" | "manual" | "value" => {
            if parts.len() < 5 || (parts[2] != "s" && parts[2] != "c") {
                return "⚠️ Некорректная кнопка. Начните заново из меню.".to_owned();
            }
            let mode = parts[2];
            let Ok(room_or_page) = parts[3].parse::<i64>() else {
                return "⚠️ Некорректная кнопка. Начните заново из меню.".to_owned();
            };
            let (today_day, _, _) = today_bounds(conn);
            if parts[4] != today_day {
                set_session(conn, uid, "", None, 0);
                return "📅 Эта кнопка относится к другому дню. Выберите действие заново."
                    .to_owned();
            }
            if action == "page" {
                let rooms = bound_rooms(conn, uid);
                let Ok(page) = usize::try_from(room_or_page) else {
                    return "⚠️ Страница не найдена.".to_owned();
                };
                if page.saturating_mul(PER_PAGE) >= rooms.len() {
                    return "⚠️ Страница не найдена.".to_owned();
                }
                set_session(
                    conn,
                    uid,
                    if mode == "c" {
                        "change_room"
                    } else {
                        "send_room"
                    },
                    None,
                    room_or_page,
                );
                return "🏫 Выберите кабинет:".to_owned();
            }
            if action == "room" {
                return choose_room(conn, uid, room_or_page, mode == "c");
            }
            if find_bound_room(conn, uid, room_or_page).is_none() {
                set_session(conn, uid, "", None, 0);
                return "⛔ Нет доступа к этому кабинету.".to_owned();
            }
            if action == "manual" {
                set_session(
                    conn,
                    uid,
                    if mode == "c" {
                        "change_manual"
                    } else {
                        "send_manual"
                    },
                    Some(room_or_page),
                    0,
                );
                return "🌡️ Введите температуру от −40 до 60 °C, например 21,5.".to_owned();
            }
            if parts.len() != 6 {
                return "⚠️ Некорректное значение кнопки.".to_owned();
            }
            write_temperature(
                conn,
                uid,
                room_or_page,
                mode,
                parts[5],
                &format!("max:callback:{event_id}"),
            )
        }
        _ => "⚠️ Кнопка больше не поддерживается. Выберите действие в меню.".to_owned(),
    }
}

pub(crate) fn handle_message(
    conn: &Connection,
    uid: &str,
    text: &str,
    event_id: &str,
) -> Option<String> {
    let clean = text.trim();
    let lower = clean.to_lowercase();
    if lower == "меню" || lower == "главное меню" {
        set_session(conn, uid, "", None, 0);
        return Some("📋 Выберите действие:".to_owned());
    }
    let mut s = get_session(conn, uid);
    let (today_day, _, _) = today_bounds(conn);
    if s.local_day != today_day {
        set_session(conn, uid, "", None, 0);
        s = get_session(conn, uid);
    }
    if clean.starts_with('/') {
        return None;
    }
    if s.mode == "bind" && is_valid_code(clean) {
        if let Some((_, building, name)) = bind_code(conn, uid, clean, Some(event_id)) {
            set_session(conn, uid, "", None, 0);
            return Some(format!(
                "✅ Кабинет привязан: {building} / {name}. Теперь можно отправить показание за сегодня."
            ));
        }
        return Some("⚠️ Код недействителен или истёк. Запросите новый у администратора.".to_owned());
    }
    if s.mode == "send_manual" || s.mode == "change_manual" {
        if !is_valid_temp_number(clean) {
            return Some(
                "⚠️ Введите температуру числом, например 21,5, либо нажмите «Отмена».".to_owned(),
            );
        }
        let room_id = s.room_id.unwrap_or(0);
        let mode = if s.mode == "send_manual" { "s" } else { "c" };
        return Some(write_temperature(
            conn,
            uid,
            room_id,
            mode,
            clean,
            &format!("max:message:{event_id}"),
        ));
    }
    None
}

pub(crate) fn handle_start(conn: &Connection, uid: &str, payload: &str, event_id: &str) -> String {
    set_session(conn, uid, "", None, 0);
    let trimmed = payload.trim();
    if !trimmed.is_empty() && is_valid_code(trimmed) {
        return match bind_code(conn, uid, trimmed, Some(event_id)) {
            Some((_, building, name)) => format!(
                "✅ Кабинет привязан: {building} / {name}.\nТеперь выберите «Отправить»."
            ),
            None => "⚠️ Код недействителен или истёк. Запросите новый у администратора.".to_owned(),
        };
    }
    let rooms = bound_rooms(conn, uid);
    if !rooms.is_empty() {
        return format!("🌡️ Термоконтур. Ваших кабинетов: {}.", rooms.len());
    }
    set_session(conn, uid, "bind", None, 0);
    "🌡️ Термоконтур. Отправьте код кабинета, полученный у администратора.".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDb {
        dir: std::path::PathBuf,
        conn: Connection,
    }
    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    fn setup_db() -> TempDb {
        let dir = std::env::temp_dir().join(format!(
            "tk_max_ui_test_{}_{}",
            std::process::id(),
            random_hex(4).unwrap()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("termokontur.sqlite3");
        crate::db_init::initialize(&db).unwrap();
        let conn = Connection::open(&db).unwrap();
        TempDb { dir, conn }
    }

    #[test]
    fn profile_refresh_merges_fields_without_recording_a_visit() {
        let db = setup_db();
        db.conn.execute("INSERT INTO max_users VALUES('42','Anna','Test','demo','2026-01-01')", []).unwrap();
        save_profile(&db.conn, "42", &json!({"first_name":"Updated","last_name":""}), false).unwrap();
        let fields: (String, String, String, String) = db.conn.query_row(
            "SELECT first_name,last_name,username,seen_at FROM max_users WHERE user_id='42'",
            [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
        ).unwrap();
        assert_eq!(fields, ("Updated".into(),"Test".into(),"demo".into(),"2026-01-01".into()));
    }

    #[test]
    fn identification_preserves_only_the_recognized_legacy_queue() {
        let mut db = setup_db();
        replace_token(&mut db.conn, Some("test-token-for-migration")).unwrap();
        let expected = current_connection(&db.conn).unwrap();
        let hash = sha256_hex(expected.token.as_bytes());
        let previous = &hash[..16];
        db.conn.execute(
            "INSERT INTO max_inbox(event_id,state,updated_at,bot_scope) VALUES
             ('old-entry','complete','2026-01-01',?1),('unmatched','complete','2026-01-01','other')",
            [previous],
        ).unwrap();
        set_state(&db.conn, &format!("max_marker:{previous}"), "cursor-fixture").unwrap();
        let active = identify_bot(&mut db.conn, &expected, &json!({"user_id":57,"is_bot":true})).unwrap();
        assert_eq!(marker(&db.conn, &active).as_deref(), Some("cursor-fixture"));
        let scopes: (String, String) = db.conn.query_row(
            "SELECT (SELECT bot_scope FROM max_inbox WHERE event_id='old-entry'),
                    (SELECT bot_scope FROM max_inbox WHERE event_id='unmatched')",
            [], |r| Ok((r.get(0)?,r.get(1)?)),
        ).unwrap();
        assert_eq!(scopes, ("bot:57".into(),"other".into()));
    }

    #[test]
    fn callback_flow_bind_pagination_correction_and_colleague_alert() {
        let db = setup_db();
        let conn = &db.conn;
        conn.execute(
            "INSERT INTO settings(key,value) VALUES('alerts_enabled','1'),('max_token','secret-token-value-123456')",
            [],
        )
        .unwrap();
        set_state(conn, "max_bot_id", "55").unwrap();

        conn.execute(
            "INSERT INTO rooms(id,building,name,min_temp,max_temp,active,created_at)
             VALUES(1,'Школа','101',18,24,1,'2026-01-01T00:00:00+00:00')",
            [],
        )
        .unwrap();
        let future = utc_offset_iso(3600);
        let code = "AABBCCDD11223344";
        let digest = sha256_hex(code.as_bytes());
        conn.execute(
            "INSERT INTO pairing_codes(digest,room_id,expires_at) VALUES(?1,1,?2)",
            params![digest, future],
        )
        .unwrap();

        // Unbound start enters bind mode with Cancel button.
        let start_msg = handle_start(conn, "10", "", "start-1");
        assert!(start_msg.contains("Отправьте код"));
        let btns = menu_buttons(conn, "10");
        assert_eq!(btns.last().unwrap()[0]["payload"], "tk:home");

        // Send 16-hex pairing code via message -> binds room and replays idempotently.
        let bind_reply = handle_message(conn, "10", "aabbccdd11223344", "msg-bind-1").unwrap();
        assert!(bind_reply.contains("Кабинет привязан"));
        let idempotent = bind_code(conn, "10", "AABBCCDD11223344", Some("msg-bind-1"));
        assert!(idempotent.is_some());

        // Single room tk:send jumps straight to temperature grid.
        let (day, _, _) = today_bounds(conn);
        let send_msg = handle_callback(conn, "10", "tk:send", "cb-1", |_, _, _| String::new());
        assert!(send_msg.contains("Школа / 101"));
        assert_eq!(get_session(conn, "10").mode, "send_value");
        let grid = menu_buttons(conn, "10");
        assert!(grid.iter().flatten().any(|b| b["payload"] == format!("tk:value:s:1:{day}:21.5")));
        assert!(grid.iter().flatten().any(|b| b["payload"] == format!("tk:manual:s:1:{day}")));

        // Save first reading via value callback.
        let saved = handle_callback(
            conn,
            "10",
            &format!("tk:value:s:1:{day}:21.5"),
            "cb-2",
            |_, _, _| String::new(),
        );
        assert!(saved.contains("Сохранено") && saved.contains("21.5 °C"));

        // Re-selecting same room shifts to change_value and does NOT create duplicate daily row.
        let second = handle_callback(
            conn,
            "10",
            &format!("tk:room:s:1:{day}"),
            "cb-3",
            |_, _, _| String::new(),
        );
        assert!(second.contains("уже передано 21.5 °C"));
        assert_eq!(get_session(conn, "10").mode, "change_value");

        // Bind colleague 20 and correct out-of-range -> audits correction + queues notice to colleague.
        conn.execute("INSERT INTO max_bindings(user_id,room_id) VALUES('20',1)", [])
            .unwrap();
        let corrected = handle_callback(
            conn,
            "10",
            &format!("tk:value:c:1:{day}:27"),
            "cb-4",
            |_, _, _| String::new(),
        );
        assert!(corrected.contains("Исправлено") && corrected.contains("вне нормы"));
        let readings_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM readings WHERE room_id=1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(readings_cnt, 1);
        let (old_v, new_v): (f64, f64) = conn
            .query_row(
                "SELECT old_value, new_value FROM max_reading_corrections WHERE user_id='10'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((old_v, new_v), (21.5, 27.0));
        let (notice_uid, notice_mode, notice_scope): (String, String, String) = conn
            .query_row(
                "SELECT o.user_id, u.delivery_mode, i.bot_scope
                 FROM max_outbox o JOIN max_outbox_ui u USING(event_id) JOIN max_inbox i USING(event_id)
                 WHERE o.user_id='20'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(notice_uid, "20");
        assert_eq!(notice_mode, "notice");
        assert_eq!(notice_scope, "bot:55");

        // Stale button day is rejected and clears session.
        let stale = handle_callback(
            conn,
            "10",
            "tk:value:s:1:20000101:20",
            "cb-5",
            |_, _, _| String::new(),
        );
        assert!(stale.contains("другому дню"));

        // Add 21 more rooms to test pagination + manual input inside explicit transaction.
        for idx in 2..=22 {
            let name = format!("Кабинет {idx:02}");
            conn.execute(
                "INSERT INTO rooms(id,building,name,min_temp,max_temp,active,created_at)
                 VALUES(?1,'Школа',?2,18,24,1,'2026-01-01T00:00:00+00:00')",
                params![idx, name],
            )
            .unwrap();
            conn.execute("INSERT INTO max_bindings(user_id,room_id) VALUES('10',?1)", [idx])
                .unwrap();
        }
        let multi = handle_callback(conn, "10", "tk:send", "cb-6", |_, _, _| String::new());
        assert!(multi.contains("Выберите кабинет"));
        let page0 = menu_buttons(conn, "10");
        assert!(page0.iter().flatten().any(|b| b["payload"] == format!("tk:page:s:1:{day}")));
        let next_msg = handle_callback(
            conn,
            "10",
            &format!("tk:page:s:1:{day}"),
            "cb-7",
            |_, _, _| String::new(),
        );
        assert!(next_msg.contains("Выберите кабинет"));
        let page1 = menu_buttons(conn, "10");
        assert!(page1.iter().flatten().any(|b| b["payload"] == format!("tk:page:s:0:{day}")));

        // Manual entry + tk:home cancel.
        let ask_manual = handle_callback(
            conn,
            "10",
            &format!("tk:manual:s:2:{day}"),
            "cb-8",
            |_, _, _| String::new(),
        );
        assert!(ask_manual.contains("21,5"));
        let cancel = handle_callback(conn, "10", "tk:home", "cb-9", |_, _, _| String::new());
        assert_eq!(cancel, "📋 Выберите действие:");
        let _ = handle_callback(
            conn,
            "10",
            &format!("tk:manual:s:2:{day}"),
            "cb-10",
            |_, _, _| String::new(),
        );
        let manual_ok = handle_message(conn, "10", "21,5", "msg-manual-1").unwrap();
        assert!(manual_ok.contains("21.5 °C"));

        // Sensor reading (ha) cannot be overwritten via MAX.
        conn.execute(
            "INSERT INTO readings(room_id,value,source,reporter,observed_at,external_id)
             VALUES(3,20.0,'ha','sensor-1',?1,'ha-evt-1')",
            [utc_now_iso()],
        )
        .unwrap();
        let blocked = handle_callback(
            conn,
            "10",
            &format!("tk:value:c:3:{day}:22"),
            "cb-11",
            |_, _, _| String::new(),
        );
        assert!(blocked.contains("нельзя изменить через MAX"));
    }
}
