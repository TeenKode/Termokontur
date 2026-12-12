//! Read-only administrator endpoints backed by the existing Python schema.
use super::*;
use serde_json::{json, Value};

fn json_rows(conn: &Connection, sql: &str) -> Result<Vec<Value>, Box<dyn Error + Send + Sync>> {
    crate::sensor_read::rows(conn, sql, []).map_err(|_| "Cannot read administrative data".into())
}

pub(super) fn audit(
    conn: &Connection,
    _now: i64,
    _query: &HashMap<String, String>,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let rows = json_rows(conn, "SELECT * FROM admin_audit ORDER BY id DESC LIMIT 100")?;
    Ok(Json(json!(rows)).into_response())
}

pub(super) fn accounts(
    conn: &Connection,
    _now: i64,
    _query: &HashMap<String, String>,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    // Match auth.list_building_accounts: never expose password material or session keys.
    let accounts = json_rows(
        conn,
        "SELECT username,building,max_user_id FROM building_accounts ORDER BY building,username",
    )?;
    let buildings = json_rows(
        conn,
        "SELECT DISTINCT building FROM rooms ORDER BY building",
    )?
    .into_iter()
    .map(|row| row.get("building").cloned().unwrap_or(Value::Null))
    .collect::<Vec<_>>();
    Ok(Json(json!({"accounts": accounts, "buildings": buildings})).into_response())
}

pub(super) fn subscriptions(
    conn: &Connection,
    _now: i64,
    _query: &HashMap<String, String>,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let rows = json_rows(conn, "SELECT s.id, s.user_id, s.building, s.frequency, s.send_time,
        s.weekday, s.enabled, s.created_at,
        COALESCE(NULLIF(TRIM(COALESCE(u.first_name,'') || ' ' || COALESCE(u.last_name,'')), ''),
                 NULLIF(u.username,''), 'MAX ID ' || s.user_id) AS recipient,
        (SELECT COUNT(*) FROM report_dispatches d WHERE d.subscription_id=s.id) AS periods_queued,
        (SELECT COUNT(*) FROM report_waiting w WHERE w.subscription_id=s.id) AS periods_waiting,
        (SELECT MAX(o.delivered_at) FROM report_dispatches d
         JOIN max_outbox o ON o.event_id=d.event_id WHERE d.subscription_id=s.id) AS last_delivered_at
        FROM report_subscriptions s LEFT JOIN max_users u ON u.user_id=s.user_id ORDER BY s.id DESC")?;
    let mut response = Json(json!(rows)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse()?);
    Ok(response)
}

pub(super) fn calendar(
    conn: &Connection,
    _now: i64,
    _query: &HashMap<String, String>,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let calendar_text: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key='school_calendar'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let calendar: Value = match calendar_text.as_deref().unwrap_or("{}") {
        "" => json!({}),
        text => serde_json::from_str(text)?,
    };
    let weekly = calendar.get("weekly").cloned().unwrap_or_else(|| json!({}));
    let exceptions = calendar
        .get("exceptions")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let reminders: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key='reminder_days'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let reminders = reminders.or_else(|| std::env::var("TERMOKONTUR_REMINDER_DAYS").ok());
    let default_weekdays: std::collections::BTreeSet<i64> = reminders
        .as_deref()
        .unwrap_or("0,1,2,3,4")
        .split(',')
        .filter_map(|part| part.trim().parse::<i64>().ok())
        .collect();
    let buildings = json_rows(
        conn,
        "SELECT DISTINCT building FROM rooms ORDER BY building",
    )?
    .into_iter()
    .map(|row| row.get("building").cloned().unwrap_or(Value::Null))
    .collect::<Vec<_>>();
    Ok(Json(json!({"weekly": weekly, "exceptions": exceptions,
        "default_weekdays": default_weekdays, "buildings": buildings}))
    .into_response())
}
