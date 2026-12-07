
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
