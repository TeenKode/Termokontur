//! MAX inline menu and daily corrections. All writes run on the incoming event's transaction.
use super::*;
use rusqlite::OptionalExtension;

type MenuResult<T> = Result<T, Box<dyn Error + Send + Sync>>;
const PAGE: usize = 20;
const INVALID: &str = "Эта кнопка устарела. Выберите действие заново.";
const DENIED: &str = "Кабинет отключён или недоступен.";
const RANGE: &str = "Укажите температуру числом от −40 до 60 °C, например 21,5.";

struct Day {
    key: String,
    start: String,
    end: String,
}

fn today(conn: &Connection) -> MenuResult<Day> {
    let zone = offline_http::local_time::local_zone(conn)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
    let (start, end) = offline_http::local_time::day_bounds(&zone, now)?;
    Ok(Day {
        key: offline_http::local_time::local_day(&zone, now)?.replace('-', ""),
        start: offline_http::updates_http::unix_to_iso(start),
        end: offline_http::updates_http::unix_to_iso(end),
    })
}

fn set(
    conn: &Connection,
    user: &str,
    day: &Day,
    mode: &str,
    room: Option<i64>,
    page: usize,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO max_user_sessions(user_id,mode,room_id,page,local_day)
        VALUES(?,?,?,?,?) ON CONFLICT(user_id) DO UPDATE SET mode=excluded.mode,
        room_id=excluded.room_id,page=excluded.page,local_day=excluded.local_day",
        params![user, mode, room, page, day.key],
    )?;
    Ok(())
}

fn state(
    conn: &Connection,
    user: &str,
    day: &Day,
) -> rusqlite::Result<(String, Option<i64>, usize)> {
    Ok(conn
        .query_row(
            "SELECT mode,room_id,page FROM max_user_sessions WHERE user_id=? AND local_day=?",
            params![user, day.key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .unwrap_or_default())
}

fn button(text: &str, payload: &str) -> Value {
    json!({"type":"callback","text":text,"payload":payload})
}

pub(super) fn keyboard(conn: &Connection, user: &str) -> MenuResult<Value> {
    let day = today(conn)?;
    let (mode, room, page) = state(conn, user, &day)?;
    let mut rows = vec![
        vec![button("Отправить", "tk:send")],
        vec![
            button("📊 Показания", "tk:today"),
            button("🏫 Кабинеты", "tk:rooms"),
        ],
    ];
    let action = if mode.starts_with("change") { "c" } else { "s" };
    let key = day.key;
    match mode.as_str() {
        "send_room" | "change_room" => {
            let rooms = bound_rooms(conn, user);
            let offset = page.saturating_mul(PAGE);
            for (id, building, name) in rooms.iter().skip(offset).take(PAGE) {
                let label: String = format!("{building} / {name}").chars().take(60).collect();
                rows.push(vec![button(
                    &label,
                    &format!("tk:room:{action}:{id}:{key}"),
                )]);
            }
            let mut nav = Vec::new();
            if page > 0 {
                nav.push(button(
                    "⬅️ Назад",
                    &format!("tk:page:{action}:{}:{key}", page - 1),
                ));
            }
            if rooms.len() > offset.saturating_add(PAGE) {
                nav.push(button(
                    "Далее ➡️",
                    &format!("tk:page:{action}:{}:{key}", page + 1),
                ));
            }
            if !nav.is_empty() {
                rows.push(nav);
            }
        }
        "send_value" | "change_value" => {
            if let Some(id) = room {
                let choices: Vec<_> = (36..=52)
                    .map(|n| {
                        let v = f64::from(n) / 2.;
                        button(
                            &format!("{v}°"),
                            &format!("tk:value:{action}:{id}:{key}:{v}"),
                        )
                    })
                    .collect();
                rows.extend(choices.chunks(3).map(|chunk| chunk.to_vec()));
                rows.push(vec![button(
                    "⌨️ Ввести вручную",
                    &format!("tk:manual:{action}:{id}:{key}"),
                )]);
            }
        }
        "send_manual" | "change_manual" | "bind" => rows.push(vec![button("Отмена", "tk:home")]),
        _ => {}
    }
    Ok(json!([{"type":"inline_keyboard","payload":{"buttons":rows}}]))
}

struct Reading {
    id: i64,
    value: f64,
    source: String,
    at: String,
}

fn current(conn: &Connection, room: i64, day: &Day) -> rusqlite::Result<Option<Reading>> {
    conn.query_row(
        "SELECT id,value,source,observed_at FROM readings WHERE room_id=? AND observed_at>=?
        AND observed_at<? ORDER BY observed_at DESC,id DESC LIMIT 1",
        params![room, day.start, day.end],
        |r| {
            Ok(Reading {
                id: r.get(0)?,
                value: r.get(1)?,
                source: r.get(2)?,
                at: r.get(3)?,
            })
        },
    )
    .optional()
}

fn choose(conn: &Connection, user: &str, day: &Day, room: i64) -> MenuResult<String> {
    let Some((_, building, name)) = bound_rooms(conn, user).into_iter().find(|r| r.0 == room)
    else {
        return Ok(DENIED.into());
    };
    match current(conn, room, day)? {
        Some(r) if r.source != "max" => {
            set(conn, user, day, "", None, 0)?;
            Ok(format!("Для {building} / {name} уже есть показание от датчика или администратора. Изменить его через MAX нельзя."))
        }
        Some(r) => {
            set(conn, user, day, "change_value", Some(room), 0)?;
            Ok(format!("{building} / {name}: сегодня уже передано {} °C. Выберите новое значение для исправления. История сохранится.",r.value))
        }
        None => {
            set(conn, user, day, "send_value", Some(room), 0)?;
            Ok(format!(
                "🌡️ {building} / {name}. Выберите температуру или введите вручную."
            ))
        }
    }
}

pub(super) fn write(
    conn: &Connection,
    user: &str,
    room: i64,
    raw: &str,
    event: &str,
    change: bool,
) -> MenuResult<String> {
    let day = today(conn)?;
    if !bound_rooms(conn, user).iter().any(|r| r.0 == room) {
        return Ok(DENIED.into());
    }
    let Some(value) = parse_temp(raw) else {
        return Ok(RANGE.into());
    };
    let seen: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM readings WHERE external_id=?1
        UNION ALL SELECT 1 FROM max_reading_corrections WHERE event_id=?1)",
        [event],
        |r| r.get(0),
    )?;
    if seen {
        return Ok("Это событие уже обработано.".into());
    }
    let now = utc_now_iso();
    match current(conn, room, &day)? {
        Some(r) if change && r.source == "max" => {
            if r.value == value {
                return Ok(format!("Показание не изменилось: {value} °C."));
            }
            conn.execute("INSERT INTO max_reading_corrections(event_id,user_id,reading_id,old_value,new_value,old_observed_at,corrected_at)
                VALUES(?,?,?,?,?,?,?)",params![event,user,r.id,r.value,value,r.at,now])?;
            conn.execute(
                "UPDATE readings SET value=?,observed_at=? WHERE id=?",
                params![value, now, r.id],
            )?;
        }
        None if !change => {
            conn.execute(
                "INSERT INTO readings(room_id,value,observed_at,source,reporter,external_id)
                VALUES(?,?,?,'max',?,?)",
                params![room, value, now, format!("MAX:{user}"), event],
            )?;
        }
        _ => return choose(conn, user, &day, room),
    }
    set(conn, user, &day, "", None, 0)?;
    Ok(format!("✅ Показание сохранено: {value} °C."))
}

pub(super) fn callback(
    conn: &Connection,
    user: &str,
    payload: &str,
    event: &str,
) -> MenuResult<String> {
    let day = today(conn)?;
    let parts: Vec<_> = payload.split(':').collect();
    let rooms = bound_rooms(conn, user);
    let reset = || set(conn, user, &day, "", None, 0);
    match parts.as_slice() {
        ["tk", "home"] => {
            reset()?;
            Ok("📋 Выберите действие:".into())
        }
        ["tk", "today"] => {
            reset()?;
            Ok(interpret(conn, user, "/today", event))
        }
        ["tk", "rooms"] if !rooms.is_empty() => {
            reset()?;
            Ok(interpret(conn, user, "/rooms", event))
        }
        ["tk", "send" | "change" | "bind" | "rooms"] if rooms.is_empty() || parts[1] == "bind" => {
            set(conn, user, &day, "bind", None, 0)?;
            Ok("🔗 Отправьте код кабинета, полученный у администратора.".into())
        }
        ["tk", "send" | "change"] => {
            if rooms.len() == 1 {
                return choose(conn, user, &day, rooms[0].0);
            }
            set(
                conn,
                user,
                &day,
                if parts[1] == "send" {
                    "send_room"
                } else {
                    "change_room"
                },
                None,
                0,
            )?;
            Ok("🏫 Выберите кабинет:".into())
        }
        ["tk", action, "s" | "c", number, date, ..] => {
            if *date != day.key {
                reset()?;
                return Ok(INVALID.into());
            }
            let Ok(id) = number.parse::<i64>() else {
                return Ok(INVALID.into());
            };
            let change = parts[2] == "c";
            match *action {
                "page" if id >= 0 && (id as usize).saturating_mul(PAGE) < rooms.len() => {
                    set(
                        conn,
                        user,
                        &day,
                        if change { "change_room" } else { "send_room" },
                        None,
                        id as usize,
                    )?;
                    Ok("🏫 Выберите кабинет:".into())
                }
                "room" => choose(conn, user, &day, id),
                "manual" if rooms.iter().any(|r| r.0 == id) => {
                    set(
                        conn,
                        user,
                        &day,
                        if change {
                            "change_manual"
                        } else {
                            "send_manual"
                        },
                        Some(id),
                        0,
                    )?;
                    Ok(RANGE.into())
                }
                "value" if parts.len() == 6 => write(
                    conn,
                    user,
                    id,
                    parts[5],
                    &format!("max:callback:{event}"),
                    change,
                ),
                _ => Ok(INVALID.into()),
            }
        }
        _ => Ok(INVALID.into()),
    }
}

pub(super) fn message(
    conn: &Connection,
    user: &str,
    text: &str,
    event: &str,
) -> MenuResult<String> {
    let raw = text.trim();
    let day = today(conn)?;
    let (mode, room, _) = state(conn, user, &day)?;
    if !raw.starts_with('/') {
        if matches!(raw.to_lowercase().as_str(), "меню" | "главное меню") {
            return callback(conn, user, "tk:home", event);
        }
        if let (Some(id), "send_manual" | "change_manual") = (room, mode.as_str()) {
            return write(
                conn,
                user,
                id,
                raw,
                &format!("max:message:{event}"),
                mode == "change_manual",
            );
        }
        if mode == "bind" && raw.len() == 16 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(interpret(conn, user, &format!("/bind {raw}"), event));
        }
    }
    Ok(interpret(conn, user, raw, event))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_and_manual_correction_share_one_reading_with_audit() {
        let mut db = Connection::open_in_memory().unwrap();
        crate::db_init::migrate(&mut db).unwrap();
        let conn = db.transaction().unwrap();
        conn.execute_batch("INSERT INTO rooms(id,building,name,created_at) VALUES(1,'A','101','2026-01-01T00:00:00+00:00');
            INSERT INTO max_bindings VALUES('42',1),('43',1);").unwrap();
        assert!(callback(&conn, "42", "tk:send", "e1")
            .unwrap()
            .contains("101"));
        let keys = keyboard(&conn, "42").unwrap();
        let day = today(&conn).unwrap().key;
        let value = format!("tk:value:s:1:{day}:21.5");
        assert!(keys.to_string().contains(&value));
        assert!(callback(&conn, "42", &value, "e2")
            .unwrap()
            .contains("21.5"));
        assert!(callback(&conn, "42", &value, "e2")
            .unwrap()
            .contains("обработано"));
        assert!(callback(&conn, "43", "tk:send", "e3")
            .unwrap()
            .contains("исправления"));
        let _ = callback(&conn, "43", &format!("tk:manual:c:1:{day}"), "e4").unwrap();
        assert_eq!(message(&conn, "43", "-45", "e5").unwrap(), RANGE);
        assert!(message(&conn, "43", "22,5", "e6").unwrap().contains("22.5"));
        let row: (i64, String, f64) = conn
            .query_row("SELECT count(*),reporter,value FROM readings", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(row, (1, "MAX:42".to_owned(), 22.5));
        assert_eq!(
            conn.query_row(
                "SELECT old_value FROM max_reading_corrections WHERE user_id='43'",
                [],
                |r| r.get::<_, f64>(0)
            )
            .unwrap(),
            21.5
        );
        assert_eq!(
            callback(&conn, "42", "tk:value:c:1:20000101:30", "e7").unwrap(),
            INVALID
        );
    }
}
