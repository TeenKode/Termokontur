//! Administrator-only factory defaults and USB setup profile.
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::{error::Error, net::Ipv4Addr};
use super::sensor_write::Outcome;

const KEY: &str = "sensor_setup_defaults";
const TYPES: [&str; 8] = ["sht4x","sht3x","aht20","bme280","bmp280","dht11","dht22","ds18b20"];

fn value_error(field: &str, value: &Value, message: &str) -> Value {
    json!({"type":"value_error","loc":["body",field],"msg":format!("Value error, {message}"),"input":value,"ctx":{"error":{}}})
}

fn parse(input: &Map<String, Value>) -> Result<Value, Vec<Value>> {
    let mut errors = Vec::new();
    let mut result = json!({"sensor_type":"sht4x","ssid":"","password":null,"dns_primary":"","dns_secondary":""});
    if let Some(v) = input.get("sensor_type") {
        if v.as_str().is_some_and(|s| TYPES.contains(&s)) {
            result["sensor_type"] = v.clone();
        } else {
            let expected = "'sht4x', 'sht3x', 'aht20', 'bme280', 'bmp280', 'dht11', 'dht22' or 'ds18b20'";
            errors.push(json!({"type":"literal_error","loc":["body","sensor_type"],"msg":format!("Input should be {expected}"),"input":v,"ctx":{"expected":expected}}));
        }
    }
    for field in ["ssid","password","dns_primary","dns_secondary"] {
        let Some(v) = input.get(field) else { continue; };
        if field == "password" && v.is_null() { continue; }
        let Some(s) = v.as_str() else {
            errors.push(json!({"type":"string_type","loc":["body",field],"msg":"Input should be a valid string","input":v}));
            continue;
        };
        if field == "ssid" && (s.contains('\0') || s.len() > 32) {
            errors.push(value_error(field,v,"Название Wi-Fi должно занимать не более 32 байт"));
            continue;
        }
        if field.starts_with("dns_") {
            let s = s.trim();
            if !s.is_empty() {
                match s.parse::<Ipv4Addr>() {
                    Ok(ip) if !ip.is_unspecified() && !ip.is_loopback() && ip.octets()[0] < 224 => result[field] = json!(ip.to_string()),
                    _ => errors.push(value_error(field,v,"DNS должен быть корректным IPv4-адресом")),
                }
            }
        } else {
            result[field] = v.clone();
        }
    }
    let empty = Map::new();
    let config = match input.get("config") {
        None => Some(&empty),
        Some(v) => match v.as_object() {
            Some(obj) => Some(obj),
            None => {
                errors.push(json!({"type":"model_type","loc":["body","config"],"msg":"Input should be a valid dictionary or instance of Config","input":v,"ctx":{"class_name":"Config"}}));
                None
            }
        },
    };
    if let Some(config) = config {
        match super::sensor_write::config(config) {
            Ok(c) => result["config"] = c,
            Err(mut nested) => {
                for e in &mut nested {
                    if let Some(loc) = e["loc"].as_array_mut() { loc.insert(1,json!("config")); }
                }
                errors.extend(nested);
            }
        }
    }
    for (key,v) in input {
        if !matches!(key.as_str(),"sensor_type"|"ssid"|"password"|"dns_primary"|"dns_secondary"|"config") {
            errors.push(json!({"type":"extra_forbidden","loc":["body",key],"msg":"Extra inputs are not permitted","input":v}));
        }
    }
    if errors.is_empty() { Ok(result) } else { Err(errors) }
}

fn load(conn: &Connection) -> Result<Value, Box<dyn Error>> {
    let raw: Option<String> = conn.query_row("SELECT value FROM settings WHERE key=?",[KEY],|r|r.get(0)).optional()?;
    let input: Map<String,Value> = raw.as_deref().map(serde_json::from_str).transpose()?.unwrap_or_default();
    parse(&input).map_err(|_| "Invalid saved setup defaults".into())
}

fn public(mut profile: Value) -> Value {
    let configured = profile["password"].as_str().is_some_and(|s| !s.is_empty());
    if let Some(obj) = profile.as_object_mut() { obj.remove("password"); }
    profile["password_configured"] = json!(configured);
    profile
}

pub fn read(conn: &Connection, usb: bool) -> Result<Value, Box<dyn Error>> {
    let mut profile = load(conn)?;
    if usb {
        if profile["password"].is_null() { profile["password"] = json!(""); }
        Ok(profile)
    } else { Ok(public(profile)) }
}

// The caller owns the immediate write transaction and audit.
pub fn save(conn: &Connection, input: &Map<String,Value>) -> Result<Outcome, Box<dyn Error>> {
    let mut profile = match parse(input) {
        Ok(p) => p,
        Err(errors) => return Ok((422,json!({"detail":errors}))),
    };
    if let Some(password) = profile["password"].as_str().filter(|s| !s.is_empty()) {
        if profile["ssid"] == "" {
            return Ok((422,json!({"detail":"Укажите сеть Wi-Fi для пароля"})));
        }
        if password.contains('\0') || !(8..=63).contains(&password.len()) {
            return Ok((422,json!({"detail":"Пароль Wi-Fi должен занимать от 8 до 63 байт"})));
        }
    }
    let current = load(conn)?;
    if profile["password"].is_null() && current["ssid"] == profile["ssid"] {
        profile["password"] = current["password"].clone();
    }
    profile["config"]["version"] = json!(1);
    conn.execute("INSERT INTO settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",rusqlite::params![KEY,profile.to_string()])?;
    Ok((200,public(profile)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn password_is_private_and_only_preserved_for_same_network() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT)").unwrap();
        for (input, expected) in [
            (json!({"ssid":"test","password":"test-password","config":{"version":9}}),"test-password"),
            (json!({"ssid":"test"}),"test-password"),
            (json!({"ssid":"other"}),""),
            (json!({"ssid":"other","password":"another-password"}),"another-password"),
            (json!({"ssid":"other","password":""}),""),
        ] {
            let (status,body) = save(&c,input.as_object().unwrap()).unwrap();
            assert_eq!(status,200);
            assert!(body.get("password").is_none());
            assert_eq!(body["password_configured"],json!(!expected.is_empty()));
            assert_eq!(body["config"]["version"],1);
            assert_eq!(read(&c,true).unwrap()["password"],expected);
        }
    }

    #[test]
    fn rejects_invalid_wifi_dns_and_nested_config() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT)").unwrap();
        for input in [
            json!({"ssid":"я".repeat(17)}),
            json!({"ssid":"bad\u{0000}ssid"}),
            json!({"dns_primary":"127.0.0.1"}),
            json!({"dns_secondary":"224.0.0.1"}),
            json!({"dns_primary":"0.0.0.0"}),
            json!({"dns_primary":"::1"}),
            json!({"ssid":"test","password":"short"}),
            json!({"password":"test-password"}),
            json!({"config":{"measure_s":0}}),
        ] {
            assert_eq!(save(&c,input.as_object().unwrap()).unwrap().0,422);
        }
        let count: i64 = c.query_row("SELECT count(*) FROM settings",[],|r|r.get(0)).unwrap();
        assert_eq!(count,0);
    }
}
