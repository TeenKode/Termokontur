//! Daily dashboard aggregates, matching `db.dashboard_history`.
use super::*;
use serde_json::{json, Value};

type Sample = (f64, f64, f64, i64);

fn local_boundary(zone: &str, day: &str, around: i64) -> Result<i64, Box<dyn Error + Send + Sync>> {
    // Search around an epoch estimate for this date. For the range start the
    // estimate must be shifted back by the selected number of days.
    let mut lo = around - 4 * 86_400;
    let mut hi = around + 4 * 86_400;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if super::local_day(zone, mid)?.as_str() < day {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(lo)
}

fn py_round(value: f64, places: i32) -> f64 {
    if places == 0 {
        value.round_ties_even()
    } else {
        format!("{value:.2}").parse().unwrap_or(value)
    }
}

pub(super) fn history(
    conn: &Connection,
    now: i64,
    scope: &str,
    query: &HashMap<String, String>,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let mut errors = Vec::new();
    let days = match query.get("days") {
        None => 14,
        Some(raw) => match integer(raw) {
            None => {
                errors.push(integer_error("query", "days", raw));
                14
            }
            Some(n) if n < 7 => {
                errors.push(json!({"type":"greater_than_equal","loc":["query","days"],"msg":"Input should be greater than or equal to 7","input":raw,"ctx":{"ge":7}}));
                n
            }
            Some(n) if n > 90 => {
                errors.push(json!({"type":"less_than_equal","loc":["query","days"],"msg":"Input should be less than or equal to 90","input":raw,"ctx":{"le":90}}));
                n
            }
            Some(n) => n,
        },
    };
    if let Some(building) = query.get("building") {
        if building.chars().count() > 100 {
            errors.push(json!({"type":"string_too_long","loc":["query","building"],"msg":"String should have at most 100 characters","input":building,"ctx":{"max_length":100}}));
        }
    }
    if !errors.is_empty() {
        return Ok(invalid(errors));
    }
    if ![7, 14, 30, 90].contains(&days) {
        return Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail":"Выберите период: 7, 14, 30 или 90 дней"})),
        )
            .into_response());
    }
    let requested = query.get("building").map(String::as_str).unwrap_or("");
    if !scope.is_empty() && !requested.is_empty() && requested != scope {
        return Ok((
            StatusCode::FORBIDDEN,
            Json(json!({"detail":"Отчёт доступен только по вашему корпусу"})),
        )
            .into_response());
    }
    let building = if scope.is_empty() { requested } else { scope };
    let zone = super::local_zone(conn)?;
    let today = super::local_day(&zone, now)?;
    let today: String = conn.query_row("SELECT date(?)", [&today], |r| r.get(0))?;
    let start_day: String = conn.query_row(
        "SELECT date(?, ?)",
        rusqlite::params![today, format!("-{} days", days - 1)],
        |r| r.get(0),
    )?;
    let tomorrow: String = conn.query_row("SELECT date(?, '+1 day')", [&today], |r| r.get(0))?;
    let start = local_boundary(&zone, &start_day, now - (days - 1) * 86_400)?;
    let end = local_boundary(&zone, &tomorrow, now + 86_400)?;
    let calendar: Vec<String> = (0..days)
        .map(|i| {
            conn.query_row(
                "SELECT date(?, ?)",
                rusqlite::params![start_day, format!("+{i} days")],
                |r| r.get(0),
            )
        })
        .collect::<rusqlite::Result<_>>()?;
    let rooms: Vec<Value> = {
        let mut stmt = conn.prepare("SELECT id,name,building,min_temp,max_temp FROM rooms WHERE active=1 AND (?1='' OR building=?1) ORDER BY building,name,id")?;
        let rows = stmt.query_map([building], |r| Ok(json!({"id":r.get::<_,i64>(0)?,"name":r.get::<_,String>(1)?,"building":r.get::<_,String>(2)?,"min_temp":r.get::<_,f64>(3)?,"max_temp":r.get::<_,f64>(4)?})))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut totals: HashMap<(i64, String), (f64, i64)> = HashMap::new();
    let mut stmt = conn.prepare("SELECT r.room_id,r.value,CAST(unixepoch(r.observed_at) AS INTEGER) FROM rooms p JOIN readings r ON r.room_id=p.id WHERE p.active=1 AND (?1='' OR p.building=?1) AND r.observed_at>=strftime('%Y-%m-%dT%H:%M:%S+00:00',?2,'unixepoch') AND r.observed_at<strftime('%Y-%m-%dT%H:%M:%S+00:00',?3,'unixepoch') ORDER BY r.room_id,r.observed_at")?;
    let mut rows = stmt.query(rusqlite::params![building, start, end])?;
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        let value: f64 = r.get(1)?;
        let ts: i64 = r.get(2)?;
        let day = super::local_day(&zone, ts)?;
        if day >= start_day && day <= today {
            let entry = totals.entry((id, day)).or_insert((0.0, 0));
            entry.0 += value;
            entry.1 += 1;
        }
    }
    let mut by_day: HashMap<String, Vec<Sample>> =
        calendar.iter().map(|d| (d.clone(), Vec::new())).collect();
    let mut building_day: HashMap<(String, String), Vec<Sample>> = HashMap::new();
    let mut building_rooms: HashMap<String, Vec<Value>> = HashMap::new();
    let mut by_room = Vec::new();
    for room in &rooms {
        let id = room["id"].as_i64().ok_or("invalid room id")?;
        let mut daily = serde_json::Map::new();
        let mut means = Vec::new();
        for day in &calendar {
            if let Some((sum, count)) = totals.get(&(id, day.clone())) {
                let mean = sum / *count as f64;
                means.push(mean);
                daily.insert(
                    day.clone(),
                    json!({"average":py_round(mean,2),"count":count}),
                );
                by_day.get_mut(day).unwrap().push((
                    mean,
                    room["min_temp"].as_f64().unwrap(),
                    room["max_temp"].as_f64().unwrap(),
                    *count,
                ));
                building_day
                    .entry((room["building"].as_str().unwrap().to_owned(), day.clone()))
                    .or_default()
                    .push((
                        mean,
                        room["min_temp"].as_f64().unwrap(),
                        room["max_temp"].as_f64().unwrap(),
                        *count,
                    ));
            }
        }
        building_rooms
            .entry(room["building"].as_str().unwrap().to_owned())
            .or_default()
            .push(room.clone());
        let avg = if means.is_empty() {
            Value::Null
        } else {
            json!(py_round(means.iter().sum::<f64>() / means.len() as f64, 2))
        };
        by_room.push(json!({"id":id,"name":room["name"],"building":room["building"],"min_temp":room["min_temp"],"max_temp":room["max_temp"],"average":avg,"days_reported":means.len(),"daily":daily}));
    }
    let summarize = |day: &str, samples: &[(f64, f64, f64, i64)], room_count: usize| {
        let vals: Vec<f64> = samples.iter().map(|s| s.0).collect();
        json!({"date":day,"average":if vals.is_empty(){Value::Null}else{json!(py_round(vals.iter().sum::<f64>()/vals.len() as f64,2))},"minimum":vals.iter().copied().reduce(f64::min).map(|v|json!(py_round(v,2))).unwrap_or(Value::Null),"maximum":vals.iter().copied().reduce(f64::max).map(|v|json!(py_round(v,2))).unwrap_or(Value::Null),"rooms_measured":vals.len(),"rooms_total":room_count,"coverage":if room_count==0{0}else{py_round(100.0*vals.len() as f64/room_count as f64,0) as i64},"out_of_range":samples.iter().filter(|s|s.0<s.1||s.0>s.2).count(),"readings_count":samples.iter().map(|s|s.3).sum::<i64>()})
    };
    let series: Vec<Value> = calendar
        .iter()
        .map(|d| summarize(d, by_day.get(d).unwrap(), rooms.len()))
        .collect();
    let mut names: Vec<String> = building_rooms.keys().cloned().collect();
    names.sort();
    let buildings:Vec<Value>=names.iter().map(|name|{let rs=&building_rooms[name];json!({"name":name,"rooms_total":rs.len(),"series":calendar.iter().map(|d|summarize(d,building_day.get(&(name.clone(),d.clone())).map(Vec::as_slice).unwrap_or(&[]),rs.len())).collect::<Vec<_>>()})}).collect();
    let generated_at: String = conn.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%S+00:00',?,'unixepoch')",
        [now],
        |r| r.get(0),
    )?;
    Ok(Json(json!({"timezone":zone,"days":days,"building":building,"rooms_total":rooms.len(),"series":series,"buildings":buildings,"rooms":by_room,"generated_at":generated_at})).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_unsupported_period() {
        let conn = Connection::open_in_memory().unwrap();
        let query = HashMap::from([("days".to_owned(), "8".to_owned())]);
        let response = history(&conn, 0, "", &query).unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
}
