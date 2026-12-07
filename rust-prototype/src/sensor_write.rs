//! Sensor configuration and administrative writes inside the caller's transaction.
use rusqlite::{Connection,OptionalExtension,params};
use serde_json::{Value,Map,json};
use std::error::Error;
pub type Outcome = (u16,Value);

fn error(status:u16,detail:&str)->Outcome { (status,json!({"detail":detail})) }
fn validation(errors:Vec<Value>)->Outcome { (422,json!({"detail":errors})) }

const FIELDS:[(&str,i64,i64,i64);10]=[
    ("version",1,1,2147483647),("measure_s",1800,1,604800),("send_s",86400,1,604800),
    ("cool_s",1800,0,86400),("wifi_budget_s",45,1,600),("wifi_min_mv",0,0,4200),
    ("cutoff_mv",3300,3000,4200),("ota_min_mv",3600,0,4200),("tx_qdbm",34,8,78),
    ("adc_scale_ppm",2000000,1600000,2400000),
];

fn extra_fields(input:&Map<String,Value>,allowed:&[&str],errors:&mut Vec<Value>) {
    for (name,value) in input {
        if !allowed.contains(&name.as_str()) {
            errors.push(json!({"type":"extra_forbidden","loc":["body",name],"msg":"Extra inputs are not permitted","input":value}));
        }
    }
}

pub fn config(input:&Map<String,Value>)->Result<Value,Vec<Value>> {
    let mut result=Map::new();
    let mut errors=Vec::new();
    for (name,default,min,max) in FIELDS {
        match input.get(name) {
            None=>{result.insert(name.into(),json!(default));},
            Some(value)=>match value.as_i64() {
                None=>errors.push(json!({"type":"int_type","loc":["body",name],"msg":"Input should be a valid integer","input":value})),
                Some(n) if n<min=>errors.push(json!({"type":"greater_than_equal","loc":["body",name],"msg":format!("Input should be greater than or equal to {min}"),"input":value,"ctx":{"ge":min}})),
                Some(n) if n>max=>errors.push(json!({"type":"less_than_equal","loc":["body",name],"msg":format!("Input should be less than or equal to {max}"),"input":value,"ctx":{"le":max}})),
                Some(n)=>{result.insert(name.into(),json!(n));},
            }
        }
    }
    match input.get("enabled") {
        None=>{result.insert("enabled".into(),json!(true));},
        Some(v) if v.is_boolean()=>{result.insert("enabled".into(),v.clone());},
        Some(v)=>errors.push(json!({"type":"bool_type","loc":["body","enabled"],"msg":"Input should be a valid boolean","input":v})),
    }
    let mut allowed:Vec<&str>=FIELDS.iter().map(|f|f.0).collect();
    allowed.push("enabled");
    extra_fields(input,&allowed,&mut errors);
    if !errors.is_empty(){return Err(errors);}
    let mut result=Value::Object(result);
    let cutoff=result["cutoff_mv"].as_i64().unwrap_or(3300);
    let wifi=result["wifi_min_mv"].as_i64().unwrap_or_default();
    let ota=result["ota_min_mv"].as_i64().unwrap_or_default();
    if wifi!=0 {result["wifi_min_mv"]=json!(wifi.max(cutoff));}
    result["ota_min_mv"]=json!(ota.max(cutoff).max(3300));
    Ok(result)
}

fn event(conn:&Connection,id:&str,kind:&str,detail:&str)->rusqlite::Result<()> {
    conn.execute("INSERT INTO sensor_events(device_id,at,kind,detail) VALUES(?,unixepoch(),?,?)",params![id,kind,detail])?;
    conn.execute("DELETE FROM sensor_events WHERE device_id=? AND id NOT IN (SELECT id FROM sensor_events WHERE device_id=? ORDER BY id DESC LIMIT 200)",params![id,id])?;
    Ok(())
}

pub fn configure(conn:&Connection,id:&str,input:&Map<String,Value>)->Result<Outcome,Box<dyn Error>> {
    let mut value=match config(input){Ok(v)=>v,Err(e)=>return Ok(validation(e))};
    let row:Option<(String,String,i64)>=conn.query_row("SELECT model,config,config_version FROM sensor_devices WHERE id=?",[id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
    let Some((model,raw,applied))=row else{return Ok(error(404,"Датчик не найден"));};
    if model!="c3-sht40-v1" {return Ok(error(410,"Поддержка модели завершена. История показаний доступна в карточке."));}
    let previous:Value=serde_json::from_str(&raw)?;
    let old=previous["version"].as_i64().ok_or("invalid config version")?;
    let latest=old.max(applied);
    if latest>=2147483647 {return Ok(error(409,"Исчерпан диапазон версий настроек датчика"));}
    let next=latest+1;
    conn.execute("INSERT OR IGNORE INTO sensor_config_history(device_id,version,config) VALUES(?,?,?)",params![id,old,raw])?;
    value["version"]=json!(next);
    conn.execute("UPDATE sensor_devices SET config=? WHERE id=?",params![value.to_string(),id])?;
    event(conn,id,"config",&format!("Ожидает доставки: версия {next}"))?;
    Ok((200,value))
}

pub fn patch(conn:&Connection,id:&str,input:&Map<String,Value>)->Result<Outcome,Box<dyn Error>> {
    let mut errors=Vec::new();
    let original=Value::Object(input.clone());
    let name=match input.get("name") {
        None=>{errors.push(json!({"type":"missing","loc":["body","name"],"msg":"Field required","input":original}));None},
        Some(v)=>match v.as_str() {
            None=>{errors.push(json!({"type":"string_type","loc":["body","name"],"msg":"Input should be a valid string","input":v}));None},
            Some(s) if s.is_empty()=>{errors.push(json!({"type":"string_too_short","loc":["body","name"],"msg":"String should have at least 1 character","input":v,"ctx":{"min_length":1}}));None},
            Some(s) if s.chars().count()>100=>{errors.push(json!({"type":"string_too_long","loc":["body","name"],"msg":"String should have at most 100 characters","input":v,"ctx":{"max_length":100}}));None},
            Some(s)=>Some(s.trim()),
        },
    };
    let room=match input.get("room_id") {
        None=>{errors.push(json!({"type":"missing","loc":["body","room_id"],"msg":"Field required","input":original}));None},
        Some(v)=>match v.as_i64() {
            None=>{errors.push(json!({"type":"int_type","loc":["body","room_id"],"msg":"Input should be a valid integer","input":v}));None},
            Some(n) if n<=0=>{errors.push(json!({"type":"greater_than","loc":["body","room_id"],"msg":"Input should be greater than 0","input":v,"ctx":{"gt":0}}));None},
            Some(n)=>Some(n),
        },
    };
    let enabled=match input.get("enabled") {
        None=>{errors.push(json!({"type":"missing","loc":["body","enabled"],"msg":"Field required","input":original}));None},
        Some(v)=>match v.as_bool() {
            None=>{errors.push(json!({"type":"bool_type","loc":["body","enabled"],"msg":"Input should be a valid boolean","input":v}));None},
            Some(b)=>Some(b),
        }
    };
    extra_fields(input,&["name","room_id","enabled"],&mut errors);
    if !errors.is_empty(){return Ok(validation(errors));}
    let (name,room,enabled)=(name.ok_or("missing name")?,room.ok_or("missing room")?,enabled.ok_or("missing enabled")?);
    let current:Option<(String,i64)>=conn.query_row("SELECT model,room_id FROM sensor_devices WHERE id=?",[id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((model,old_room))=current else{return Ok(error(404,"Датчик не найден"));};
    if model!="c3-sht40-v1"{return Ok(error(410,"Поддержка модели завершена. История показаний доступна в карточке."));}
    let active:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM rooms WHERE id=? AND active=1)",[room],|r|r.get(0))?;
    if !active{return Ok(error(422,"Выберите активное помещение"));}
    if old_room!=room {
        conn.execute("INSERT OR IGNORE INTO sensor_room_history VALUES(?,0,?)",params![id,old_room])?;
        conn.execute("INSERT INTO sensor_room_history VALUES(?,unixepoch(),?) ON CONFLICT(device_id,starts_at) DO UPDATE SET room_id=excluded.room_id",params![id,room])?;
    }
    if !enabled||old_room!=room {conn.execute("DELETE FROM sensor_boot_debug WHERE device_id=?",[id])?;}
    conn.execute("UPDATE sensor_devices SET name=?,room_id=?,enabled=? WHERE id=?",params![name,room,enabled,id])?;
    event(conn,id,"updated","Изменены имя, помещение или доступ")?;
    Ok((200,json!({"ok":true})))
}
