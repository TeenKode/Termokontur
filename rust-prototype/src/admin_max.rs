//! Read-only MAX administration queries used by the offline HTTP prototype.
use super::*;
use axum::http::header;
use rusqlite::params;
use serde_json::{json, Value};

fn no_store(value: Value, cache: &'static str) -> Response {
    ([(header::CACHE_CONTROL, cache)], Json(value)).into_response()
}

pub(super) fn users(
    conn: &Connection,
    _now: i64,
    _query: &HashMap<String, String>,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let mut people = serde_json::Map::new();
    {
        let mut stmt =
            conn.prepare("SELECT user_id,first_name,last_name,username,seen_at FROM max_users")?;
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })? {
            let (id, first, last, username, seen) = row?;
            people.insert(id.clone(), json!({"user_id":id,"first_name":first,"last_name":last,"username":username,"seen_at":seen,"rooms":[]}));
        }
    }
    {
        let mut stmt = conn.prepare("SELECT b.user_id,r.id,r.building,r.name,r.active FROM max_bindings b JOIN rooms r ON r.id=b.room_id ORDER BY r.building COLLATE NOCASE,r.name COLLATE NOCASE,r.id")?;
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, bool>(4)?,
            ))
        })? {
            let (id, room_id, building, name, active) = row?;
            let person = people.entry(id.clone()).or_insert_with(|| json!({"user_id":id,"first_name":"","last_name":"","username":"","seen_at":null,"rooms":[]}));
            person["rooms"]
                .as_array_mut()
                .expect("rooms array")
                .push(json!({"id":room_id,"building":building,"name":name,"active":active}));
        }
    }
    let mut result: Vec<Value> = people.into_values().collect();
    result.sort_by(|a, b| {
        let named = |v: &Value| {
            !v["last_name"].as_str().unwrap_or("").is_empty()
                || !v["first_name"].as_str().unwrap_or("").is_empty()
        };
        (
            !named(a),
            a["last_name"].as_str().unwrap_or("").to_lowercase(),
            a["first_name"].as_str().unwrap_or("").to_lowercase(),
            a["username"].as_str().unwrap_or("").to_lowercase(),
            a["user_id"].as_str().unwrap_or("").to_owned(),
        )
            .cmp(&(
                !named(b),
                b["last_name"].as_str().unwrap_or("").to_lowercase(),
                b["first_name"].as_str().unwrap_or("").to_lowercase(),
                b["username"].as_str().unwrap_or("").to_lowercase(),
                b["user_id"].as_str().unwrap_or("").to_owned(),
            ))
    });
    Ok(no_store(json!(result), "no-store"))
}

pub(super) fn codes(
    conn: &Connection,
    now: i64,
    _query: &HashMap<String, String>,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let mut stmt = conn.prepare("SELECT p.room_id,r.building,r.floor,r.name,p.expires_at FROM pairing_codes p JOIN rooms r ON r.id=p.room_id WHERE p.expires_at>strftime('%Y-%m-%dT%H:%M:%S+00:00',?,'unixepoch') AND r.active=1 ORDER BY r.building,r.name")?;
    let rows = stmt.query_map(params![now], |r| Ok(json!({"room_id":r.get::<_,i64>(0)?,"building":r.get::<_,String>(1)?,"floor":r.get::<_,String>(2)?,"name":r.get::<_,String>(3)?,"expires_at":r.get::<_,String>(4)?})))?.collect::<Result<Vec<_>,_>>()?;
    Ok(no_store(json!(rows), "no-store, no-cache, max-age=0"))
}

pub(super) fn recipients(
    conn: &Connection,
    now: i64,
    _query: &HashMap<String, String>,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let daily = super::daily::summary(conn, now, "").map_err(|_| "Unable to read daily status")?;
    let missing_rooms: std::collections::HashSet<i64> = daily["rooms"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|room| room["daily_status"].as_str() == Some("missing"))
        .filter_map(|room| room["id"].as_i64())
        .collect();
    let mut stmt = conn.prepare("SELECT b.user_id,r.id,r.building,r.name,COALESCE(u.first_name,''),COALESCE(u.last_name,''),COALESCE(u.username,'') FROM max_bindings b JOIN rooms r ON r.id=b.room_id LEFT JOIN max_users u ON u.user_id=b.user_id WHERE r.active=1 ORDER BY u.last_name COLLATE NOCASE,u.first_name COLLATE NOCASE,b.user_id,r.building,r.name")?;
    let mut grouped: Vec<(String, String, Vec<Value>, bool)> = Vec::new();
    for row in stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
        ))
    })? {
        let (id, room_id, building, name, first, last, username) = row?;
        let display = [first.as_str(), last.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let label = if !display.is_empty() {
            display
        } else if !username.is_empty() {
            format!("@{username}")
        } else {
            format!("MAX {id}")
        };
        if grouped.last().map(|g| g.0.as_str()) != Some(id.as_str()) {
            grouped.push((id.clone(), label, Vec::new(), false));
        }
        let entry = grouped.last_mut().expect("inserted recipient");
        entry
            .2
            .push(json!({"id":room_id,"building":building,"name":name}));
        entry.3 |= missing_rooms.contains(&room_id);
    }
    Ok(Json(json!(grouped.into_iter().map(|(user_id,name,rooms,missing)|json!({"user_id":user_id,"name":name,"rooms":rooms,"missing":missing})).collect::<Vec<_>>())).into_response())
}

pub(super) fn history(
    conn: &Connection,
    _now: i64,
    _query: &HashMap<String, String>,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let limit = 30_i64;
    let mut stmt = conn.prepare("SELECT b.id,b.created_at,b.text,b.silent,b.recipients,SUM(CASE WHEN n.delivered_at IS NOT NULL OR o.delivered_at IS NOT NULL THEN 1 ELSE 0 END) AS delivered,SUM(CASE WHEN n.delivered_at IS NULL AND o.delivered_at IS NULL AND COALESCE(o.attempts,0)>0 THEN 1 ELSE 0 END) AS retrying FROM notification_batches b JOIN notification_recipients n ON n.batch_id=b.id LEFT JOIN max_outbox o ON o.event_id=n.event_id GROUP BY b.id ORDER BY b.created_at DESC,b.id DESC LIMIT ?")?;
    let rows=stmt.query_map(params![limit],|r|Ok(json!({"id":r.get::<_,String>(0)?,"created_at":r.get::<_,String>(1)?,"text":r.get::<_,String>(2)?,"silent":r.get::<_,i64>(3)?,"recipients":r.get::<_,i64>(4)?,"delivered":r.get::<_,i64>(5)?,"retrying":r.get::<_,i64>(6)?})))?.collect::<Result<Vec<_>,_>>()?;
    Ok(Json(json!(rows)).into_response())
}
