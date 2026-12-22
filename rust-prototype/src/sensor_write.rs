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
    match input.get("sleep_led_s") {
        None=>{result.insert("sleep_led_s".into(),json!(30));},
        Some(v) if matches!(v.as_i64(),Some(0|10|30))=>{result.insert("sleep_led_s".into(),v.clone());},
        Some(v) if v.as_i64().is_none()=>errors.push(json!({"type":"int_type","loc":["body","sleep_led_s"],"msg":"Input should be a valid integer","input":v})),
        Some(v)=>errors.push(json!({"type":"value_error","loc":["body","sleep_led_s"],"msg":"Value error, Выберите 0, 10 или 30 секунд","input":v,"ctx":{"error":{}}})),
    }
    match input.get("enabled") {
        None=>{result.insert("enabled".into(),json!(true));},
        Some(v) if v.is_boolean()=>{result.insert("enabled".into(),v.clone());},
        Some(v)=>errors.push(json!({"type":"bool_type","loc":["body","enabled"],"msg":"Input should be a valid boolean","input":v})),
    }
    let mut allowed:Vec<&str>=FIELDS.iter().map(|f|f.0).collect();
    allowed.extend(["enabled","sleep_led_s"]);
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

pub(crate) fn event(conn:&Connection,id:&str,kind:&str,detail:&str)->rusqlite::Result<()> {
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
    // A pre-feature client editing an existing device must not enable the LED.
    if !input.contains_key("sleep_led_s") {
        value["sleep_led_s"]=previous.get("sleep_led_s").cloned().unwrap_or(json!(0));
    }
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
            Some("")=>{errors.push(json!({"type":"string_too_short","loc":["body","name"],"msg":"String should have at least 1 character","input":v,"ctx":{"min_length":1}}));None},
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

pub(crate) fn random_hex(bytes:usize)->Result<String,Box<dyn Error>> {
    use ring::rand::{SecureRandom,SystemRandom};
    use std::fmt::Write;
    let mut raw=vec![0;bytes];
    SystemRandom::new().fill(&mut raw).map_err(|_|"OS random generator failed")?;
    let mut result=String::with_capacity(bytes*2);
    for byte in raw {write!(result,"{byte:02x}")?;}
    Ok(result)
}

fn supported(conn:&Connection,id:&str)->Result<Option<Outcome>,Box<dyn Error>> {
    let model:Option<String>=conn.query_row("SELECT model FROM sensor_devices WHERE id=?",[id],|r|r.get(0)).optional()?;
    Ok(match model.as_deref() {
        None=>Some(error(404,"Датчик не найден")),
        Some("c3-sht40-v1")=>None,
        Some(_)=>Some(error(410,"Поддержка модели завершена. История показаний доступна в карточке.")),
    })
}

pub fn debug_queue(conn:&Connection,id:&str,input:&Map<String,Value>)->Result<Outcome,Box<dyn Error>> {
    let mut errors=Vec::new();
    let duration=match input.get("duration_s") {
        None=>300,
        Some(v)=>match v.as_i64() {
            Some(n) if [300,900,1800,3600].contains(&n)=>n,
            Some(_)=>{errors.push(json!({"type":"value_error","loc":["body","duration_s"],"msg":"Value error, Выберите 5, 15, 30 или 60 минут","input":v,"ctx":{"error":{}}}));300},
            None=>{errors.push(json!({"type":"int_type","loc":["body","duration_s"],"msg":"Input should be a valid integer","input":v}));300},
        },
    };
    let mut boolean=|name:&str|->bool {
        match input.get(name) {
            None=>true,
            Some(v)=>match v.as_bool() {
                Some(b)=>b,
                None=>{errors.push(json!({"type":"bool_type","loc":["body",name],"msg":"Input should be a valid boolean","input":v}));true},
            }
        }
    };
    let send_now=boolean("send_now");
    let preserve_schedule=boolean("preserve_schedule");
    extra_fields(input,&["duration_s","send_now","preserve_schedule"],&mut errors);
    if !errors.is_empty(){return Ok(validation(errors));}
    if let Some(result)=supported(conn,id)? {return Ok(result);}
    let (room,enabled,hardware,token):(i64,i64,Option<String>,Option<String>)=conn.query_row(
        "SELECT room_id,enabled,hardware_id,token_hash FROM sensor_devices WHERE id=?",[id],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
    let active:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM rooms WHERE id=? AND active=1)",[room],|r|r.get(0))?;
    if !active {return Ok(error(422,"Выберите активное помещение"));}
    if enabled==0||hardware.as_deref().is_none_or(str::is_empty)||token.as_deref().is_none_or(str::is_empty) {
        return Ok(error(409,"Сначала подключите и разрешите датчик"));
    }
    let now:i64=conn.query_row("SELECT unixepoch()",[],|r|r.get(0))?;
    let command=random_hex(16)?;
    conn.execute("INSERT INTO sensor_boot_debug(device_id,command_id,duration_s,send_now,preserve_schedule,expires_at,accepted_at)
        VALUES(?,?,?,?,?,?,NULL) ON CONFLICT(device_id) DO UPDATE SET command_id=excluded.command_id,
        duration_s=excluded.duration_s,send_now=excluded.send_now,preserve_schedule=excluded.preserve_schedule,
        expires_at=excluded.expires_at,accepted_at=NULL",
        params![id,command,duration,send_now,preserve_schedule,now+7*86400])?;
    event(conn,id,"boot_debug","Отладка ожидает доставки при синхронизации")?;
    super::sensor_read::boot_debug(conn,id,now)
}

pub fn debug_cancel(conn:&Connection,id:&str,command:Option<&str>)->Result<Outcome,Box<dyn Error>> {
    if let Some(value)=command {
        if value.len()!=32||!value.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b)) {
            return Ok(validation(vec![json!({"type":"string_pattern_mismatch","loc":["query","command_id"],"msg":"String should match pattern '^[0-9a-f]{32}$'","input":value,"ctx":{"pattern":"^[0-9a-f]{32}$"}})]));
        }
    }
    if let Some(result)=supported(conn,id)? {return Ok(result);}
    let row:Option<(String,Option<i64>)>=conn.query_row("SELECT command_id,accepted_at FROM sensor_boot_debug WHERE device_id=?",[id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    if let Some((current,accepted))=row {
        if command.is_some_and(|value|value!=current) {return Ok(error(409,"Команда изменилась. Обновите состояние датчика."));}
        if accepted.is_some() {return Ok(error(409,"Датчик уже подтвердил команду; отменить сессию таким способом нельзя."));}
        conn.execute("DELETE FROM sensor_boot_debug WHERE device_id=?",[id])?;
        event(conn,id,"boot_debug","Ожидающая команда отладки удалена")?;
    }
    Ok((200,json!({"ok":true})))
}

pub(crate) fn hex(bytes:&[u8])->String {
    use std::fmt::Write;
    let mut result=String::with_capacity(bytes.len()*2);
    for byte in bytes {let _=write!(result,"{byte:02x}");}
    result
}

pub(crate) fn digest(value:&str)->String {
    hex(ring::digest::digest(&ring::digest::SHA256,value.as_bytes()).as_ref())
}

fn enrollment_code()->Result<String,Box<dyn Error>> {
    use ring::rand::{SecureRandom,SystemRandom};
    let mut raw=[0u8;32];
    SystemRandom::new().fill(&mut raw).map_err(|_|"OS random generator failed")?;
    const ALPHABET:&[u8]=b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out=String::with_capacity(43);
    let mut acc=0u32;
    let mut bits=0;
    for byte in raw {
        acc=(acc<<8)|u32::from(byte);
        bits+=8;
        while bits>=6 {
            bits-=6;
            out.push(char::from(ALPHABET[((acc>>bits)&63) as usize]));
        }
    }
    if bits>0 {out.push(char::from(ALPHABET[((acc<<(6-bits))&63) as usize]));}
    Ok(out)
}

pub fn create(conn:&Connection,input:&Map<String,Value>)->Result<Outcome,Box<dyn Error>> {
    let original=Value::Object(input.clone());
    let mut errors=Vec::new();
    let name=match input.get("name") {
        None=>{errors.push(json!({"type":"missing","loc":["body","name"],"msg":"Field required","input":original}));None},
        Some(v)=>match v.as_str(){
            None=>{errors.push(json!({"type":"string_type","loc":["body","name"],"msg":"Input should be a valid string","input":v}));None},
            Some("")=>{errors.push(json!({"type":"string_too_short","loc":["body","name"],"msg":"String should have at least 1 character","input":v,"ctx":{"min_length":1}}));None},
            Some(s) if s.chars().count()>100=>{errors.push(json!({"type":"string_too_long","loc":["body","name"],"msg":"String should have at most 100 characters","input":v,"ctx":{"max_length":100}}));None},
            Some(s)=>Some(s.trim()),
        },
    };
    let room=match input.get("room_id"){
        None=>{errors.push(json!({"type":"missing","loc":["body","room_id"],"msg":"Field required","input":original}));None},
        Some(v)=>match v.as_i64(){
            None=>{errors.push(json!({"type":"int_type","loc":["body","room_id"],"msg":"Input should be a valid integer","input":v}));None},
            Some(n) if n<=0=>{errors.push(json!({"type":"greater_than","loc":["body","room_id"],"msg":"Input should be greater than 0","input":v,"ctx":{"gt":0}}));None},
            Some(n)=>Some(n),
        },
    };
    if let Some(v)=input.get("model") {
        if v!="c3-sht40-v1" {errors.push(json!({"type":"literal_error","loc":["body","model"],"msg":"Input should be 'c3-sht40-v1'","input":v,"ctx":{"expected":"'c3-sht40-v1'"}}));}
    }
    extra_fields(input,&["name","room_id","model"],&mut errors);
    if !errors.is_empty(){return Ok(validation(errors));}
    let room=room.ok_or("missing room")?;
    let name=name.ok_or("missing name")?;
    let active:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM rooms WHERE id=? AND active=1)",[room],|r|r.get(0))?;
    if !active{return Ok(error(422,"Выберите активное помещение"));}
    let defaults:Option<String>=conn.query_row("SELECT value FROM settings WHERE key='sensor_setup_defaults'",[],|r|r.get(0)).optional()?;
    let defaults=defaults.as_deref().map(serde_json::from_str::<Value>).transpose()?.unwrap_or_else(||json!({}));
    let empty=Map::new();
    let cfg=config(defaults.get("config").map(|v|v.as_object().ok_or("invalid stored config")).transpose()?.unwrap_or(&empty)).map_err(|_|"invalid stored configuration")?;
    let sensor_type=defaults.get("sensor_type").map(|v|v.as_str().ok_or("invalid sensor type")).transpose()?.unwrap_or("sht4x");
    if !matches!(sensor_type,"sht4x"|"sht3x"|"aht20"|"bme280"|"bmp280"|"dht11"|"dht22"|"ds18b20"){return Err("invalid stored sensor type".into());}
    let device=format!("tk-{}",random_hex(8)?);
    let code=enrollment_code()?;
    conn.execute("INSERT INTO sensor_devices(id,name,room_id,enrollment_hash,enrollment_until,config,created_at,model,sensor_type)
        VALUES(?,?,?,?,unixepoch()+604800,?,strftime('%Y-%m-%dT%H:%M:%S+00:00','now'),'c3-sht40-v1',?)",
        params![device,name,room,digest(&code),cfg.to_string(),sensor_type])?;
    event(conn,&device,"created","Регистрация разрешена администратором")?;
    Ok((200,json!({"device_id":device,"code":code,"expires_in":604800})))
}

pub fn rekey(conn:&Connection,id:&str)->Result<Outcome,Box<dyn Error>> {
    if let Some(result)=supported(conn,id)? {return Ok(result);}
    conn.execute("DELETE FROM sensor_boot_debug WHERE device_id=?",[id])?;
    let has_identity:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM sensor_identities WHERE device_id=?)",[id],|r|r.get(0))?;
    if has_identity {
        conn.execute("UPDATE sensor_devices SET token_hash=NULL,enrollment_hash=NULL,enrollment_until=0,pending_sensor_type=NULL WHERE id=?",[id])?;
        conn.execute("UPDATE sensor_identities SET state='pending' WHERE device_id=?",[id])?;
        event(conn,id,"rekey","Доступ отозван. Требуется новое разрешение.")?;
        return Ok((200,json!({"device_id":id,"requires_authorization":true})));
    }
    let code=enrollment_code()?;
    conn.execute("UPDATE sensor_devices SET enrollment_hash=?,enrollment_until=unixepoch()+604800,token_hash=NULL,pending_sensor_type=NULL WHERE id=?",params![digest(&code),id])?;
    event(conn,id,"rekey","Ключ отозван. Настройте датчик заново.")?;
    Ok((200,json!({"device_id":id,"code":code,"expires_in":604800})))
}

pub fn enroll(conn:&Connection,input:&Map<String,Value>)->Result<Outcome,Box<dyn Error>> {
    use ring::hmac;
    let mut errors=Vec::new();
    let original=Value::Object(input.clone());
    for (name,pattern) in [("device_id","^tk-[a-f0-9]{16}$"),("code",""),("hardware_id","^[a-f0-9]{12}$"),("model","")] {
        match input.get(name) {
            None=>errors.push(json!({"type":"missing","loc":["body",name],"msg":"Field required","input":original})),
            Some(v)=>match v.as_str(){
                None=>errors.push(json!({"type":"string_type","loc":["body",name],"msg":"Input should be a valid string","input":v})),
                Some(s)=>{
                    let is_hex=|s:&str,n:usize|s.len()==n&&s.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b));
                    let matches=match name {
                        "device_id"=>s.strip_prefix("tk-").is_some_and(|x|is_hex(x,16)),
                        "hardware_id"=>is_hex(s,12),
                        _=>true,
                    };
                    if !matches {
                        errors.push(json!({"type":"string_pattern_mismatch","loc":["body",name],"msg":format!("String should match pattern '{pattern}'"),"input":v,"ctx":{"pattern":pattern}}));
                    } else if name=="code" && s.chars().count()<32 {
                        errors.push(json!({"type":"string_too_short","loc":["body",name],"msg":"String should have at least 32 characters","input":v,"ctx":{"min_length":32}}));
                    } else if name=="code" && s.chars().count()>100 {
                        errors.push(json!({"type":"string_too_long","loc":["body",name],"msg":"String should have at most 100 characters","input":v,"ctx":{"max_length":100}}));
                    } else if name=="model" && s!="c3-sht40-v1" {
                        errors.push(json!({"type":"literal_error","loc":["body",name],"msg":"Input should be 'c3-sht40-v1'","input":v,"ctx":{"expected":"'c3-sht40-v1'"}}));
                    }
                },
            },
        }
    }
    let sensor_type=input.get("sensor_type").and_then(Value::as_str).unwrap_or("sht4x");
    if input.contains_key("sensor_type") && (input["sensor_type"].as_str().is_none()||!matches!(sensor_type,"sht4x"|"sht3x"|"aht20"|"bme280"|"bmp280"|"dht11"|"dht22"|"ds18b20")) {
        let expected="'sht4x', 'sht3x', 'aht20', 'bme280', 'bmp280', 'dht11', 'dht22' or 'ds18b20'";
        errors.push(json!({"type":"literal_error","loc":["body","sensor_type"],"msg":format!("Input should be {expected}"),"input":input["sensor_type"],"ctx":{"expected":expected}}));
    }
    extra_fields(input,&["device_id","code","hardware_id","model","sensor_type"],&mut errors);
    if !errors.is_empty(){return Ok(validation(errors));}
    let id=input["device_id"].as_str().ok_or("missing device")?;
    let code=input["code"].as_str().ok_or("missing code")?;
    let hardware=input["hardware_id"].as_str().ok_or("missing hardware")?;
    if let Some(result)=supported(conn,id)?{return Ok(result);}
    type EnrollmentState=(i64,Option<String>,i64,Option<String>,i64);
    let (enabled,stored,expires,old_hardware,room):EnrollmentState=conn.query_row(
        "SELECT enabled,enrollment_hash,enrollment_until,hardware_id,room_id FROM sensor_devices WHERE id=?",[id],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
    let now:i64=conn.query_row("SELECT unixepoch()",[],|r|r.get(0))?;
    let valid=stored.as_deref().is_some_and(|s|super::offline_http::same_secret(s,&digest(code)));
    if enabled==0||expires<=now||!valid{return Ok(error(403,"Код недействителен; обратитесь к администратору"));}
    let active:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM rooms WHERE id=? AND active=1)",[room],|r|r.get(0))?;
    if !active{return Ok(error(403,"Помещение отключено"));}
    if old_hardware.as_deref().is_some_and(|s|!s.is_empty()&&s!=hardware){return Ok(error(409,"Код уже привязан к другой плате"));}
    let key=hmac::Key::new(hmac::HMAC_SHA256,code.as_bytes());
    let token=hex(hmac::sign(&key,format!("{id}:{hardware}").as_bytes()).as_ref());
    let previous:Option<(String,i64)>=conn.query_row("SELECT id,enabled FROM sensor_devices WHERE hardware_id=? AND id<>?",params![hardware,id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    if let Some((previous,enabled))=previous {
        if enabled==0 {
            conn.execute("UPDATE sensor_devices SET hardware_id=NULL,token_hash=NULL,enrollment_hash=NULL,pending_sensor_type=NULL WHERE id=?",[&previous])?;
            event(conn,&previous,"retired","Плата перенесена в новую регистрацию; архив сохранён")?;
        } else {return Ok(error(409,"Плата уже зарегистрирована"));}
    }
    conn.execute("UPDATE sensor_devices SET hardware_id=?,token_hash=?,sensor_type=?,pending_sensor_type=NULL WHERE id=?",params![hardware,digest(&token),sensor_type,id])?;
    event(conn,id,"enrolled","Ключ выдан. Код будет использован при первой передаче данных.")?;
    Ok((200,json!({"token":token})))
}

pub fn ota_target(conn:&Connection,id:&str,firmware_id:Option<i64>,bundled:Option<&str>)->Result<Outcome,Box<dyn Error>> {
    if firmware_id.is_some()&&bundled.is_some(){return Ok(error(422,"Выберите один образ прошивки"));}
    if let Some(result)=supported(conn,id)?{return Ok(result);}
    let (model,current):(String,String)=conn.query_row("SELECT model,firmware FROM sensor_devices WHERE id=?",[id],|r|Ok((r.get(0)?,r.get(1)?)))?;
    let target_id = if let Some(bv) = bundled {
        let Some(bundle) = crate::offline_http::firmware_store::cached_factory(conn) else {
            return Ok(error(404,"Прошивка этой версии недоступна"));
        };
        if bundle.version != bv {
            return Ok(error(404,"Прошивка этой версии недоступна"));
        }
        let Some(esp32) = bundle.image.get(crate::offline_http::firmware_kit::APP_OFFSET..) else {
            return Ok(error(404,"Прошивка этой версии недоступна"));
        };
        let esp32_sha = crate::offline_http::firmware_kit::sha256(esp32);
        let stamp: String = conn.query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%S+00:00','now')",
            [],
            |r| r.get(0),
        )?;
        conn.execute(
            "INSERT INTO sensor_firmware(version,model,sha256,image,created_at) VALUES(?1,'c3-sht40-v1',?2,?3,?4)
             ON CONFLICT(version) DO NOTHING",
            params![bv, esp32_sha, esp32, stamp],
        )?;
        let (fw_id, fw_ver, fw_model, fw_sha): (i64, String, String, String) = conn.query_row(
            "SELECT id,version,model,sha256 FROM sensor_firmware WHERE version=?1",
            [bv],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        if fw_sha != esp32_sha {
            return Ok(error(409,"Загружен другой образ с тем же номером версии"));
        }
        if fw_model != model || (!current.is_empty() && super::sensor_sync::version(&fw_ver) <= super::sensor_sync::version(&current)) {
            return Ok(error(422,"Выберите более новую версию"));
        }
        Some(fw_id)
    } else if let Some(target)=firmware_id {
        let fw:Option<(String,String)>=conn.query_row("SELECT version,model FROM sensor_firmware WHERE id=?",[target],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
        if fw.is_none_or(|(v,m)|m!=model||(!current.is_empty()&&super::sensor_sync::version(&v)<=super::sensor_sync::version(&current))) {
            return Ok(error(422,"Выберите более новую версию"));
        }
        Some(target)
    } else {
        None
    };
    conn.execute("UPDATE sensor_devices SET target_firmware=?,ota_failures=0,ota_generation=ota_generation+1 WHERE id=?",params![target_id,id])?;
    let label=target_id.map_or_else(||"None".to_owned(),|v|v.to_string());
    event(conn,id,"ota",&format!("Назначен образ {label}"))?;
    Ok((200,json!({"ok":true})))
}
pub enum ImageResult { Image(Vec<u8>), Error(Outcome) }

pub fn firmware_image(conn:&Connection,id:&str,firmware_id:i64,authorization:&str)->Result<ImageResult,Box<dyn Error>> {
    let Some(d)=super::sensor_read::rows(conn,"SELECT * FROM sensor_devices WHERE id=?",[id])?.pop() else {
        return Ok(ImageResult::Error(error(404,"Датчик не найден")));
    };
    let token=authorization.strip_prefix("Bearer ").unwrap_or("");
    let valid=d["token_hash"].as_str().is_some_and(|s|!s.is_empty()&&super::offline_http::same_secret(s,&digest(token)));
    if !valid{return Ok(ImageResult::Error(error(401,"Неверный ключ датчика")));}
    if d["enabled"].as_i64()==Some(0)||d["model"]!="c3-sht40-v1"{return Ok(ImageResult::Error(error(403,"Датчик отключён администратором")));}
    let room=d["room_id"].as_i64().ok_or("invalid room id")?;
    let active:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM rooms WHERE id=? AND active=1)",[room],|r|r.get(0))?;
    if !active{return Ok(ImageResult::Error(error(403,"Помещение отключено")));}
    if d["target_firmware"].as_i64()!=Some(firmware_id){return Ok(ImageResult::Error(error(403,"Образ не назначен устройству")));}
    let firmware:Option<Vec<u8>>=conn.query_row("SELECT image FROM sensor_firmware WHERE id=? AND model=?",params![firmware_id,d["model"].as_str().ok_or("invalid model")?],|r|r.get(0)).optional()?;
    Ok(match firmware{Some(image)=>ImageResult::Image(image),None=>ImageResult::Error(error(404,"Образ не найден"))})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_led_compatibility() {
        let conn=Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE sensor_devices(id TEXT,model TEXT,config TEXT,config_version INTEGER);
            CREATE TABLE sensor_config_history(device_id TEXT,version INTEGER,config TEXT,UNIQUE(device_id,version));
            CREATE TABLE sensor_events(id INTEGER PRIMARY KEY,device_id TEXT,at INTEGER,kind TEXT,detail TEXT);
            INSERT INTO sensor_devices VALUES('old','c3-sht40-v1','{\"version\":1}',1)").unwrap();
        let empty=Map::new();
        assert_eq!(config(&empty).unwrap()["sleep_led_s"],30);
        assert_eq!(configure(&conn,"old",&empty).unwrap().1["sleep_led_s"],0);
        for value in [json!(10), json!(30), json!(0)] {
            let (status,cfg)=configure(&conn,"old",json!({"sleep_led_s":value}).as_object().unwrap()).unwrap();
            assert_eq!(status,200);
            assert_eq!(cfg["sleep_led_s"],value);
            assert_eq!(configure(&conn,"old",&empty).unwrap().1["sleep_led_s"],value);
        }
        for value in [json!(-1),json!(11),json!(true),json!("30"),Value::Null] {
            assert_eq!(configure(&conn,"old",json!({"sleep_led_s":value}).as_object().unwrap()).unwrap().0,422);
        }
    }

    #[test]
    fn bundled_ota_assigns_cached_factory_and_checks_conflicts() {
        let dir = std::env::temp_dir().join(format!(
            "tk_sensor_write_ota_{}_{}",
            std::process::id(),
            random_hex(4).unwrap()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("termokontur.sqlite3");
        crate::db_init::initialize(&db).unwrap();
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO rooms(id,building,name,created_at) VALUES(1,'Школа','101','2026-01-01T00:00:00+00:00')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sensor_devices(id,name,room_id,model,firmware,config,enrollment_until,created_at)
             VALUES('dev-1','Датчик 1',1,'c3-sht40-v1','0.1.0','{\"version\":1,\"enabled\":true,\"measure_s\":1800,\"send_s\":3600}',0,'2026-01-01T00:00:00+00:00')",
            [],
        )
        .unwrap();

        let pkg_ver = env!("CARGO_PKG_VERSION");
        assert_eq!(ota_target(&conn, "dev-1", None, Some(pkg_ver)).unwrap().0, 404);

        let image = vec![0x5a_u8; crate::offline_http::firmware_kit::APP_OFFSET + 512];
        conn.execute(
            "INSERT INTO sensor_installers(version,sha256,source_commit,image,created_at) VALUES(?1,?2,?3,?4,?5)",
            params![pkg_ver, "factory-sha", "a".repeat(40), image, "2026-01-01T00:00:00+00:00"],
        )
        .unwrap();

        assert_eq!(ota_target(&conn, "dev-1", None, Some("0.0.0")).unwrap().0, 404);
        let (status, body) = ota_target(&conn, "dev-1", None, Some(pkg_ver)).unwrap();
        assert_eq!(status, 200, "{body}");
        let assigned: Option<i64> = conn
            .query_row("SELECT target_firmware FROM sensor_devices WHERE id='dev-1'", [], |r| r.get(0))
            .unwrap();
        assert!(assigned.is_some());

        conn.execute(
            "UPDATE sensor_devices SET firmware=?1, target_firmware=NULL WHERE id='dev-1'",
            [pkg_ver],
        )
        .unwrap();
        assert_eq!(ota_target(&conn, "dev-1", None, Some(pkg_ver)).unwrap().0, 422);

        conn.execute(
            "UPDATE sensor_devices SET firmware='0.1.0' WHERE id='dev-1'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE sensor_firmware SET sha256='different-sha' WHERE version=?1",
            [pkg_ver],
        )
        .unwrap();
        assert_eq!(ota_target(&conn, "dev-1", None, Some(pkg_ver)).unwrap().0, 409);
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
