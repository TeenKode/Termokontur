//! Existing P-256 sensor identity protocol; no new signature format.
use rusqlite::{Connection,OptionalExtension,TransactionBehavior,params};
use serde_json::{Map,Value,json};
use std::error::Error;
use super::sensor_write::{Outcome,digest,event,random_hex};

const TYPES:[&str;8]=["sht4x","sht3x","aht20","bme280","bmp280","dht11","dht22","ds18b20"];
fn fail(status:u16,detail:&str)->Outcome {(status,json!({"detail":detail}))}
fn strval<'a>(v:&'a Value,k:&str)->&'a str {v[k].as_str().unwrap_or_default()}
fn hex_chars(s:&str)->bool{s.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))}
fn unhex(s:&str)->Option<Vec<u8>>{
    if !hex_chars(s)||!s.len().is_multiple_of(2){return None;}
    s.as_bytes().as_chunks::<2>().0.iter().map(|pair|u8::from_str_radix(std::str::from_utf8(pair).ok()?,16).ok()).collect()
}
fn point_valid(bytes:&[u8])->bool {
    use openssl::{bn::BigNumContext,ec::{EcGroup,EcKey,EcPoint},nid::Nid};
    let check=||->Result<(),openssl::error::ErrorStack>{
        let group=EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
        let mut ctx=BigNumContext::new()?;
        let point=EcPoint::from_bytes(&group,bytes,&mut ctx)?;
        EcKey::from_public_key(&group,&point)?.check_key()
    };
    check().is_ok()
}
struct Identity {
    key:Vec<u8>, fp:String, encoded:String, hardware:String, sensor_type:String, firmware:String,
}
impl Identity {
    fn message(&self,nonce:&str)->String {
        format!("TK-AUTH-1\n{nonce}\n{}\n{}\n{}\n{}",self.fp,self.hardware,self.sensor_type,self.firmware)
    }
}
fn model_error(input:&Map<String,Value>,message:&str)->Value {
    json!({"type":"value_error","loc":["body"],"msg":format!("Value error, {message}"),"input":input,"ctx":{"error":{}}})
}
fn validate(input:&Map<String,Value>,proof:bool)->Result<Identity,Outcome>{
    let mut errors=Vec::new();
    let mut fields=vec![("public_key","^04[a-f0-9]{128}$"),("hardware_id","^[a-f0-9]{12}$"),("sensor_type",""),("firmware",r"^\d{1,3}\.\d{1,3}\.\d{1,3}$")];
    if proof {fields.extend([("challenge","^[a-f0-9]{64}$"),("signature","^[a-f0-9]{16,160}$"),("setup_ticket","^[a-f0-9]{64}$")]);}
    for &(field,pattern) in &fields {
        let Some(value)=input.get(field) else {
            if !matches!(field,"sensor_type"|"setup_ticket"){errors.push(json!({"type":"missing","loc":["body",field],"msg":"Field required","input":input}));}
            continue;
        };
        if field=="setup_ticket"&&value.is_null(){continue;}
        if field=="sensor_type" {
            if value.as_str().is_none_or(|s|!TYPES.contains(&s)){
                let expected="'sht4x', 'sht3x', 'aht20', 'bme280', 'bmp280', 'dht11', 'dht22' or 'ds18b20'";
                errors.push(json!({"type":"literal_error","loc":["body",field],"msg":format!("Input should be {expected}"),"input":value,"ctx":{"expected":expected}}));
            }
            continue;
        }
        let Some(s)=value.as_str() else {errors.push(json!({"type":"string_type","loc":["body",field],"msg":"Input should be a valid string","input":value}));continue;};
        let valid=match field {
            "public_key"=>s.len()==130&&s.starts_with("04")&&hex_chars(s),
            "hardware_id"=>s.len()==12&&hex_chars(s),
            "firmware"=>super::sensor_sync::version(s).is_some(),
            "signature"=>(16..=160).contains(&s.len())&&hex_chars(s),
            _=>s.len()==64&&hex_chars(s),
        };
        if !valid {errors.push(json!({"type":"string_pattern_mismatch","loc":["body",field],"msg":format!("String should match pattern '{pattern}'"),"input":value,"ctx":{"pattern":pattern}}));}
    }
    for (k,v) in input {
        if !fields.iter().any(|(field,_)|*field==k){errors.push(json!({"type":"extra_forbidden","loc":["body",k],"msg":"Extra inputs are not permitted","input":v}));}
    }
    if !errors.is_empty(){return Err((422,json!({"detail":errors})));}
    let encoded=input["public_key"].as_str().unwrap_or_default().to_owned();
    let key=unhex(&encoded).filter(|k|point_valid(k)).ok_or_else(||(422,json!({"detail":[model_error(input,"Неверный открытый ключ P-256")]})))?;
    let fp=super::sensor_write::hex(ring::digest::digest(&ring::digest::SHA256,&key).as_ref());
    Ok(Identity{key,fp,encoded,hardware:input["hardware_id"].as_str().unwrap_or_default().to_owned(),
        sensor_type:input.get("sensor_type").and_then(Value::as_str).unwrap_or("sht4x").to_owned(),
        firmware:input["firmware"].as_str().unwrap_or_default().to_owned()})
}
fn throttle(conn:&Connection,fp:&str,proof:bool,now:i64)->Result<Option<Outcome>,Box<dyn Error>>{
    // The experimental listener accepts only loopback connections; never trust
    // a client-supplied forwarded address to bypass the shared IP limit.
    let scope=if proof{"proof:"}else{"challenge:"};
    conn.execute("DELETE FROM sensor_auth_limits WHERE since<?",[now-60])?;
    for (key,max) in [(format!("{scope}ip:127.0.0.1"),if proof{60}else{30}),(format!("{scope}key:{fp}"),if proof{32}else{8})]{
        let count:Option<i64>=conn.query_row("SELECT count FROM sensor_auth_limits WHERE bucket=?",[&key],|r|r.get(0)).optional()?;
        if count.is_some_and(|n|n>=max){return Ok(Some(fail(429,"Слишком много запросов. Повторите через минуту.")));}
        if count.is_none()&&conn.query_row("SELECT count(*) FROM sensor_auth_limits",[],|r|r.get::<_,i64>(0))?>=512{
            return Ok(Some(fail(503,"Подключение временно недоступно. Повторите позже.")));
        }
        conn.execute("INSERT INTO sensor_auth_limits VALUES(?,1,?) ON CONFLICT(bucket) DO UPDATE SET count=count+1",params![key,now])?;
    }
    Ok(None)
}
fn now(conn:&Connection)->rusqlite::Result<i64>{conn.query_row("SELECT unixepoch()",[],|r|r.get(0))}
pub fn challenge(conn:&mut Connection,input:&Map<String,Value>)->Result<Outcome,Box<dyn Error>>{
    let identity=match validate(input,false){Ok(i)=>i,Err(e)=>return Ok(e)};
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now=now(&tx)?;
    if let Some(e)=throttle(&tx,&identity.fp,false,now)?{return Ok(e);}
    tx.execute("DELETE FROM sensor_auth_challenges WHERE expires<?",[now])?;
    if tx.query_row("SELECT count(*) FROM sensor_auth_challenges",[],|r|r.get::<_,i64>(0))?>=256{return Ok(fail(503,"Подключение временно недоступно. Повторите позже."));}
    let nonce=random_hex(32)?;
    let message=identity.message(&nonce);
    tx.execute("INSERT INTO sensor_auth_challenges VALUES(?,?,?,?)",params![nonce,message,identity.fp,now+60])?;
    tx.commit()?;
    Ok((200,json!({"challenge":nonce,"message":message,"expires_in":60})))
}
fn verify(conn:&Connection,identity:&Identity,nonce:&str,sig:&str,now:i64)->Result<Option<Outcome>,Box<dyn Error>>{
    let row:Option<(String,i64)>=conn.query_row("SELECT message,expires FROM sensor_auth_challenges WHERE nonce=?",[nonce],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((message,expires))=row else{return Ok(Some(fail(401,"Не удалось подтвердить плату. Повторите подключение.")));};
    if expires<=now||message!=identity.message(nonce){return Ok(Some(fail(401,"Не удалось подтвердить плату. Повторите подключение.")));}
    let key=ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_ASN1,&identity.key);
    if unhex(sig).is_none_or(|s|key.verify(message.as_bytes(),&s).is_err()){return Ok(Some(fail(401,"Неверная подпись устройства")));}
    conn.execute("DELETE FROM sensor_auth_challenges WHERE nonce=?",[nonce])?;
    Ok(None)
}
fn remember(conn:&Connection,i:&Identity,usb:bool,now:i64)->Result<Option<Outcome>,Box<dyn Error>>{
    let hardware:Option<String>=conn.query_row("SELECT hardware_id FROM sensor_identities WHERE fingerprint=?",[&i.fp],|r|r.get(0)).optional()?;
    if let Some(hardware)=hardware {
        if hardware!=i.hardware{return Ok(Some(fail(409,"Этот ключ используется другой платой")));}
        conn.execute("UPDATE sensor_identities SET last_seen=?,firmware=?,sensor_type=CASE WHEN state='pending' THEN ? ELSE sensor_type END WHERE fingerprint=?",params![now,i.firmware,i.sensor_type,i.fp])?;
    }else{
        if !usb&&conn.query_row("SELECT count(*) FROM sensor_identities WHERE state='pending'",[],|r|r.get::<_,i64>(0))?>=64{return Ok(Some(fail(503,"Список ожидающих устройств заполнен")));}
        conn.execute("INSERT INTO sensor_identities VALUES(?,?,?,?,?,'pending',NULL,?,?)",params![i.fp,i.encoded,i.hardware,i.sensor_type,i.firmware,now,now])?;
    }
    Ok(None)
}
fn active_room(conn:&Connection,room:i64)->rusqlite::Result<bool>{
    conn.query_row("SELECT EXISTS(SELECT 1 FROM rooms WHERE id=? AND active=1)",[room],|r|r.get(0))
}
fn approve_ticket(conn:&Connection,i:&Identity,ticket:&Value)->Result<Option<Outcome>,Box<dyn Error>>{
    let room=ticket["room_id"].as_i64().ok_or("invalid ticket room")?;
    if !active_room(conn,room)?{return Ok(Some(fail(422,"Выберите активное помещение")));}
    let linked:Option<String>=conn.query_row("SELECT device_id FROM sensor_identities WHERE fingerprint=?",[&i.fp],|r|r.get(0))?;
    let device=if let Some(id)=linked{
        let Some(d)=super::sensor_read::rows(conn,"SELECT * FROM sensor_devices WHERE id=?",[&id])?.pop()else{return Ok(Some(fail(404,"Датчик не найден")));};
        if d["model"]!="c3-sht40-v1"{return Ok(Some(fail(410,"Поддержка модели завершена. История показаний доступна в карточке.")));}
        if d["room_id"].as_i64()!=Some(room){return Ok(Some(fail(409,"Смените помещение в карточке датчика")));}
        let raw=strval(&d,"config");
        let mut current:Value=serde_json::from_str(raw)?;
        let mut wanted:Value=serde_json::from_str(strval(ticket,"config"))?;
        wanted["version"]=current["version"].clone();
        if wanted!=current{
            let old=current["version"].as_i64().ok_or("invalid config version")?;
            let latest=old.max(d["config_version"].as_i64().unwrap_or_default());
            if latest>=2147483647{return Ok(Some(fail(409,"Исчерпан диапазон версий настроек датчика")));}
            conn.execute("INSERT OR IGNORE INTO sensor_config_history(device_id,version,config) VALUES(?,?,?)",params![id,old,raw])?;
            wanted["version"]=json!(latest+1);current=wanted;
        }
        conn.execute("UPDATE sensor_devices SET enabled=1,name=?,config=?,sensor_type=?,pending_sensor_type=NULL,hardware_id=? WHERE id=?",params![strval(ticket,"name").trim(),current.to_string(),i.sensor_type,i.hardware,id])?;
        id
    }else{
        let id=format!("tk-{}",random_hex(8)?);
        let mut config:Value=serde_json::from_str(strval(ticket,"config"))?;
        config["version"]=json!(1);
        conn.execute("INSERT INTO sensor_devices(id,name,room_id,hardware_id,enrollment_until,config,created_at,sensor_type) VALUES(?,?,?,?,0,?,strftime('%Y-%m-%dT%H:%M:%S+00:00','now'),?)",params![id,strval(ticket,"name").trim(),room,i.hardware,config.to_string(),i.sensor_type])?;
        id
    };
    conn.execute("UPDATE sensor_identities SET state='approved',device_id=?,sensor_type=? WHERE fingerprint=?",params![device,i.sensor_type,i.fp])?;
    event(conn,&device,"approved",&format!("Авторизован администратором по открытому ключу {}",&i.fp[..16]))?;
    Ok(None)
}
fn prove_on(conn:&Connection,i:&Identity,input:&Map<String,Value>,now:i64)->Result<Outcome,Box<dyn Error>>{
    if let Some(e)=verify(conn,i,input["challenge"].as_str().unwrap_or_default(),input["signature"].as_str().unwrap_or_default(),now)?{return Ok(e);}
    let ticket=input.get("setup_ticket").and_then(Value::as_str);
    if let Some(e)=remember(conn,i,ticket.is_some(),now)?{return Ok(e);}
    if let Some(ticket)=ticket{
        let hash=digest(ticket);
        let Some(t)=super::sensor_read::rows(conn,"SELECT * FROM sensor_factory_tickets WHERE ticket_hash=?",[&hash])?.pop() else{return Ok(fail(403,"Разрешение заводской настройки недействительно"));};
        if t["hardware_id"]!=i.hardware||t["sensor_type"]!=i.sensor_type||t["consumed_fp"].as_str().is_some_and(|s|s!=i.fp){return Ok(fail(403,"Разрешение заводской настройки недействительно"));}
        if t["consumed_fp"].is_null(){
            if t["expires"].as_i64().unwrap_or_default()<=now{return Ok(fail(403,"Срок разрешения заводской настройки истёк"));}
            let old=super::sensor_read::rows(conn,"SELECT id,enabled FROM sensor_devices WHERE hardware_id=?",[&i.hardware])?;
            if old.iter().any(|d|d["enabled"]==1){return Ok(fail(409,"Плата уже подключена"));}
            let linked:Option<String>=conn.query_row("SELECT device_id FROM sensor_identities WHERE fingerprint=?",[&i.fp],|r|r.get(0))?;
            for d in old{
                let id=strval(&d,"id");
                if linked.as_deref()!=Some(id){
                    conn.execute("UPDATE sensor_devices SET hardware_id=NULL,token_hash=NULL,enrollment_hash=NULL,pending_sensor_type=NULL WHERE id=?",[id])?;
                }
            }
            if let Some(e)=approve_ticket(conn,i,&t)?{return Ok(e);}
            conn.execute("UPDATE sensor_factory_tickets SET consumed_fp=? WHERE ticket_hash=?",params![i.fp,hash])?;
        }
    }
    let (status,device):(String,Option<String>)=conn.query_row("SELECT state,device_id FROM sensor_identities WHERE fingerprint=?",[&i.fp],|r|Ok((r.get(0)?,r.get(1)?)))?;
    if status!="approved"{return Ok((200,json!({"status":status,"fingerprint":i.fp})));}
    let device=device.ok_or("approved identity without device")?;
    let Some(d)=super::sensor_read::rows(conn,"SELECT * FROM sensor_devices WHERE id=?",[&device])?.pop()else{return Ok(fail(404,"Датчик не найден"));};
    if d["model"]!="c3-sht40-v1"{return Ok(fail(410,"Поддержка модели завершена. История показаний доступна в карточке."));}
    if d["enabled"]!=1||!active_room(conn,d["room_id"].as_i64().ok_or("invalid room")?)?{return Ok(fail(403,"Датчик или помещение отключены"));}
    let mut pending=d["pending_sensor_type"].as_str();
    if d["sensor_type"]!=i.sensor_type{
        if pending!=Some(i.sensor_type.as_str()){return Ok(fail(409,"Тип датчика изменился. Повторите настройку по USB."));}
        pending=None;
        conn.execute("UPDATE sensor_identities SET sensor_type=? WHERE fingerprint=?",params![i.sensor_type,i.fp])?;
        event(conn,&device,"sensor_type",&format!("Плата подтвердила тип {}",i.sensor_type.to_uppercase()))?;
    }
    let token=random_hex(32)?;
    conn.execute("UPDATE sensor_devices SET token_hash=?,sensor_type=?,pending_sensor_type=? WHERE id=?",params![digest(&token),i.sensor_type,pending,device])?;
    Ok((200,json!({"status":"approved","device_id":device,"token":token,"fingerprint":i.fp})))
}
pub fn prove(conn:&mut Connection,input:&Map<String,Value>)->Result<Outcome,Box<dyn Error>>{
    let identity=match validate(input,true){Ok(i)=>i,Err(e)=>return Ok(e)};
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(e)=throttle(&tx,&identity.fp,true,now(&tx)?)?{return Ok(e);}
    tx.commit()?; // Invalid signatures must not roll back rate limiting.
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let result=prove_on(&tx,&identity,input,now(&tx)?)?;
    if result.0==200{tx.commit()?;}else{tx.rollback()?;}
    Ok(result)
}

pub fn claims(conn:&Connection)->Result<Vec<Value>,Box<dyn Error>>{
    super::sensor_read::rows(conn,"SELECT i.fingerprint,i.hardware_id,i.sensor_type,i.firmware,i.state,i.created_at,i.last_seen,d.name,d.room_id FROM sensor_identities i LEFT JOIN sensor_devices d ON d.id=i.device_id WHERE i.state!='approved' ORDER BY CASE i.state WHEN 'pending' THEN 0 ELSE 1 END,i.last_seen DESC LIMIT 64",[])
}
pub fn check_board(conn:&Connection,hardware:&str)->Result<Outcome,Box<dyn Error>>{
    let exists:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM sensor_devices WHERE hardware_id=? AND enabled=1)",[hardware],|r|r.get(0))?;
    Ok(if exists{fail(409,"Плата уже подключена. Обновите её через карточку. Для замены сначала отключите старую запись.")}else{(200,json!({"new_board":true}))})
}
pub fn reject(conn:&Connection,fp:&str)->Result<Outcome,Box<dyn Error>>{
    let count=conn.execute("UPDATE sensor_identities SET state='rejected' WHERE fingerprint=? AND state!='approved'",[fp])?;
    if count==0{return Ok(fail(409,"Заявка не найдена или датчик уже авторизован"));}
    conn.execute("UPDATE sensor_devices SET enabled=0,token_hash=NULL,enrollment_hash=NULL,enrollment_until=0 WHERE id=(SELECT device_id FROM sensor_identities WHERE fingerprint=?)",[fp])?;
    Ok((200,json!({"status":"rejected"})))
}
pub fn approve_claim(conn:&Connection,fp:&str,input:&Map<String,Value>)->Result<Outcome,Box<dyn Error>>{
    let mut errors=Vec::new();
    for k in ["name","room_id"] {
        let Some(v)=input.get(k) else{errors.push(json!({"type":"missing","loc":["body",k],"msg":"Field required","input":input}));continue;};
        if k=="name"{
            match v.as_str(){
                None=>errors.push(json!({"type":"string_type","loc":["body",k],"msg":"Input should be a valid string","input":v})),
                Some("")=>errors.push(json!({"type":"string_too_short","loc":["body",k],"msg":"String should have at least 1 character","input":v,"ctx":{"min_length":1}})),
                Some(s) if s.chars().count()>100=>errors.push(json!({"type":"string_too_long","loc":["body",k],"msg":"String should have at most 100 characters","input":v,"ctx":{"max_length":100}})),
                _=>{}
            }
        }else{
            match v.as_i64(){
                None=>errors.push(json!({"type":"int_type","loc":["body",k],"msg":"Input should be a valid integer","input":v})),
                Some(n) if n<=0=>errors.push(json!({"type":"greater_than","loc":["body",k],"msg":"Input should be greater than 0","input":v,"ctx":{"gt":0}})),
                _=>{}
            }
        }
    }
    for (k,v) in input{if !matches!(k.as_str(),"name"|"room_id"){errors.push(json!({"type":"extra_forbidden","loc":["body",k],"msg":"Extra inputs are not permitted","input":v}));}}
    if !errors.is_empty(){return Ok((422,json!({"detail":errors})));}
    let name=input["name"].as_str().ok_or("invalid name")?;
    let room=input["room_id"].as_i64().ok_or("invalid room")?;
    approve_device(conn,fp,name,room,None,None)
}

fn approve_device(conn:&Connection,fp:&str,name:&str,room:i64,wanted:Option<Value>,requested_type:Option<&str>)->Result<Outcome,Box<dyn Error>>{
    let name=name.trim();
    if !active_room(conn,room)?{return Ok(fail(422,"Выберите активное помещение"));}
    let Some(identity)=super::sensor_read::rows(conn,"SELECT * FROM sensor_identities WHERE fingerprint=?",[fp])?.pop() else{return Ok(fail(404,"Заявка не найдена"));};
    let hardware=strval(&identity,"hardware_id");
    let linked=identity["device_id"].as_str();
    let current=if let Some(id)=linked{
        let Some(d)=super::sensor_read::rows(conn,"SELECT * FROM sensor_devices WHERE id=?",[id])?.pop()else{return Ok(fail(404,"Датчик не найден"));};
        if d["model"]!="c3-sht40-v1"{return Ok(fail(410,"Поддержка модели завершена. История показаний доступна в карточке."));}
        if d["room_id"].as_i64()!=Some(room){return Ok(fail(409,"Смените помещение в карточке датчика"));}
        Some(d)
    }else{None};
    let old:Option<(String,i64)>=conn.query_row("SELECT id,enabled FROM sensor_devices WHERE hardware_id=? AND id!=?",params![hardware,linked.unwrap_or_default()],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    if let Some((id,enabled))=old{
        if enabled!=0{return Ok(fail(409,"Плата уже подключена. Обновите её через карточку. Для замены сначала отключите старую запись."));}
        conn.execute("UPDATE sensor_devices SET hardware_id=NULL,token_hash=NULL,enrollment_hash=NULL,pending_sensor_type=NULL WHERE id=?",[id])?;
    }
    let (device,config,sensor_type,pending)=if let Some(d)=current{
        let id=strval(&d,"id").to_owned();
        let raw=strval(&d,"config");
        let mut config:Value=serde_json::from_str(raw)?;
        if let Some(mut wanted)=wanted{
            wanted["version"]=config["version"].clone();
            if wanted!=config{
                let old=config["version"].as_i64().ok_or("invalid config version")?;
                let latest=old.max(d["config_version"].as_i64().unwrap_or_default());
                if latest>=2147483647{return Ok(fail(409,"Исчерпан диапазон версий настроек датчика"));}
                conn.execute("INSERT OR IGNORE INTO sensor_config_history(device_id,version,config) VALUES(?,?,?)",params![id,old,raw])?;
                wanted["version"]=json!(latest+1);
                config=wanted;
            }
        }
        let sensor_type=strval(&d,"sensor_type").to_owned();
        let pending=match requested_type{
            Some(t) if t!=sensor_type=>json!(t),
            Some(_)=>Value::Null,
            None=>d["pending_sensor_type"].clone(),
        };
        conn.execute("UPDATE sensor_devices SET enabled=1,name=?,config=?,pending_sensor_type=?,hardware_id=? WHERE id=?",params![name,config.to_string(),pending.as_str(),hardware,id])?;
        (id,config,sensor_type,pending)
    }else{
        let id=format!("tk-{}",random_hex(8)?);
        let raw:Option<String>=conn.query_row("SELECT value FROM settings WHERE key='sensor_setup_defaults'",[],|r|r.get(0)).optional()?;
        let defaults:Value=raw.as_deref().map(serde_json::from_str).transpose()?.unwrap_or_else(||json!({}));
        let empty=Map::new();
        let mut config=if let Some(c)=wanted{c}else{super::sensor_write::config(defaults.get("config").and_then(Value::as_object).unwrap_or(&empty)).map_err(|_|"invalid defaults")?};
        config["version"]=json!(1);
        let sensor_type=requested_type.unwrap_or_else(||strval(&identity,"sensor_type")).to_owned();
        conn.execute("INSERT INTO sensor_devices(id,name,room_id,hardware_id,enrollment_until,config,created_at,sensor_type) VALUES(?,?,?,?,0,?,strftime('%Y-%m-%dT%H:%M:%S+00:00','now'),?)",params![id,name,room,hardware,config.to_string(),sensor_type])?;
        (id,config,sensor_type,Value::Null)
    };
    conn.execute("UPDATE sensor_identities SET state='approved',device_id=?,sensor_type=? WHERE fingerprint=?",params![device,sensor_type,fp])?;
    event(conn,&device,"approved",&format!("Авторизован администратором по открытому ключу {}",fp.chars().take(16).collect::<String>()))?;
    Ok((200,json!({"device_id":device,"fingerprint":fp,"config":config,"status":"approved","pending_sensor_type":pending})))
}

// Caller owns the immediate transaction, including rollback on domain errors.
pub fn prepare_factory(conn:&Connection,input:&Map<String,Value>)->Result<Outcome,Box<dyn Error>>{
    let mut errors=Vec::new();
    for k in ["hardware_id","name","room_id","sensor_type"] {
        let Some(v)=input.get(k) else{errors.push(json!({"type":"missing","loc":["body",k],"msg":"Field required","input":input}));continue;};
        if k=="room_id" {
            match v.as_i64(){
                None=>errors.push(json!({"type":"int_type","loc":["body",k],"msg":"Input should be a valid integer","input":v})),
                Some(n) if n<=0=>errors.push(json!({"type":"greater_than","loc":["body",k],"msg":"Input should be greater than 0","input":v,"ctx":{"gt":0}})),
                _=>{}
            }
        }else if k=="sensor_type" {
            if !matches!(v.as_str(),Some("sht4x"|"sht3x"|"aht20"|"bme280"|"bmp280"|"dht11"|"dht22"|"ds18b20")){
                let expected="'sht4x', 'sht3x', 'aht20', 'bme280', 'bmp280', 'dht11', 'dht22' or 'ds18b20'";
                errors.push(json!({"type":"literal_error","loc":["body",k],"msg":format!("Input should be {expected}"),"input":v,"ctx":{"expected":expected}}));
            }
        }else{
            match v.as_str(){
                None=>errors.push(json!({"type":"string_type","loc":["body",k],"msg":"Input should be a valid string","input":v})),
                Some(s) if k=="hardware_id" && (s.len()!=12 || !hex_chars(s))=>errors.push(json!({"type":"string_pattern_mismatch","loc":["body",k],"msg":"String should match pattern '^[a-f0-9]{12}$'","input":v,"ctx":{"pattern":"^[a-f0-9]{12}$"}})),
                Some("") if k=="name"=>errors.push(json!({"type":"string_too_short","loc":["body",k],"msg":"String should have at least 1 character","input":v,"ctx":{"min_length":1}})),
                Some(s) if k=="name" && s.chars().count()>100=>errors.push(json!({"type":"string_too_long","loc":["body",k],"msg":"String should have at most 100 characters","input":v,"ctx":{"max_length":100}})),
                _=>{}
            }
        }
    }
    let mut explicit_config=None;
    if let Some(v)=input.get("config").filter(|v|!v.is_null()){
        if let Some(obj)=v.as_object(){
            match super::sensor_write::config(obj){
                Ok(c)=>explicit_config=Some(c),
                Err(mut nested)=>{
                    for e in &mut nested {
                        if let Some(loc)=e["loc"].as_array_mut(){loc.insert(1,json!("config"));}
                    }
                    errors.extend(nested);
                }
            }
        }else{errors.push(json!({"type":"model_type","loc":["body","config"],"msg":"Input should be a valid dictionary or instance of Config","input":v,"ctx":{"class_name":"Config"}}));}
    }
    for (k,v) in input{
        if !matches!(k.as_str(),"hardware_id"|"name"|"room_id"|"sensor_type"|"config"){
            errors.push(json!({"type":"extra_forbidden","loc":["body",k],"msg":"Extra inputs are not permitted","input":v}));
        }
    }
    if !errors.is_empty(){return Ok((422,json!({"detail":errors})));}
    let name=input["name"].as_str().ok_or("invalid name")?.trim();
    let hardware=input["hardware_id"].as_str().ok_or("invalid hardware")?;
    let room=input["room_id"].as_i64().ok_or("invalid room")?;
    let sensor_type=input["sensor_type"].as_str().ok_or("invalid sensor type")?;
    if name.is_empty(){return Ok(fail(422,"Укажите название датчика"));}
    if !active_room(conn,room)?{return Ok(fail(422,"Выберите активное помещение"));}
    let exists:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM sensor_devices WHERE hardware_id=? AND enabled=1)",[hardware],|r|r.get(0))?;
    if exists{return Ok(fail(409,"Плата уже подключена. Сначала отключите старую запись."));}
    let now=now(conn)?;
    conn.execute("DELETE FROM sensor_factory_tickets WHERE expires<?",[now-86400])?;
    conn.execute("DELETE FROM sensor_factory_tickets WHERE hardware_id=?",[hardware])?;
    let count:i64=conn.query_row("SELECT count(*) FROM sensor_factory_tickets",[],|r|r.get(0))?;
    if count>=512{return Ok(fail(503,"Слишком много разрешений заводской настройки"));}
    let mut config=if let Some(c)=explicit_config{c}else{
        let raw:Option<String>=conn.query_row("SELECT value FROM settings WHERE key='sensor_setup_defaults'",[],|r|r.get(0)).optional()?;
        let defaults:Value=raw.as_deref().map(serde_json::from_str).transpose()?.unwrap_or_else(||json!({}));
        let empty=Map::new();
        super::sensor_write::config(defaults.get("config").and_then(Value::as_object).unwrap_or(&empty)).map_err(|_|"invalid defaults")?
    };
    config["version"]=json!(1);
    let ticket=random_hex(32)?;
    conn.execute("INSERT INTO sensor_factory_tickets(ticket_hash,hardware_id,name,room_id,sensor_type,config,expires) VALUES(?,?,?,?,?,?,?)",
        params![digest(&ticket),hardware,name,room,sensor_type,config.to_string(),now+86400])?;
    Ok((200,json!({"ticket":ticket,"expires_in":86400})))
}


// The protected HTTP caller owns the transaction, including challenge consumption.
pub fn onboard(conn:&Connection,input:&Map<String,Value>)->Result<Outcome,Box<dyn Error>>{
    let mut proof=input.clone();
    for k in ["name","room_id","config","archive_device","archive_recovery"]{proof.remove(k);}
    // Onboard accepts Proof, not FactoryProof.
    let mut errors=Vec::new();
    if let Some(v)=proof.remove("setup_ticket"){
        errors.push(json!({"type":"extra_forbidden","loc":["body","setup_ticket"],"msg":"Extra inputs are not permitted","input":v}));
    }
    let identity=match validate(&proof,true){
        Ok(i)=>Some(i),
        Err((_,body))=>{
            if let Some(es)=body["detail"].as_array(){
                errors.extend(es.iter().cloned().map(|mut e|{
                    if e["type"]=="missing"||e["loc"]==json!(["body"]){e["input"]=json!(input);}
                    e
                }));
            }
            None
        }
    };
    for k in ["name","room_id"]{
        let Some(v)=input.get(k) else{errors.push(json!({"type":"missing","loc":["body",k],"msg":"Field required","input":input}));continue;};
        if k=="name"{
            match v.as_str(){
                None=>errors.push(json!({"type":"string_type","loc":["body",k],"msg":"Input should be a valid string","input":v})),
                Some("")=>errors.push(json!({"type":"string_too_short","loc":["body",k],"msg":"String should have at least 1 character","input":v,"ctx":{"min_length":1}})),
                Some(s) if s.chars().count()>100=>errors.push(json!({"type":"string_too_long","loc":["body",k],"msg":"String should have at most 100 characters","input":v,"ctx":{"max_length":100}})),
                _=>{}
            }
        }else{
            match v.as_i64(){
                None=>errors.push(json!({"type":"int_type","loc":["body",k],"msg":"Input should be a valid integer","input":v})),
                Some(n) if n<=0=>errors.push(json!({"type":"greater_than","loc":["body",k],"msg":"Input should be greater than 0","input":v,"ctx":{"gt":0}})),
                _=>{}
            }
        }
    }
    let mut config=None;
    if let Some(v)=input.get("config").filter(|v|!v.is_null()){
        if let Some(obj)=v.as_object(){
            match super::sensor_write::config(obj){
                Ok(c)=>config=Some(c),
                Err(mut nested)=>{
                    for e in &mut nested{if let Some(loc)=e["loc"].as_array_mut(){loc.insert(1,json!("config"));}}
                    errors.extend(nested);
                }
            }
        }else{errors.push(json!({"type":"model_type","loc":["body","config"],"msg":"Input should be a valid dictionary or instance of Config","input":v,"ctx":{"class_name":"Config"}}));}
    }
    if let Some(v)=input.get("archive_device").filter(|v|!v.is_null()){
        match v.as_str(){
            None=>errors.push(json!({"type":"string_type","loc":["body","archive_device"],"msg":"Input should be a valid string","input":v})),
            Some(s) if !s.strip_prefix("tk-").is_some_and(|s|s.len()==16&&hex_chars(s))=>errors.push(json!({"type":"string_pattern_mismatch","loc":["body","archive_device"],"msg":"String should match pattern '^tk-[a-f0-9]{16}$'","input":v,"ctx":{"pattern":"^tk-[a-f0-9]{16}$"}})),
            _=>{}
        }
    }
    if let Some(v)=input.get("archive_recovery").filter(|v|!v.is_boolean()){
        errors.push(json!({"type":"bool_type","loc":["body","archive_recovery"],"msg":"Input should be a valid boolean","input":v}));
    }
    if !errors.is_empty(){return Ok((422,json!({"detail":errors})));}
    let i=identity.ok_or("missing identity")?;
    let now=now(conn)?;
    if let Some(e)=verify(conn,&i,input["challenge"].as_str().unwrap_or_default(),input["signature"].as_str().unwrap_or_default(),now)?{return Ok(e);}
    if let Some(e)=remember(conn,&i,true,now)?{return Ok(e);}
    let archive=input.get("archive_device").and_then(Value::as_str);
    let recovery=input.get("archive_recovery").and_then(Value::as_bool).unwrap_or(false);
    if archive.is_some()||recovery{
        let linked:Option<String>=conn.query_row("SELECT device_id FROM sensor_identities WHERE fingerprint=?",[&i.fp],|r|r.get(0))?;
        if !(linked.is_some()&&(archive.is_none()||linked.as_deref()==archive)){
            let error=||fail(409,"Откройте панель с прежней карточкой датчика. Журнал привязан к ней.");
            let current:Option<(String,i64)>=conn.query_row("SELECT id,ack_seq FROM sensor_devices WHERE hardware_id=?",[&i.hardware],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
            let Some((id,ack))=current else{return Ok(error());};
            let occupied:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM sensor_identities WHERE device_id=?)",[&id],|r|r.get(0))?;
            if linked.is_some()||archive.is_some_and(|a|a!=id)||(archive.is_none()&&ack<=1)||occupied{return Ok(error());}
            conn.execute("UPDATE sensor_identities SET device_id=? WHERE fingerprint=?",params![id,i.fp])?;
        }
    }
    approve_device(conn,&i.fp,input["name"].as_str().ok_or("invalid name")?,input["room_id"].as_i64().ok_or("invalid room")?,config,Some(&i.sensor_type))
}
