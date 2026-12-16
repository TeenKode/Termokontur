//! Sensor journal synchronization in one SQLite transaction, on an isolated copy only.
use rusqlite::{Connection,OptionalExtension,params};
use serde_json::{Map,Value,json};
use std::{collections::HashSet,error::Error};
use super::sensor_write::{Outcome,event,digest};

const MAX_SEQ:i64=9007199254740991;
const MAX_VERSION:i64=2147483647;
const MODEL:&str="c3-sht40-v1";
const TYPES:[&str;8]=["sht4x","sht3x","aht20","bme280","bmp280","dht11","dht22","ds18b20"];
fn fail(status:u16,detail:&str)->Outcome {(status,json!({"detail":detail}))}
fn num(v:&Value,key:&str)->i64 {v[key].as_i64().unwrap_or_default()}
fn text<'a>(v:&'a Value,key:&str)->&'a str {v[key].as_str().unwrap_or_default()}
fn flag(v:&Value,key:&str)->bool {v[key].as_bool().unwrap_or(false)}
fn truth(v:&Value,key:&str)->bool {num(v,key)!=0}
fn hex(s:&str,n:usize)->bool {s.len()==n&&s.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))}
pub(crate) fn version(s:&str)->Option<[u16;3]> {
    let parts:Vec<_>=s.split('.').collect();
    if parts.len()!=3||parts.iter().any(|p|p.is_empty()||p.len()>3||!p.bytes().all(|b|b.is_ascii_digit())) {return None;}
    Some([parts[0].parse().ok()?,parts[1].parse().ok()?,parts[2].parse().ok()?])
}
fn bounded(value:&Value,min:i64,max:i64)->bool {value.as_i64().is_some_and(|n|(min..=max).contains(&n))}
fn battery(value:&Value)->bool {value.as_i64().is_some_and(|n|n==0||(2000..=5000).contains(&n))}
fn optional_int(value:&Value,min:i64,max:i64)->bool {value.is_null()||bounded(value,min,max)}
fn optional_float(value:&Value,min:f64,max:f64)->bool {value.is_null()||value.as_f64().is_some_and(|n|n.is_finite()&&(min..=max).contains(&n))}
fn only(obj:&Map<String,Value>,keys:&[&str])->bool {obj.keys().all(|k|keys.contains(&k.as_str()))}
const RECORD_KEYS:[&str;10]=["seq","boot_id","uptime_s","measured_at","time_quality","temperature","humidity","battery_mv","interval_s","error"];
// Pydantic's model_dump_json uses declaration order, compact separators and
// float representation even when the incoming JSON used an integer.
fn fingerprint(record:&Value)->String {
    let mut fields=Vec::new();
    for key in &RECORD_KEYS {
        let value=if matches!(*key,"temperature"|"humidity") {
            record[*key].as_f64().map_or(Value::Null,|v|json!(v))
        } else if *key=="error" {json!(text(record,"error"))}
        else {record[*key].clone()};
        fields.push(format!("\"{key}\":{value}"));
    }
    digest(&format!("{{{}}}",fields.join(",")))
}
fn validate(input:&Map<String,Value>)->Result<Value,&'static str> {
    let keys=["model","sensor_type","firmware","records","next_seq","lost","rssi","battery_mv","config_version","boots","ota_failures","ota_generation","error","device_ack","device_lost_base","replay","journal_end","next_send_in_s","boot_debug_supported","boot_debug_ack","legacy_shape_seqs"];
    if !only(input,&keys){return Err("Неизвестное поле синхронизации");}
    let mut data=Value::Object(input.clone());
    for (k,v) in [("sensor_type",json!("sht4x")),("ota_failures",json!(0)),("ota_generation",json!(0)),("error",json!("")),("replay",json!(false)),("journal_end",json!(false)),("boot_debug_supported",json!(false)),("legacy_shape_seqs",json!([]))] {
        data.as_object_mut().ok_or("Неверный запрос")?.entry(k).or_insert(v);
    }
    if text(&data,"model")!=MODEL||!TYPES.contains(&text(&data,"sensor_type"))||version(text(&data,"firmware")).is_none(){return Err("Некорректная модель, тип или версия прошивки");}
    for (k,min,max) in [("next_seq",1,MAX_SEQ),("lost",0,MAX_SEQ),("rssi",-127,0),("config_version",0,MAX_VERSION),("boots",0,i64::MAX),("ota_failures",0,i64::MAX),("ota_generation",0,i64::MAX)] {
        if !bounded(&data[k],min,max){return Err("Некорректные счётчики синхронизации");}
    }
    if !battery(&data["battery_mv"])||data["error"].as_str().is_none_or(|s|s.chars().count()>128) {return Err("Некорректное состояние датчика");}
    for k in ["replay","journal_end","boot_debug_supported"]{if !data[k].is_boolean(){return Err("Некорректный логический флаг");}}
    if !optional_int(&data["device_ack"],1,MAX_SEQ)||!optional_int(&data["device_lost_base"],0,MAX_SEQ)||!optional_int(&data["next_send_in_s"],0,604800){return Err("Некорректные дополнительные счётчики");}
    if !data["boot_debug_ack"].is_null()&&data["boot_debug_ack"].as_str().is_none_or(|s|!hex(s,32)){return Err("Некорректное подтверждение отладки");}
    if !data["boot_debug_ack"].is_null()&&!flag(&data,"boot_debug_supported"){return Err("Подтверждение отладки без поддержки протокола");}
    let device_ack=data["device_ack"].as_i64();
    if let Some(ack)=device_ack {
        if ack>num(&data,"next_seq")||data["device_lost_base"].as_i64().is_none_or(|n|n>num(&data,"lost")){return Err("Некорректные счётчики журнала для восстановления");}
    } else if flag(&data,"replay")||!data["device_lost_base"].is_null(){return Err("Не указан подтверждённый номер журнала");}
    let records=data["records"].as_array().ok_or("Некорректный список записей")?;
    let legacy=data["legacy_shape_seqs"].as_array().ok_or("Неверные номера старых записей журнала")?;
    if records.len()>100||legacy.len()>100{return Err("Слишком много записей");}
    let mut old=HashSet::new();
    for v in legacy {if !bounded(v,1,MAX_SEQ)||!old.insert(v.as_i64().unwrap_or_default()){return Err("Неверные номера старых записей журнала");}}
    let mut previous=0;
    let mut seqs=HashSet::new();
    for rec in records {
        let obj=rec.as_object().ok_or("Некорректная запись")?;
        if !only(obj,&RECORD_KEYS)||!bounded(&rec["seq"],1,MAX_SEQ)||!hex(text(rec,"boot_id"),16)||!bounded(&rec["uptime_s"],0,MAX_SEQ)
            ||!optional_int(&rec["measured_at"],1700000000,4102444800)||!matches!(text(rec,"time_quality"),"unknown"|"sntp"|"server"|"rtc")
            ||!optional_float(&rec["temperature"],-55.0,125.0)||!optional_float(&rec["humidity"],0.0,100.0)
            ||!battery(&rec["battery_mv"])||!bounded(&rec["interval_s"],1,604800)
            ||(obj.contains_key("error")&&!rec["error"].as_str().is_some_and(|s|matches!(s,""|"sensor_crc"|"sensor_io"))) {return Err("Некорректная запись датчика");}
        let seq=num(rec,"seq");
        if seq<=previous||seq>=num(&data,"next_seq"){return Err("Неверная последовательность записей");}
        previous=seq;seqs.insert(seq);
        if (text(rec,"time_quality")=="unknown")!=rec["measured_at"].is_null(){return Err("Качество времени не соответствует временной метке");}
        if text(rec,"error").is_empty() {
            if rec["temperature"].is_null(){return Err("Нет измерения или описания ошибки");}
            if !old.contains(&seq)&&!(flag(&data,"replay")&&device_ack.is_some_and(|a|seq<a)){
                if matches!(text(&data,"sensor_type"),"ds18b20"|"bmp280") {
                    if !rec["humidity"].is_null(){return Err("Этот датчик не измеряет влажность");}
                } else if rec["humidity"].is_null(){return Err("Нет показания влажности");}
            }
        } else if !rec["temperature"].is_null()||!rec["humidity"].is_null(){return Err("Ошибочное измерение не должно содержать значения");}
    }
    if !old.is_subset(&seqs){return Err("Неверные номера старых записей журнала");}
    Ok(data)
}
fn get_device(conn:&Connection,id:&str)->Result<Option<Value>,Box<dyn Error>> {
    Ok(super::sensor_read::rows(conn,"SELECT * FROM sensor_devices WHERE id=?",[id])?.pop())
}

fn update_config(conn:&Connection,d:&Value,id:&str,reported:i64)->Result<Value,Box<dyn Error>> {
    let raw=text(d,"config");
    let mut config:Value=serde_json::from_str(raw)?;
    let current=config["version"].as_i64().ok_or("missing configuration version")?;
    let latest=num(d,"config_version").max(reported);
    let pending=truth(d,"config_restore_pending");
    let needs=current<latest||(pending&&current==reported);
    if needs&&latest<MAX_VERSION {
        let next=current.max(latest)+1;
        conn.execute("INSERT OR IGNORE INTO sensor_config_history(device_id,version,config) VALUES(?,?,?)",params![id,current,raw])?;
        config["version"]=json!(next);
        conn.execute("UPDATE sensor_devices SET config=?,config_restore_pending=0 WHERE id=?",params![config.to_string(),id])?;
        event(conn,id,"config",&format!("Настройки повторно назначены в версии {next}"))?;
    } else if pending&&!needs {
        conn.execute("UPDATE sensor_devices SET config_restore_pending=0 WHERE id=?",[id])?;
    }
    Ok(config)
}

pub fn sync(conn:&Connection,id:&str,authorization:&str,input:&Map<String,Value>)->Result<Outcome,Box<dyn Error>> {
    let p=match validate(input){Ok(v)=>v,Err(e)=>return Ok(fail(422,e))};
    let now:i64=conn.query_row("SELECT unixepoch()",[],|r|r.get(0))?;
    let retention:Option<String>=conn.query_row("SELECT value FROM settings WHERE key='retention_days'",[],|r|r.get(0)).optional()?;
    let retention:i64=retention.unwrap_or_else(||std::env::var("TERMOKONTUR_RETENTION_DAYS").unwrap_or_else(|_|"0".to_owned())).parse()?;
    let cutoff=if retention==0 {0} else {now.saturating_sub(retention.saturating_mul(86400))};
    let Some(d)=get_device(conn,id)? else{return Ok(fail(404,"Датчик не найден"));};
    let token=authorization.strip_prefix("Bearer ").unwrap_or("");
    if text(&d,"token_hash").is_empty()||!super::offline_http::same_secret(text(&d,"token_hash"),&digest(token)){return Ok(fail(401,"Неверный ключ датчика"));}
    if !truth(&d,"enabled")||text(&d,"model")!=MODEL{return Ok(fail(403,"Датчик отключён администратором"));}
    let room=num(&d,"room_id");
    let active:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM rooms WHERE id=? AND active=1)",[room],|r|r.get(0))?;
    if !active{return Ok(fail(403,"Помещение отключено"));}
    if p["sensor_type"]!=d["sensor_type"]||p["model"]!=d["model"]{return Ok(fail(409,"Модель или тип датчика изменился. Зарегистрируйте его заново."));}
    let next=num(&p,"next_seq");
    let lost=num(&p,"lost");
    let mut ack=num(&d,"ack_seq");
    if next<ack||lost<num(&d,"lost"){return Ok(fail(409,"Счётчики устройства уменьшились; восстановите журнал"));}
    let device_ack=p["device_ack"].as_i64();
    if device_ack.is_some_and(|a|a>1)&&d["last_seen"].is_null()&&!truth(&d,"restore_pending"){return Ok(fail(409,"Подтверждённые замеры принадлежат прежней регистрации датчика"));}
    if device_ack.is_some_and(|a|ack<a)&&!flag(&p,"replay"){return Ok((200,json!({"ack_seq":ack,"replay_from":ack,"time":now})));}
    let replay_until=if flag(&p,"replay"){device_ack}else{None};
    let mut confirmed=num(&d,"acknowledged_lost");
    let legacy_restore=truth(&d,"restore_pending")&&device_ack.is_none();
    let initial_ack=ack;
    let records=p["records"].as_array().ok_or("missing records")?;
    for rec in records {
        let seq=num(rec,"seq");
        let measured=rec["measured_at"].as_i64();
        if measured.is_some_and(|n|n>now+300){return Ok(fail(422,"Измерение датировано будущим"));}
        let fp=fingerprint(rec);
        let old:Option<String>=conn.query_row("SELECT fingerprint FROM sensor_records WHERE device_id=?1 AND seq=?2 UNION ALL SELECT fingerprint FROM sensor_record_receipts WHERE device_id=?1 AND seq=?2 LIMIT 1",params![id,seq],|r|r.get(0)).optional()?;
        if let Some(old)=old {
            if old!=fp{return Ok(fail(409,"Содержимое существующего seq изменилось"));}
            continue;
        }
        if seq<ack{return Ok(fail(409,"Неизвестная запись ниже подтверждённого seq"));}
        let mut gap_from=ack;
        if let Some(until)=replay_until {
            if ack<until&&seq>ack {
                gap_from=seq.min(until);
                event(conn,id,"restore_gap",&format!("После восстановления в журнале нет записей [{ack},{gap_from})"))?;
            }
            if seq>=until {confirmed=confirmed.max(num(&p,"device_lost_base"));}
        }
        if seq>gap_from {
            let gap=seq-gap_from;
            if legacy_restore&&ack==initial_ack&&gap>lost-confirmed {
                event(conn,id,"restore_gap",&format!("Старая прошивка продолжила с {seq}; отсутствуют [{ack},{seq})"))?;
                confirmed=lost;
            } else if gap>lost-confirmed {return Ok(fail(409,"Разрыв seq не подтверждён счётчиком потерь"));}
            else {event(conn,id,"gap",&format!("Нет записей [{gap_from},{seq})"))?;confirmed+=gap;}
        }
        if measured.is_some_and(|n|n<cutoff) {
            conn.execute("INSERT INTO sensor_record_receipts VALUES(?,?,?)",params![id,seq,fp])?;
            ack=seq+1;continue;
        }
        let assigned:Option<i64>=if let Some(at)=measured {
            conn.query_row("SELECT room_id FROM sensor_room_history WHERE device_id=? AND starts_at<=? ORDER BY starts_at DESC LIMIT 1",params![id,at],|r|r.get(0)).optional()?
        } else {None};
        let assigned=assigned.unwrap_or(room);
        let temperature=rec["temperature"].as_f64();
        conn.execute("INSERT INTO sensor_records VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",params![id,seq,assigned,measured,now,text(rec,"boot_id"),num(rec,"uptime_s"),text(rec,"time_quality"),temperature,rec["humidity"].as_f64(),num(rec,"battery_mv"),num(rec,"interval_s"),text(rec,"error"),fp])?;
        if let (Some(at),Some(temp))=(measured,temperature) {
            if text(rec,"error").is_empty()&&(-40.0..=60.0).contains(&temp) {
                conn.execute("INSERT INTO readings(room_id,value,source,reporter,observed_at,external_id) VALUES(?,?,'ha',?,strftime('%Y-%m-%dT%H:%M:%S+00:00',?,'unixepoch'),?)",params![assigned,temp,format!("Датчик {id}"),at,format!("sensor:{id}:{seq}")])?;
            }
        }
        ack=seq+1;
    }
    if let Some(until)=replay_until {
        if ack<until&&(records.is_empty()||flag(&p,"journal_end")) {
            event(conn,id,"restore_gap",&format!("После восстановления в журнале нет записей [{ack},{until})"))?;
            ack=until;
        }
        if ack>=until{confirmed=confirmed.max(num(&p,"device_lost_base"));}
    }
    if flag(&p,"journal_end")&&ack<next {
        let gap=next-ack;
        if gap>lost-confirmed{return Ok(fail(409,"Конец журнала не подтверждён счётчиком потерь"));}
        event(conn,id,"gap",&format!("Нет записей [{ack},{next})"))?;
        confirmed+=gap;ack=next;
    }
    let complete=ack==next;
    conn.execute("UPDATE sensor_devices SET last_seen=?,firmware=?,battery_mv=?,rssi=?,boots=?,lost=?,ack_seq=?,config_version=?,acknowledged_lost=?,ota_failures=?,error=?,restore_pending=?,sync_incomplete=?,next_send_hint=?,last_complete_sync=CASE WHEN ? THEN ? ELSE last_complete_sync END,enrollment_hash=NULL WHERE id=?",
        params![now,text(&p,"firmware"),num(&p,"battery_mv"),num(&p,"rssi"),num(&p,"boots"),lost,ack,num(&p,"config_version"),confirmed,num(&p,"ota_failures"),text(&p,"error"),truth(&d,"restore_pending")&&ack==initial_ack,!complete,p["next_send_in_s"].as_i64().map(|n|now+n),complete,now,id])?;
    if !text(&p,"error").is_empty(){event(conn,id,"device_error",text(&p,"error"))?;}
    conn.execute("INSERT INTO sensor_mqtt_outbox(device_id) VALUES(?) ON CONFLICT(device_id) DO UPDATE SET generation=generation+1,next_retry=0",[id])?;
    let mut ota=Value::Null;
    if let Some(target)=d["target_firmware"].as_i64() {
        if let Some(mut firmware)=super::sensor_read::rows(conn,"SELECT id,version,sha256,length(image) size FROM sensor_firmware WHERE id=? AND model=?",params![target,text(&d,"model")])?.pop() {
            if (num(&p,"ota_generation")!=num(&d,"ota_generation")||num(&p,"ota_failures")<3)&&version(text(&firmware,"version"))>version(text(&p,"firmware")) {
                firmware["generation"]=d["ota_generation"].clone();ota=firmware;
            }
        }
    }
    let config=update_config(conn,&d,id,num(&p,"config_version"))?;
    let mut result=json!({"ack_seq":ack,"time":now,"config":config,"ota":ota});
    if flag(&p,"boot_debug_supported"){
        if let Some(command)=p["boot_debug_ack"].as_str(){
            let changed=conn.execute("UPDATE sensor_boot_debug SET accepted_at=? WHERE device_id=? AND command_id=? AND accepted_at IS NULL AND expires_at>?",params![now,id,command,now])?;
            if changed>0{event(conn,id,"boot_debug","Датчик подтвердил команду отладки")?;}
        }
        let (_,mut debug)=super::sensor_read::boot_debug(conn,id,now)?;
        if complete&&debug["status"]=="pending" {
            if let Some(obj)=debug.as_object_mut(){obj.remove("status");obj.remove("accepted_at");}
            result["boot_debug"]=debug;result["ota"]=Value::Null;
        }
    }
    Ok((200,result))
}
