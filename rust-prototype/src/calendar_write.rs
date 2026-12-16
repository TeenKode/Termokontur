//! Transactional school-calendar settings update.
use super::*;
use serde_json::{json, Value};

fn bad(detail: &str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": detail})),
    )
        .into_response()
}

fn valid_date(value: &str) -> bool {
    let Some((year, rest)) = value.split_once('-') else {
        return false;
    };
    let Some((month, day)) = rest.split_once('-') else {
        return false;
    };
    if year.len() != 4 || month.len() != 2 || day.len() != 2 {
        return false;
    }
    let (Ok(year), Ok(month), Ok(day)) = (
        year.parse::<i32>(),
        month.parse::<u32>(),
        day.parse::<u32>(),
    ) else {
        return false;
    };
    if year < 1 || !(1..=12).contains(&month) {
        return false;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let max_day = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    (1..=max_day).contains(&day)
}

fn calendar_json(input: &Value) -> Result<Value, &'static str> {
    let obj = input.as_object().ok_or("Некорректный календарь")?;
    if obj.keys().any(|k| k != "weekly" && k != "exceptions") {
        return Err("Некорректный календарь");
    }
    let weekly = obj.get("weekly").cloned().unwrap_or_else(|| json!({}));
    let exceptions = obj.get("exceptions").cloned().unwrap_or_else(|| json!([]));
    let weeks = weekly.as_object().ok_or("Некорректный календарь")?;
    if weeks.len() > 250 {
        return Err("Некорректный календарь");
    }
    for (building, days) in weeks {
        if building.is_empty() || building.chars().count() > 100 {
            return Err("Некорректный календарь");
        }
        let days = days.as_array().ok_or("Некорректный календарь")?;
        if days.len() > 7 {
            return Err("Некорректный календарь");
        }
        let mut seen = std::collections::HashSet::new();
        for day in days {
            let n = day.as_i64().ok_or("Некорректный календарь")?;
            if !(0..=6).contains(&n) || !seen.insert(n) {
                return Err("Некорректные дни недели");
            }
        }
    }
    let exceptions = exceptions.as_array().ok_or("Некорректный календарь")?;
    if exceptions.len() > 250 {
        return Err("Некорректный календарь");
    }
    let mut parsed = Vec::with_capacity(exceptions.len());
    let mut normalized = Vec::with_capacity(exceptions.len());
    for rule in exceptions {
        let rule = rule.as_object().ok_or("Некорректный календарь")?;
        if rule
            .keys()
            .any(|k| !["building", "start", "end", "expected"].contains(&k.as_str()))
        {
            return Err("Некорректный календарь");
        }
        let building = rule.get("building").and_then(Value::as_str).unwrap_or("");
        if rule.get("building").is_some_and(|v| !v.is_string()) || building.chars().count() > 100 {
            return Err("Некорректный календарь");
        }
        let start = rule
            .get("start")
            .and_then(Value::as_str)
            .ok_or("Некорректный календарь")?;
        let end = rule
            .get("end")
            .and_then(Value::as_str)
            .ok_or("Некорректный календарь")?;
        if !valid_date(start) || !valid_date(end) {
            return Err("Некорректный календарь");
        }
        if end < start {
            return Err("Конец периода раньше начала");
        }
        if !rule.get("expected").is_some_and(Value::is_boolean) {
            return Err("Некорректный календарь");
        }
        parsed.push((building.to_owned(), start.to_owned(), end.to_owned()));
        normalized.push(json!({
            "building": building,
            "start": start,
            "end": end,
            "expected": rule["expected"],
        }));
    }
    parsed.sort_by(|a, b| a.1.cmp(&b.1));
    let mut end_by_building: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for (building, start, end) in parsed {
        if end_by_building
            .get(&building)
            .is_some_and(|previous| start.as_str() <= previous.as_str())
        {
            return Err("Периоды одного здания не должны пересекаться");
        }
        end_by_building.insert(building, end);
    }
    Ok(json!({"weekly": weekly, "exceptions": normalized}))
}

pub(super) fn save(
    conn: &Connection,
    input: &Value,
    _now: i64,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let calendar = match calendar_json(input) {
        Ok(value) => value,
        Err(detail) => return Ok(bad(detail)),
    };
    let weekly = calendar
        .get("weekly")
        .and_then(Value::as_object)
        .expect("validated weekly");
    let exceptions = calendar
        .get("exceptions")
        .and_then(Value::as_array)
        .expect("validated exceptions");
    let mut referenced: std::collections::HashSet<&str> =
        weekly.keys().map(String::as_str).collect();
    for rule in exceptions {
        if let Some(building) = rule
            .get("building")
            .and_then(Value::as_str)
            .filter(|b| !b.is_empty())
        {
            referenced.insert(building);
        }
    }
    let mut stmt = conn.prepare("SELECT DISTINCT building FROM rooms")?;
    let known: std::collections::HashSet<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    if referenced.iter().any(|name| !known.contains(*name)) {
        return Ok(bad("Выберите существующий корпус"));
    }
    let serialized = serde_json::to_string(&calendar)?;
    conn.execute("INSERT INTO settings(key,value) VALUES('school_calendar',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [&serialized])?;
    super::admin_read::calendar(conn, _now, &HashMap::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE rooms(id INTEGER PRIMARY KEY, building TEXT); CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT NOT NULL); INSERT INTO rooms(building) VALUES('Школа');").unwrap();
        conn
    }

    #[test]
    fn saves_valid_calendar_and_rejects_unknown_building() {
        let conn = db();
        let response = save(&conn, &json!({"weekly":{"Школа":[0,2]},"exceptions":[{"start":"2026-12-31","end":"2027-01-02","expected":false}]}), 0).unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let saved: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key='school_calendar'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&saved).unwrap()["weekly"]["Школа"],
            json!([0, 2])
        );
        let response = save(&conn, &json!({"weekly":{"Unknown":[]}}), 0).unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[test]
    fn rejects_duplicate_weekdays_overlaps_and_invalid_dates() {
        let conn = db();
        for payload in [
            json!({"weekly":{"Школа":[1,1]}}),
            json!({"exceptions":[{"start":"2026-05-01","end":"2026-05-03","expected":true},{"start":"2026-05-03","end":"2026-05-04","expected":false}]}),
            json!({"exceptions":[{"start":"2026-02-29","end":"2026-03-01","expected":true}]}),
        ] {
            assert_eq!(
                save(&conn, &payload, 0).unwrap().status(),
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
    }
}
