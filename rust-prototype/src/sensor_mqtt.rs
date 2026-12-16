
use rusqlite::{Connection,OptionalExtension};
use serde_json::{Value,Map,json};
use std::error::Error;
use super::sensor_write::Outcome;

fn defaults()->Value {json!({"enabled":false,"host":"","port":8883,"tls":true,"username":"","password":null,"discovery_prefix":"homeassistant"})}
fn configuration(conn:&Connection)->Result<Value,Box<dyn Error>> {
    let raw:Option<String>=conn.query_row("SELECT data FROM sensor_mqtt_settings WHERE id=1",[],|r|r.get(0)).optional()?;
    Ok(raw.as_deref().map(serde_json::from_str).transpose()?.unwrap_or_else(defaults))
}
pub fn public(conn:&Connection)->Result<Value,Box<dyn Error>> {
    let mut config=configuration(conn)?;
    let obj=config.as_object_mut().ok_or("invalid MQTT settings")?;
    let configured=obj.remove("password").and_then(|v|v.as_str().map(|s|!s.is_empty())).unwrap_or(false);
    obj.insert("password_configured".into(),json!(configured));
    obj.insert("outbox".into(),json!(super::sensor_read::rows(conn,"SELECT device_id,attempts,error,next_retry FROM sensor_mqtt_outbox",[])?));
    Ok(config)
}
fn invalid(errors:Vec<Value>)->Outcome {(422,json!({"detail":errors}))}
pub fn configure(conn:&Connection,input:&Map<String,Value>)->Result<Outcome,Box<dyn Error>> {
    let mut data=defaults();
    let mut errors=Vec::new();
    for key in ["enabled","host","port","tls","username","password","discovery_prefix"] {
        let Some(value)=input.get(key) else {continue;};
        let err=match key {
            "enabled"|"tls" if !value.is_boolean()=>Some(json!({"type":"bool_type","loc":["body",key],"msg":"Input should be a valid boolean","input":value})),
            "port"=>match value.as_i64() {
                None=>Some(json!({"type":"int_type","loc":["body",key],"msg":"Input should be a valid integer","input":value})),
                Some(n) if n<1=>Some(json!({"type":"greater_than_equal","loc":["body",key],"msg":"Input should be greater than or equal to 1","input":value,"ctx":{"ge":1}})),
                Some(n) if n>65535=>Some(json!({"type":"less_than_equal","loc":["body",key],"msg":"Input should be less than or equal to 65535","input":value,"ctx":{"le":65535}})),
                _=>None,
            },
            "enabled"|"tls"=>None,
            "password" if value.is_null()=>None,
            _=>match value.as_str() {
                None=>Some(json!({"type":"string_type","loc":["body",key],"msg":"Input should be a valid string","input":value})),
                Some(s)=>{
                    let max=match key {"host"=>253,"username"=>128,"password"=>256,_=>usize::MAX};
                    let pattern=match key {"host"=>Some("^[A-Za-z0-9.:-]*$"),"discovery_prefix"=>Some("^[A-Za-z0-9_-]{1,64}$"),_=>None};
                    let matches=match key {
                        "host"=>s.bytes().all(|b|b.is_ascii_alphanumeric()||b".:-".contains(&b)),
                        "discovery_prefix"=>(1..=64).contains(&s.len())&&s.bytes().all(|b|b.is_ascii_alphanumeric()||b"_-".contains(&b)),
                        _=>true,
                    };
                    if s.chars().count()>max {Some(json!({"type":"string_too_long","loc":["body",key],"msg":format!("String should have at most {max} characters"),"input":value,"ctx":{"max_length":max}}))}
                    else if !matches {Some(json!({"type":"string_pattern_mismatch","loc":["body",key],"msg":format!("String should match pattern '{}'",pattern.unwrap_or_default()),"input":value,"ctx":{"pattern":pattern}}))}
                    else {None}
                },
            },
        };
        if let Some(err)=err{errors.push(err);}else{data[key]=value.clone();}
    }
    for (k,v) in input {if data.get(k).is_none(){errors.push(json!({"type":"extra_forbidden","loc":["body",k],"msg":"Extra inputs are not permitted","input":v}));}}
    if !errors.is_empty(){return Ok(invalid(errors));}
    if data["enabled"]==true&&data["host"]==""{return Ok(invalid(vec![json!({"type":"value_error","loc":["body"],"msg":"Value error, Укажите MQTT-сервер","input":input,"ctx":{"error":{}}})]));}
    if data["password"].is_null(){data["password"]=configuration(conn)?["password"].clone();}
    conn.execute("INSERT INTO sensor_mqtt_settings VALUES(1,?) ON CONFLICT(id) DO UPDATE SET data=excluded.data",[data.to_string()])?;
    conn.execute("INSERT INTO sensor_mqtt_outbox(device_id) SELECT id FROM sensor_devices WHERE 1 ON CONFLICT(device_id) DO UPDATE SET generation=generation+1,next_retry=0",[])?;
    Ok((200,public(conn)?))
}

type Message=(String,String);

fn messages(conn:&Connection,device:Value,latest:Option<Value>,config:&Value,now:i64)->Result<Vec<Message>,Box<dyn Error>> {
    let id=device["id"].as_str().ok_or("invalid device id")?;
    let base=format!("termokontur/{id}");
    let prefix=config["discovery_prefix"].as_str().ok_or("invalid discovery prefix")?;
    let sensor_type=device["sensor_type"].as_str().unwrap_or("sht4x");
    let common=json!({"identifiers":[id],"name":device["name"],"manufacturer":"Термоконтур","model":sensor_type,"sw_version":device["firmware"]});
    let mut result=Vec::new();
    for (key,name,unit,class) in [
        ("temperature","Температура","°C","temperature"),
        ("humidity","Влажность","%","humidity"),
        ("voltage","Напряжение аккумулятора","V","voltage"),
        ("rssi","Сигнал Wi-Fi","dBm","signal_strength"),
    ] {
        let topic=format!("{prefix}/sensor/{id}/{key}/config");
        if key=="humidity"&&matches!(sensor_type,"ds18b20"|"bmp280"){
            result.push((topic,String::new()));continue;
        }
        let discovery=json!({"name":name,"unique_id":format!("{id}_{key}"),"state_topic":format!("{base}/state"),
            "value_template":format!("{{{{ value_json.{key} }}}}"),"device_class":class,"unit_of_measurement":unit,
            "device":common,"availability_topic":format!("{base}/availability"),"state_class":"measurement"});
        result.push((topic,discovery.to_string()));
    }
    let voltage=device["battery_mv"].as_i64().filter(|n|*n!=0).map(|n|n as f64/1000.0);
    let mut state=json!({"voltage":voltage,"rssi":device["rssi"],"measured_at":null,"temperature":null,"humidity":null});
    if let Some(latest)=latest {
        for key in ["temperature","humidity"]{state[key]=latest[key].clone();}
        if let Some(epoch)=latest["measured_at"].as_i64().filter(|n|*n!=0){
            let stamp:String=conn.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%S+00:00',?,'unixepoch')",[epoch],|r|r.get(0))?;
            state["measured_at"]=json!(stamp);
        }
    }
    result.push((format!("{base}/state"),state.to_string()));
    let public=super::sensor_read::public_device(conn,device,now)?;
    let status=public["status"].as_str().unwrap_or_default();
    let availability=if matches!(status,"stale"|"disabled"|"not_enrolled"|"waiting") {"offline"}else{"online"};
    result.push((format!("{base}/availability"),availability.to_owned()));
    Ok(result)
}

pub fn preview(path:&std::path::Path,id:&str)->Result<Vec<Message>,Box<dyn Error>> {
    let conn=Connection::open_with_flags(path,rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::from_secs(15))?;
    conn.pragma_update(None,"query_only",true)?;
    conn.execute_batch("BEGIN")?;
    let device=super::sensor_read::rows(&conn,"SELECT d.*,h.config AS previous_config FROM sensor_devices d LEFT JOIN sensor_config_history h ON h.device_id=d.id AND h.version=d.config_version WHERE d.id=?",[id])?.pop().ok_or("unknown sensor")?;
    let latest=super::sensor_read::rows(&conn,"SELECT * FROM sensor_records WHERE device_id=? AND error='' ORDER BY seq DESC LIMIT 1",[id])?.pop();
    let now:i64=conn.query_row("SELECT unixepoch()",[],|r|r.get(0))?;
    messages(&conn,device,latest,&configuration(&conn)?,now)
}

pub fn outbox_result(conn:&mut Connection,input:&Value)->Result<Value,Box<dyn Error>> {
    use rusqlite::{params,TransactionBehavior};
    let id=input["device_id"].as_str().ok_or("missing device_id")?;
    let generation=input["generation"].as_i64().filter(|n|*n>=1).ok_or("invalid generation")?;
    let delivered=input["delivered"].as_bool().ok_or("missing delivered flag")?;
    // This offline harness accepts only the class name, never network error text,
    // which might contain an endpoint or credentials.
    let failure=if delivered {None} else {
        Some(input["error"].as_str().filter(|s|!s.is_empty()&&s.len()<=128&&s.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'_')).ok_or("invalid error class")?)
    };
    let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed=if let Some(failure)=failure {
        let attempts:Option<i64>=tx.query_row("SELECT attempts FROM sensor_mqtt_outbox WHERE device_id=? AND generation=?",params![id,generation],|r|r.get(0)).optional()?;
        if let Some(attempts)=attempts {
            let next=attempts.saturating_add(1);
            let delay=(30_i64*2_i64.pow(next.clamp(0,7) as u32)).min(3600);
            tx.execute("UPDATE sensor_mqtt_outbox SET attempts=?,next_retry=unixepoch()+?,error=? WHERE device_id=? AND generation=?",params![next,delay,failure,id,generation])?
        } else {0}
    } else {tx.execute("DELETE FROM sensor_mqtt_outbox WHERE device_id=? AND generation=?",params![id,generation])?};
    tx.commit()?;
    Ok(json!({"changed":changed==1}))
}


fn publish_confirmed(client:&rumqttc::Client,connection:&mut rumqttc::Connection,topic:String,payload:String)->Result<(),&'static str> {
    use rumqttc::{Event,Incoming,Outgoing,QoS};
    use std::time::{Duration,Instant};
    client.try_publish(topic,QoS::AtLeastOnce,true,payload.into_bytes()).map_err(|_|"PublishError")?;
    let deadline=Instant::now()+Duration::from_secs(5);
    let mut packet=None;
    loop {
        let remaining=deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero(){return Err("TimeoutError");}
        match connection.recv_timeout(remaining) {
            Ok(Ok(Event::Outgoing(Outgoing::Publish(id)))) if id!=0=>packet=Some(id),
            Ok(Ok(Event::Incoming(Incoming::PubAck(ack)))) if packet==Some(ack.pkid)=>return Ok(()),
            Ok(Ok(_))=>{},
            Ok(Err(_))=>return Err("ConnectionError"),
            Err(_)=>return Err("TimeoutError"),
        }
    }
}

pub fn process_queue(conn:&mut Connection,path:&std::path::Path)->Result<Value,Box<dyn Error>> {
    use rumqttc::{Client,MqttOptions,TlsConfiguration,Transport};
    use std::time::Duration;
    let config=configuration(conn)?;
    if config["enabled"]!=true {return Ok(json!({"attempted":0,"delivered":0,"failed":0}));}
    let now:i64=conn.query_row("SELECT unixepoch()",[],|r|r.get(0))?;
    let devices=super::sensor_read::rows(conn,"SELECT d.*,h.config AS previous_config FROM sensor_devices d LEFT JOIN sensor_config_history h ON h.device_id=d.id AND h.version=d.config_version WHERE d.last_seen IS NOT NULL",[])?;
    for d in devices {
        let public=super::sensor_read::public_device(conn,d,now)?;
        if matches!(public["status"].as_str(),Some("stale"|"disabled")){
            conn.execute("INSERT OR IGNORE INTO sensor_mqtt_outbox(device_id) VALUES(?)",[public["id"].as_str().ok_or("invalid device")?])?;
        }
    }
    let pending=super::sensor_read::rows(conn,"SELECT * FROM sensor_mqtt_outbox WHERE next_retry<=? LIMIT 20",[now])?;
    if pending.is_empty(){return Ok(json!({"attempted":0,"delivered":0,"failed":0}));}
    let host=config["host"].as_str().filter(|s|!s.is_empty()).ok_or("invalid broker host")?;
    let port=u16::try_from(config["port"].as_i64().ok_or("invalid broker port")?)?;
    let key=super::sensor_write::digest(&path.canonicalize()?.to_string_lossy());
    let mut options=MqttOptions::new(format!("termokontur-{}",&key[..12]),host,port);
    options.set_keep_alive(Duration::from_secs(30));
    if config["tls"]==true {options.set_transport(Transport::tls_with_config(TlsConfiguration::Native));}
    if let Some(username)=config["username"].as_str().filter(|s|!s.is_empty()){
        options.set_credentials(username,config["password"].as_str().unwrap_or_default());
    }
    let (client,mut connection)=Client::new(options,1);
    let mut delivered=0;
    let mut failure=None;
    for item in &pending {
        let id=item["device_id"].as_str().ok_or("invalid queued device")?;
        let d=super::sensor_read::rows(conn,"SELECT d.*,h.config AS previous_config FROM sensor_devices d LEFT JOIN sensor_config_history h ON h.device_id=d.id AND h.version=d.config_version WHERE d.id=?",[id])?.pop().ok_or("unknown queued sensor")?;
        let latest=super::sensor_read::rows(conn,"SELECT * FROM sensor_records WHERE device_id=? AND error='' ORDER BY seq DESC LIMIT 1",[id])?.pop();
        for (topic,payload) in messages(conn,d,latest,&config,now)? {
            if let Err(reason)=publish_confirmed(&client,&mut connection,topic,payload){
                failure=Some(reason);break;
            }
        }
        if failure.is_some(){break;}
        outbox_result(conn,&json!({"device_id":id,"generation":item["generation"],"delivered":true}))?;
        delivered+=1;
    }
    let mut failed=0;
    if let Some(reason)=failure {
        // A successfully delivered or superseded generation is never rescheduled.
        for item in &pending {
            let result=outbox_result(conn,&json!({"device_id":item["device_id"],"generation":item["generation"],"delivered":false,"error":reason}))?;
            if result["changed"]==true {failed+=1;}
        }
    } else if client.try_disconnect().is_ok() {
        let _=connection.recv_timeout(Duration::from_millis(500));
    }
    Ok(json!({"attempted":pending.len(),"delivered":delivered,"failed":failed}))
}

pub fn drain_copy(source:&std::path::Path,target:&std::path::Path)->Result<Value,Box<dyn Error>> {
    super::offline_write::copy_snapshot(source,target)?;
    let mut conn=Connection::open_with_flags(target,rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(std::time::Duration::from_secs(15))?;
    conn.pragma_update(None,"foreign_keys",true)?;
    process_queue(&mut conn,target)
}

#[cfg(test)]
mod queue_tests {
    use super::*;
    #[test]
    fn old_generation_cannot_ack_or_backoff_a_newer_measurement() {
        let mut c=Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE sensor_mqtt_outbox(device_id TEXT PRIMARY KEY,generation INTEGER,attempts INTEGER,next_retry INTEGER,error TEXT); INSERT INTO sensor_mqtt_outbox VALUES('sensor',2,0,0,'');").unwrap();
        for delivered in [true,false] {
            let r=outbox_result(&mut c,&json!({"device_id":"sensor","generation":1,"delivered":delivered,"error":"TimeoutError"})).unwrap();
            assert_eq!(r,json!({"changed":false}));
        }
        let r=outbox_result(&mut c,&json!({"device_id":"sensor","generation":2,"delivered":false,"error":"TimeoutError"})).unwrap();
        assert_eq!(r,json!({"changed":true}));
        let row:(i64,i64,String)=c.query_row("SELECT attempts,next_retry-unixepoch(),error FROM sensor_mqtt_outbox",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
        assert_eq!(row.0,1);
        assert!((59..=60).contains(&row.1));
        assert_eq!(row.2,"TimeoutError");
        c.execute("UPDATE sensor_mqtt_outbox SET attempts=100",[]).unwrap();
        outbox_result(&mut c,&json!({"device_id":"sensor","generation":2,"delivered":false,"error":"TimeoutError"})).unwrap();
        let delay:i64=c.query_row("SELECT next_retry-unixepoch() FROM sensor_mqtt_outbox",[],|r|r.get(0)).unwrap();
        assert!((3599..=3600).contains(&delay));
        let r=outbox_result(&mut c,&json!({"device_id":"sensor","generation":2,"delivered":true})).unwrap();
        assert_eq!(r,json!({"changed":true}));
        let count:i64=c.query_row("SELECT count(*) FROM sensor_mqtt_outbox",[],|r|r.get(0)).unwrap();
        assert_eq!(count,0);
    }
}
