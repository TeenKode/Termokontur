use super::*;
use rusqlite::OptionalExtension;

pub(super) fn dashboard(
    conn: &Connection,
    now: i64,
    scope: &str,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let stale_hours: i64 = conn
        .query_row(
            "SELECT value FROM settings WHERE key='stale_hours'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .or_else(|| std::env::var("TERMOKONTUR_STALE_HOURS").ok())
        .and_then(|v| v.parse().ok())
        .unwrap_or(26);
    let mut counts = serde_json::Map::from_iter([
        ("normal".to_owned(), json!(0)),
        ("below".to_owned(), json!(0)),
        ("above".to_owned(), json!(0)),
        ("missing".to_owned(), json!(0)),
    ]);
    let mut rooms = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT p.id,p.building,p.floor,p.name,p.kind,p.min_temp,p.max_temp,p.active,p.created_at,
                r.value,r.source,r.observed_at,
                unixepoch(r.observed_at)
         FROM rooms p LEFT JOIN readings r ON r.id=(
             SELECT id FROM readings WHERE room_id=p.id ORDER BY observed_at DESC,id DESC LIMIT 1
         ) WHERE p.active=1 AND (?1='' OR p.building=?1) ORDER BY p.building,p.name",
    )?;
    let rows = stmt.query_map([scope], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, f64>(5)?,
            row.get::<_, f64>(6)?,
            row.get::<_, i64>(7)?,
            row.get::<_, String>(8)?,
            row.get::<_, Option<f64>>(9)?,
            row.get::<_, Option<String>>(10)?,
            row.get::<_, Option<String>>(11)?,
            row.get::<_, Option<i64>>(12)?,
        ))
    })?;
    for row in rows {
        let (
            id,
            building,
            floor,
            name,
            kind,
            min_temp,
            max_temp,
            active,
            created_at,
            last_temp,
            last_source,
            last_at,
            last_epoch,
        ) = row?;
        let status = match (last_at.as_ref(), last_temp, last_epoch) {
            (Some(_), Some(temp), Some(epoch))
                if now.saturating_sub(epoch) <= stale_hours.saturating_mul(3600) =>
            {
                if temp < min_temp {
                    "below"
                } else if temp > max_temp {
                    "above"
                } else {
                    "normal"
                }
            }
            _ => "missing",
        };
        let count = counts.get_mut(status).expect("known dashboard status");
        *count = json!(count.as_i64().unwrap_or(0) + 1);
        rooms.push(
            json!({"id":id,"building":building,"floor":floor,"name":name,"kind":kind,
            "min_temp":min_temp,"max_temp":max_temp,"active":active,"created_at":created_at,
            "last_temp":last_temp,"last_source":last_source,"last_at":last_at,"status":status}),
        );
    }
    let generated_at: String = conn.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%S+00:00',?1,'unixepoch')",
        [now],
        |r| r.get(0),
    )?;
    Ok(Json(json!({"counts":counts,"rooms":rooms,"generated_at":generated_at})).into_response())
}
