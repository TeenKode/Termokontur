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
    conn.pragma_update(None,"foreign_keys",true)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let result = create_on(&tx,input)?;
    if result.get("error").is_none() { tx.commit()?; }
    Ok(result)
}

pub fn create_on(conn: &Connection, input: &Value) -> Result<Value, Box<dyn Error>> {
    let data = match fields(input) {
        Ok(v) => v,
        Err(message) => return Ok(reject(message)),
    };
    match conn.execute("INSERT INTO rooms(building,floor,name,kind,min_temp,max_temp,created_at) VALUES(?,?,?,?,?,?,strftime('%Y-%m-%dT%H:%M:%S+00:00','now'))",
        params![data.building,data.floor,data.name,data.kind,data.min,data.max]) {
        Ok(_) => {},
        Err(err) if err.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) =>
            return Ok(reject("Кабинет с таким названием уже есть в этом корпусе")),
        Err(err) => return Err(err.into()),
    }
    let room = room_on(conn,conn.last_insert_rowid())?.ok_or("created room missing")?;
    Ok(room)
}

pub fn patch(conn: &mut Connection, input: &Value) -> Result<Value, Box<dyn Error>> {
    conn.pragma_update(None,"foreign_keys",true)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let result = patch_on(&tx,input)?;
    if result.get("error").is_none() { tx.commit()?; }
    Ok(result)
}

pub fn patch_on(conn: &Connection, input: &Value) -> Result<Value, Box<dyn Error>> {
    let id = input.get("room_id").and_then(Value::as_i64).ok_or("room_id must be an integer")?;
    let changes = input.get("patch").and_then(Value::as_object).ok_or("patch must be an object")?;
    let Some(mut room) = room_on(conn,id)? else { return Ok(reject("Кабинет не найден")); };
    let old_active = room["active"].as_i64().ok_or("invalid active flag")?;
    // Validate only supplied values. Existing legacy text is not normalized
    // on an unrelated patch, just as the Python endpoint preserves it.
    for (key,value) in changes {
        let normalized = match key.as_str() {
            "building" | "name" | "kind" | "floor" => {
                let max = match key.as_str() { "kind" => 80, "floor" => 30, _ => 100 };
                match string_field(&input["patch"],key,None,max,key=="floor") {
                    Ok(v) => json!(v),
                    Err(message) => return Ok(reject(message)),
                }
            }
            "min_temp" | "max_temp" => match temperature(&input["patch"],key,0.0) {
                Ok(v) => json!(v),
                Err(message) => return Ok(reject(message)),
            },
            "active" => match value.as_bool().map(i64::from).or_else(|| value.as_i64().filter(|n| *n == 0 || *n == 1)) {
                Some(v) => json!(v),
                None => return Ok(reject("Неверное состояние помещения")),
            },
            _ => continue,
        };
        room[key] = normalized;
    }
    let min = room["min_temp"].as_f64().ok_or("invalid minimum")?;
    let max = room["max_temp"].as_f64().ok_or("invalid maximum")?;
    if min >= max { return Ok(reject("Неверный диапазон температуры")); }
    let data = RoomFields {
        building:room["building"].as_str().ok_or("invalid building")?.to_owned(),
        floor:room["floor"].as_str().ok_or("invalid floor")?.to_owned(),
        name:room["name"].as_str().ok_or("invalid name")?.to_owned(),
        kind:room["kind"].as_str().ok_or("invalid kind")?.to_owned(),
        min,max,active:room["active"].as_i64().ok_or("invalid active flag")?,
    };
    if data.active != old_active {
        conn.execute("INSERT INTO room_activity(room_id,changed_at,active) VALUES(?,strftime('%Y-%m-%dT%H:%M:%S+00:00','now'),?)",params![id,data.active])?;
    }
    match conn.execute("UPDATE rooms SET building=?,floor=?,name=?,kind=?,min_temp=?,max_temp=?,active=? WHERE id=?",
        params![data.building,data.floor,data.name,data.kind,data.min,data.max,data.active,id]) {
        Ok(_) => {},
        Err(err) if err.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) =>
            return Ok(reject("Кабинет с таким названием уже существует")),
        Err(err) => return Err(err.into()),
    }
    let room = room_on(conn,id)?.ok_or("updated room missing")?;
    Ok(room)
}

pub fn bulk(conn: &mut Connection, input: &Value) -> Result<Value, Box<dyn Error>> {
    conn.pragma_update(None,"foreign_keys",true)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let result = bulk_on(&tx,input)?;
    if result.get("error").is_none() { tx.commit()?; }
    Ok(result)
}

pub fn bulk_on(conn: &Connection, input: &Value) -> Result<Value, Box<dyn Error>> {
    use std::collections::HashSet;
    let names = input.get("names").and_then(Value::as_array).ok_or("names must be an array")?;
    if names.is_empty() || names.len() > 250 {
        return Ok(reject("Укажите от 1 до 250 помещений"));
    }
    let mut normalized = Vec::with_capacity(names.len());
    let mut seen = HashSet::new();
    for name in names {
        let Some(name) = name.as_str().map(str::trim) else { return Ok(reject("Проверьте названия помещений")); };
        if name.is_empty() || name.chars().count() > 100 {
            return Ok(reject("Проверьте названия помещений"));
        }
        if !seen.insert(name) {
            return Ok(reject("Повторяющиеся помещения в списке"));
        }
        normalized.push(name);
    }
    let mut template = input.clone();
    template["name"] = json!(normalized[0]);
    // The Python bulk endpoint ignores unknown fields and does not accept an active flag.
    if let Some(obj) = template.as_object_mut() { obj.remove("active"); }
    let data = match fields(&template) {
        Ok(v) => v,
        Err(_) => return Ok(reject("Некорректные параметры помещений")),
    };
    let mut created = 0;
    let mut skipped = Vec::new();
    for name in normalized {
        let changed = conn.execute("INSERT OR IGNORE INTO rooms(building,floor,name,kind,min_temp,max_temp,created_at) VALUES(?,?,?,?,?,?,strftime('%Y-%m-%dT%H:%M:%S+00:00','now'))",
            params![data.building,data.floor,name,data.kind,data.min,data.max])?;
        if changed == 0 { skipped.push(name); } else { created += changed; }
    }
    Ok(json!({"created":created,"skipped":skipped,"total":names.len()}))
}
