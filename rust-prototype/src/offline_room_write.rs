//! Room creation and patching on disposable SQLite copies.
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::error::Error;

fn reject(detail: &str) -> Value { json!({"error":detail}) }

fn room_on(conn: &Connection, id: i64) -> rusqlite::Result<Option<Value>> {
    conn.query_row("SELECT id,building,floor,name,kind,min_temp,max_temp,active,created_at FROM rooms WHERE id=?", [id], |r| {
        Ok(json!({"id":r.get::<_,i64>(0)?, "building":r.get::<_,String>(1)?,
            "floor":r.get::<_,String>(2)?, "name":r.get::<_,String>(3)?,
            "kind":r.get::<_,String>(4)?, "min_temp":r.get::<_,f64>(5)?,
            "max_temp":r.get::<_,f64>(6)?, "active":r.get::<_,i64>(7)?,
            "created_at":r.get::<_,String>(8)?}))
    }).optional()
}

struct RoomFields {
    building: String, floor: String, name: String, kind: String,
    min: f64, max: f64, active: i64,
}

fn string_field(input: &Value, name: &str, default: Option<&str>, max: usize, allow_empty: bool) -> Result<String, &'static str> {
    let value = match input.get(name) {
        Some(v) => v.as_str().ok_or("Заполните обязательные поля")?,
        None => default.ok_or("Заполните обязательные поля")?,
    };
    if value.chars().count() > max { return Err("Недопустимая длина поля"); }
    let value = value.trim();
    if value.is_empty() && !allow_empty { return Err("Поле не может быть пустым"); }
    Ok(value.to_owned())
}

fn temperature(input: &Value, name: &str, default: f64) -> Result<f64, &'static str> {
    let value = match input.get(name) {
        Some(v) => v.as_f64().ok_or("Неверный диапазон температуры")?,
        None => default,
    };
    if !value.is_finite() || !(-40.0..=60.0).contains(&value) { return Err("Неверный диапазон температуры"); }
    Ok(value)
}

fn fields(input: &Value) -> Result<RoomFields, &'static str> {
    let min = temperature(input, "min_temp", 18.0)?;
    let max = temperature(input, "max_temp", 24.0)?;
    if min >= max { return Err("Неверный диапазон температуры"); }
    let active = match input.get("active") {
        None => 1,
        Some(v) => v.as_bool().map(i64::from).or_else(|| v.as_i64().filter(|n| *n == 0 || *n == 1))
            .ok_or("Неверное состояние помещения")?,
    };
    Ok(RoomFields {
        building:string_field(input,"building",None,100,false)?,
        floor:string_field(input,"floor",Some(""),30,true)?,
        name:string_field(input,"name",None,100,false)?,
        kind:string_field(input,"kind",Some("Кабинет"),80,false)?,
        min,max,active,
    })
}

pub fn create(conn: &mut Connection, input: &Value) -> Result<Value, Box<dyn Error>> {
    let data = match fields(input) {
        Ok(v) => v,
        Err(message) => return Ok(reject(message)),
    };
    conn.pragma_update(None,"foreign_keys",true)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    match tx.execute("INSERT INTO rooms(building,floor,name,kind,min_temp,max_temp,created_at) VALUES(?,?,?,?,?,?,strftime('%Y-%m-%dT%H:%M:%S+00:00','now'))",
        params![data.building,data.floor,data.name,data.kind,data.min,data.max]) {
        Ok(_) => {},
        Err(err) if err.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) =>
            return Ok(reject("Кабинет с таким названием уже есть в этом корпусе")),
        Err(err) => return Err(err.into()),
    }
    let room = room_on(&tx,tx.last_insert_rowid())?.ok_or("created room missing")?;
    tx.commit()?;
    Ok(room)
}

pub fn patch(conn: &mut Connection, input: &Value) -> Result<Value, Box<dyn Error>> {
    let id = input.get("room_id").and_then(Value::as_i64).ok_or("room_id must be an integer")?;
    let changes = input.get("patch").and_then(Value::as_object).ok_or("patch must be an object")?;
    conn.pragma_update(None,"foreign_keys",true)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(mut room) = room_on(&tx,id)? else { return Ok(reject("Кабинет не найден")); };
    let old_active = room["active"].as_i64().ok_or("invalid active flag")?;
    for (key,value) in changes {
        if matches!(key.as_str(),"building"|"floor"|"name"|"kind"|"min_temp"|"max_temp"|"active") {
            room[key] = value.clone();
        }
    }
    let data = match fields(&room) {
        Ok(v) => v,
        Err(message) => return Ok(reject(message)),
    };
    if data.active != old_active {
        tx.execute("INSERT INTO room_activity(room_id,changed_at,active) VALUES(?,strftime('%Y-%m-%dT%H:%M:%S+00:00','now'),?)",params![id,data.active])?;
    }
    match tx.execute("UPDATE rooms SET building=?,floor=?,name=?,kind=?,min_temp=?,max_temp=?,active=? WHERE id=?",
        params![data.building,data.floor,data.name,data.kind,data.min,data.max,data.active,id]) {
        Ok(_) => {},
        Err(err) if err.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) =>
            return Ok(reject("Кабинет с таким названием уже существует")),
        Err(err) => return Err(err.into()),
    }
    let room = room_on(&tx,id)?.ok_or("updated room missing")?;
    tx.commit()?;
    Ok(room)
}
