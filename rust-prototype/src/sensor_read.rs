//! Administrative sensor history and firmware metadata; never return firmware blobs or credentials.
use rusqlite::{types::ValueRef, Connection, Params};
use serde_json::{json,Map,Value};
use std::error::Error;

fn rows<P: Params>(conn: &Connection, sql: &str, params: P) -> Result<Vec<Value>,Box<dyn Error>> {
    let mut statement=conn.prepare(sql)?;
    let names:Vec<String>=statement.column_names().iter().map(|name|(*name).to_owned()).collect();
    let mut query=statement.query(params)?;
    let mut result=Vec::new();
    while let Some(row)=query.next()? {
        let mut item=Map::new();
        for (index,name) in names.iter().enumerate() {
            let value=match row.get_ref(index)? {
                ValueRef::Null=>Value::Null,
                ValueRef::Integer(v)=>json!(v),
                ValueRef::Real(v)=>json!(v),
                ValueRef::Text(v)=>json!(std::str::from_utf8(v)?),
                ValueRef::Blob(_)=>return Err("Unexpected binary column in sensor metadata".into()),
            };
            item.insert(name.clone(),value);
        }
        result.push(Value::Object(item));
    }
    Ok(result)
}

fn exists(conn: &Connection,device: &str)->rusqlite::Result<bool> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM sensor_devices WHERE id=?)",[device],|row|row.get(0))
}

pub fn records(conn:&Connection,device:&str,limit:i64,before:Option<i64>)->Result<Option<Vec<Value>>,Box<dyn Error>> {
    if !exists(conn,device)? {return Ok(None);}
    Ok(Some(rows(conn,"SELECT * FROM sensor_records WHERE device_id=?1 AND (?2 IS NULL OR seq<?2) ORDER BY seq DESC LIMIT ?3",rusqlite::params![device,before,limit])?))
}

pub fn events(conn:&Connection,device:&str)->Result<Option<Vec<Value>>,Box<dyn Error>> {
    if !exists(conn,device)? {return Ok(None);}
    Ok(Some(rows(conn,"SELECT * FROM sensor_events WHERE device_id=? ORDER BY id DESC LIMIT 100",[device])?))
}

pub fn firmware(conn:&Connection)->Result<Vec<Value>,Box<dyn Error>> {
    rows(conn,"SELECT id,version,model,sha256,length(image) size,created_at FROM sensor_firmware ORDER BY id DESC",[])
}
