//! MAX pairing code issuance, revocation, and staff unbinding.
use super::*;
use axum::http::header;
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::params;
use serde_json::{json, Value};
use std::fmt::Write as _;

fn err(status: StatusCode, detail: &str) -> Response {
    super::error(status, detail)
}

fn validation(errors: Vec<Value>) -> Response {
    super::invalid(errors)
}

fn clean_cell(value: &str) -> String {
    if value.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{value}")
    } else {
        value.to_owned()
    }
}

fn csv_row(out: &mut String, fields: &[String]) {
    for (index, field) in fields.iter().enumerate() {
        if index > 0 {
            out.push(';');
        }
        if field.contains([';', '"', '\r', '\n']) {
            out.push('"');
            for ch in field.chars() {
                if ch == '"' {
                    out.push('"');
                }
                out.push(ch);
            }
            out.push('"');
        } else {
            out.push_str(field);
        }
    }
    out.push_str("\r\n");
}

fn secret_code(rng: &SystemRandom) -> Result<String, Box<dyn Error>> {
    let mut bytes = [0u8; 8];
    rng.fill(&mut bytes)
        .map_err(|_| "secure random source failed")?;
    Ok(bytes.iter().fold(String::with_capacity(16), |mut s, b| {
        let _ = write!(s, "{b:02X}");
        s
    }))
}

fn digest_code(code: &str) -> String {
    digest::digest(&digest::SHA256, code.as_bytes())
        .as_ref()
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

pub(super) fn bulk(
    conn: &Connection,
    input: &Value,
    csv: bool,
) -> Result<Response, Box<dyn Error>> {
    let mut errors = Vec::new();
    let ids_value = input.get("room_ids");
    let ids = match ids_value {
        None => {
            errors.push(json!({"type":"missing","loc":["body","room_ids"],"msg":"Field required","input":input}));
            Vec::new()
        }
        Some(v) => match v.as_array() {
            None => {
                errors.push(json!({"type":"list_type","loc":["body","room_ids"],"msg":"Input should be a valid list","input":v}));
                Vec::new()
            }
            Some(items) => {
                if items.is_empty() {
                    errors.push(json!({"type":"too_short","loc":["body","room_ids"],"msg":"List should have at least 1 item after validation, not 0","input":v,"ctx":{"field_type":"List","min_length":1,"actual_length":0}}));
                }
                if items.len() > 250 {
                    errors.push(json!({"type":"too_long","loc":["body","room_ids"],"msg":format!("List should have at most 250 items after validation, not {}",items.len()),"input":v,"ctx":{"field_type":"List","max_length":250,"actual_length":items.len()}}));
                }
                let mut result = Vec::new();
                for (i, item) in items.iter().enumerate() {
                    let parsed = item
                        .as_i64()
                        .or_else(|| item.as_str().and_then(super::integer))
                        .or_else(|| item.as_bool().map(i64::from))
                        .or_else(|| {
                            item.as_f64()
                                .filter(|n| {
                                    n.fract() == 0.0
                                        && *n >= i64::MIN as f64
                                        && *n < i64::MAX as f64
                                })
                                .map(|n| n as i64)
                        });
                    match parsed {
                        None if item.is_string() => errors.push(json!({"type":"int_parsing","loc":["body","room_ids",i],"msg":"Input should be a valid integer, unable to parse string as an integer","input":item})),
                        None => errors.push(json!({"type":"int_type","loc":["body","room_ids",i],"msg":"Input should be a valid integer","input":item})),
                        Some(n) if n<=0 => errors.push(json!({"type":"greater_than","loc":["body","room_ids",i],"msg":"Input should be greater than 0","input":item,"ctx":{"gt":0}})),
                        Some(n)=>result.push(n),
                    }
                }
                result
            }
        },
    };
    let validity = match input.get("validity_minutes") {
        None => 1440,
        Some(v) => match v
            .as_i64()
            .or_else(|| v.as_str().and_then(super::integer))
            .or_else(|| v.as_bool().map(i64::from))
        {
            Some(n) if [30, 120, 1440, 10080].contains(&n) => n,
            Some(n) => {
                errors.push(json!({"type":"literal_error","loc":["body","validity_minutes"],"msg":"Input should be 30, 120, 1440 or 10080","input":v,"ctx":{"expected":"30, 120, 1440 or 10080"}}));
                n
            }
            None => {
                errors.push(json!({"type":"literal_error","loc":["body","validity_minutes"],"msg":"Input should be 30, 120, 1440 or 10080","input":v,"ctx":{"expected":"30, 120, 1440 or 10080"}}));
                1440
            }
        },
    };
    if !errors.is_empty() {
        return Ok(validation(errors));
    }
    let mut unique = std::collections::HashSet::new();
    if ids.iter().any(|id| !unique.insert(*id)) {
        return Ok(err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Выберите от 1 до 250 уникальных кабинетов",
        ));
    }
    let mut rooms = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id,building,floor,name FROM rooms WHERE active=1 ORDER BY building,name,id",
        )?;
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })? {
            let room = row?;
            if unique.contains(&room.0) {
                rooms.push(room);
            }
        }
    }
    if rooms.len() != ids.len() {
        return Ok(err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Часть кабинетов отсутствует или отключена",
        ));
    }
    let modifier = format!("+{validity} minutes");
    let expires: String = conn.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%S+00:00','now',?1)",
        params![modifier],
        |r| r.get(0),
    )?;
    conn.execute(
        "DELETE FROM pairing_codes WHERE expires_at<=strftime('%Y-%m-%dT%H:%M:%S+00:00','now')",
        [],
    )?;
    for id in &ids {
        conn.execute("DELETE FROM pairing_codes WHERE room_id=?", params![id])?;
    }
    let rng = SystemRandom::new();
    let mut issued = Vec::new();
    for (id, building, floor, name) in rooms {
        let code = secret_code(&rng)?;
        conn.execute(
            "INSERT INTO pairing_codes(digest,room_id,expires_at) VALUES(?,?,?)",
            params![digest_code(&code), id, expires],
        )?;
        issued.push(json!({"id":id,"building":building,"floor":floor,"name":name,"code":code,"expires_at":expires}));
    }
    if csv {
        let mut body = String::from("\u{feff}");
        csv_row(
            &mut body,
            &[
                "Корпус".into(),
                "Этаж".into(),
                "Кабинет".into(),
                "ID кабинета".into(),
                "Код MAX".into(),
                "Команда боту".into(),
                "Действует до (UTC)".into(),
                "Ответственный (для заполнения)".into(),
            ],
        );
        for room in &issued {
            let code = room["code"].as_str().unwrap_or_default();
            csv_row(
                &mut body,
                &[
                    clean_cell(room["building"].as_str().unwrap_or_default()),
                    clean_cell(room["floor"].as_str().unwrap_or_default()),
                    clean_cell(room["name"].as_str().unwrap_or_default()),
                    room["id"].to_string(),
                    code.to_owned(),
                    format!("/bind {code}"),
                    room["expires_at"].as_str().unwrap_or_default().to_owned(),
                    String::new(),
                ],
            );
        }
        Ok((
            [
                (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
                (
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"termokontur-max-codes.csv\"",
                ),
                (header::CACHE_CONTROL, "no-store, no-cache, max-age=0"),
                (header::PRAGMA, "no-cache"),
            ],
            body,
        )
            .into_response())
    } else {
        let response = (
            [(header::CACHE_CONTROL, "no-store, no-cache, max-age=0")],
            Json(json!({"codes":issued})),
        )
            .into_response();
        Ok(response)
    }
}

pub(super) fn room(
    conn: &Connection,
    id: &str,
    user: Option<&str>,
    create: bool,
) -> Result<Response, Box<dyn Error>> {
    let Some(room_id) = super::integer(id) else {
        return Ok(invalid(vec![integer_error("path", "room_id", id)]));
    };
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM rooms WHERE id=?)",
        params![room_id],
        |r| r.get(0),
    )?;
    if create && (!exists || room_id <= 0) {
        return Ok(err(
            StatusCode::NOT_FOUND,
            if room_id <= 0 {
                "Некорректный ID кабинета"
            } else {
                "Часть кабинетов отсутствует или отключена"
            },
        ));
    }
    if !exists {
        return Ok(err(StatusCode::NOT_FOUND, "Кабинет не найден"));
    }
    if let Some(user_id) = user {
        let deleted = conn.execute(
            "DELETE FROM max_bindings WHERE user_id=? AND room_id=?",
            params![user_id, room_id],
        )?;
        if deleted == 0 {
            return Ok(err(StatusCode::NOT_FOUND, "Привязка MAX не найдена"));
        }
        conn.execute("UPDATE max_binding_periods SET ends_at=strftime('%Y-%m-%dT%H:%M:%S+00:00','now') WHERE user_id=? AND room_id=? AND ends_at IS NULL",params![user_id,room_id])?;
        return Ok(Json(json!({"removed":true})).into_response());
    }
    if create {
        let active: bool = conn.query_row(
            "SELECT active FROM rooms WHERE id=?",
            params![room_id],
            |r| r.get(0),
        )?;
        if !active {
            return Ok(err(
                StatusCode::NOT_FOUND,
                "Часть кабинетов отсутствует или отключена",
            ));
        }
        let code = secret_code(&SystemRandom::new())?;
        let expires: String = conn.query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%S+00:00','now','+30 minutes')",
            [],
            |r| r.get(0),
        )?;
        conn.execute(
            "DELETE FROM pairing_codes WHERE expires_at<=strftime('%Y-%m-%dT%H:%M:%S+00:00','now')",
            [],
        )?;
        conn.execute(
            "DELETE FROM pairing_codes WHERE room_id=?",
            params![room_id],
        )?;
        conn.execute(
            "INSERT INTO pairing_codes(digest,room_id,expires_at) VALUES(?,?,?)",
            params![digest_code(&code), room_id, expires],
        )?;
        return Ok(Json(json!({"code":code,"expires_in_minutes":30})).into_response());
    }
    let removed = conn.execute(
        "DELETE FROM pairing_codes WHERE room_id=?",
        params![room_id],
    )? > 0;
    Ok(Json(json!({"revoked":removed})).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn generated_codes_are_hexadecimal_and_hashes_are_one_way() {
        let code = secret_code(&SystemRandom::new()).unwrap();
        assert_eq!(code.len(), 16);
        assert!(code
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'A'..=b'F')));
        assert_eq!(
            digest_code("AB"),
            "38164fbd17603d73f696b8b4d72664d735bb6a7c88577687fd2ae33fd6964153"
        );
    }
    #[test]
    fn protects_csv_formula_cells_and_uses_semicolons() {
        assert_eq!(clean_cell("=cmd"), "'=cmd");
        let mut out = String::new();
        csv_row(&mut out, &["a;b".into(), "x".into()]);
        assert_eq!(out, "\"a;b\";x\r\n");
    }
}
