//! Administrative sensor history and firmware metadata; never return firmware blobs or credentials.
use axum::body::{Body,Bytes};
use rusqlite::{types::ValueRef, Connection, OptionalExtension, Params};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use serde_json::{json,Map,Value};
use std::error::Error;

pub(crate) fn rows<P: Params>(conn: &Connection, sql: &str, params: P) -> Result<Vec<Value>,Box<dyn Error>> {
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

// Sensor history uses the Python default CSV dialect (comma rather than the
// semicolon-separated reports), retaining nullable fields and raw record text.
fn csv_field(out:&mut String,field:&str) {
    if field.contains([',','"','\r','\n']) {
        out.push('"');
        for ch in field.chars() {
            if ch=='"' {out.push('"');}
            out.push(ch);
        }
        out.push('"');
    } else {
        out.push_str(field);
    }
}

fn csv_real(value:f64)->String {
    // SQLite REAL maps to Python float even when its fractional part is zero.
    // Debug formatting also keeps .0 and uses the shortest round-trip digits.
    let raw=format!("{value:?}");
    if let Some((mantissa,exponent))=raw.split_once('e') {
        if let Ok(exp)=exponent.parse::<i32>() {
            return format!("{mantissa}e{exp:+03}");
        }
    }
    raw
}

type CsvChunk=Result<Bytes,std::io::Error>;
const CSV_HEADER:&str="\u{feff}seq,measured_at,received_at,time_quality,temperature,humidity,battery_mv,error\r\n";

fn stream_records(conn:&Connection,device:&str,sender:&mpsc::Sender<CsvChunk>)->Result<(),Box<dyn Error>> {
    if sender.blocking_send(Ok(Bytes::from_static(CSV_HEADER.as_bytes()))).is_err() {return Ok(());}
    // Keep a single SQLite cursor alive for the entire download, so concurrent
    // inserts cannot change the result midway through a slow export.
    let mut output=String::new();
    let mut count=0;
    let mut statement=conn.prepare("SELECT seq,measured_at,received_at,time_quality,temperature,humidity,battery_mv,error
        FROM sensor_records WHERE device_id=? ORDER BY seq DESC")?;
    let mut records=statement.query([device])?;
    while let Some(row)=records.next()? {
        if sender.is_closed() {return Ok(());}
        for index in 0..8 {
            if index>0 {output.push(',');}
            match row.get_ref(index)? {
                ValueRef::Null=>{},
                ValueRef::Integer(value)=>csv_field(&mut output,&value.to_string()),
                ValueRef::Real(value)=>csv_field(&mut output,&csv_real(value)),
                ValueRef::Text(value)=>csv_field(&mut output,std::str::from_utf8(value)?),
                ValueRef::Blob(_)=>return Err("Unexpected binary column in sensor CSV".into()),
            }
        }
        output.push_str("\r\n");
        count+=1;
        if count==500 {
            if sender.blocking_send(Ok(Bytes::from(std::mem::take(&mut output)))).is_err() {return Ok(());}
            count=0;
        }
    }
    if !output.is_empty() {
        let _=sender.blocking_send(Ok(Bytes::from(output)));
    }
    Ok(())
}

pub fn export_records(conn:Connection,device:String)->Result<Option<Body>,Box<dyn Error>> {
    if !exists(&conn,&device)? {return Ok(None);}
    let (sender,receiver)=mpsc::channel::<CsvChunk>(2);
    tokio::task::spawn_blocking(move || {
        if let Err(error)=stream_records(&conn,&device,&sender) {
            let _=sender.blocking_send(Err(std::io::Error::other(error.to_string())));
        }
    });
    Ok(Some(Body::from_stream(ReceiverStream::new(receiver))))
}

pub fn events(conn:&Connection,device:&str)->Result<Option<Vec<Value>>,Box<dyn Error>> {
    if !exists(conn,device)? {return Ok(None);}
    Ok(Some(rows(conn,"SELECT * FROM sensor_events WHERE device_id=? ORDER BY id DESC LIMIT 100",[device])?))
}

pub fn firmware(conn:&Connection)->Result<Vec<Value>,Box<dyn Error>> {
    rows(conn,"SELECT id,version,model,sha256,length(image) size,created_at FROM sensor_firmware ORDER BY id DESC",[])
}

fn number(value: &Value, name: &str) -> Result<i64, Box<dyn Error>> {
    value[name].as_i64().ok_or_else(|| format!("Invalid integer in sensor field {name}").into())
}

fn schedule(conn: &Connection, device: &Value, applied: Option<&Value>) -> Result<Option<(i64,i64)>,Box<dyn Error>> {
    let scheduled = if let Some(hint) = device["next_send_hint"].as_i64() {
        hint
    } else {
        let Some(config) = applied else { return Ok(None); };
        let last = match device["last_seen"].as_i64().filter(|n| *n != 0) {
            Some(n) => n,
            None => conn.query_row("SELECT unixepoch(?)",[device["created_at"].as_str().ok_or("invalid created_at")?],|r|r.get::<_,i64>(0))?,
        };
        last.checked_add(number(config,"send_s")?).ok_or("schedule overflow")?
    };
    let grace = if let Some(config) = applied {
        number(config,"measure_s")?.saturating_mul(2).clamp(900,3600)
    } else { 3600 };
    Ok(Some((scheduled,scheduled.checked_add(grace).ok_or("deadline overflow")?)))
}

pub(crate) fn public_device(conn: &Connection, mut device: Value, now:i64) -> Result<Value,Box<dyn Error>> {
    let config: Value = serde_json::from_str(device["config"].as_str().ok_or("invalid config")?)?;
    let previous = device["previous_config"].as_str().map(serde_json::from_str::<Value>).transpose()?;
    let applied = if device["last_seen"].is_null() || device["config_version"] == config["version"] {
        Some(&config)
    } else { previous.as_ref() };
    let times = schedule(conn,&device,applied)?;
    let low = if let (Some(battery),Some(c)) = (device["battery_mv"].as_i64().filter(|n|*n!=0),applied) {
        battery <= number(c,"cutoff_mv")?.max(number(c,"wifi_min_mv")?).saturating_add(150).min(4200)
    } else { false };
    let enrolled = device["hardware_id"].as_str().is_some_and(|s|!s.is_empty());
    let enabled = number(&device,"enabled")? != 0 && config["enabled"].as_bool().ok_or("invalid enabled config")?;
    let pending = enrolled && (number(&device,"config_restore_pending")? != 0 || device["config_version"] != config["version"]);
    let incomplete = number(&device,"sync_incomplete")? != 0;
    let retired = device["model"] != "c3-sht40-v1";
    let identity = device["identity_state"].as_str().unwrap_or_default();
    let blocked = matches!(identity,"pending"|"rejected");
    let status = if retired {"retired"} else if identity=="rejected" {"rejected"}
        else if identity=="pending" {"authorization_pending"}
        else if !enabled {"disabled"} else if !enrolled {"not_enrolled"}
        else if times.is_some_and(|(_,deadline)| now>deadline) {"stale"}
        else if device["last_seen"].as_i64().unwrap_or(0)==0 {"waiting"}
        else if low {"low_battery"} else if incomplete {"sync_incomplete"}
        else if device["measurement_issue"].as_str().is_some_and(|s|!s.is_empty()) {"measurement_unavailable"}
        else {"recent"};
    let next = if !retired && !blocked && enabled && enrolled { times.map(|(next,_)|next) } else {None};
    let obj = device.as_object_mut().ok_or("invalid sensor row")?;
    for key in ["token_hash","enrollment_hash","restore_pending","config_restore_pending","previous_config","next_send_hint"] {
        obj.remove(key);
    }
    obj.insert("config".into(),config);
    obj.insert("config_pending".into(),json!(pending));
    obj.insert("sync_incomplete".into(),json!(incomplete));
    obj.insert("next_sync_at".into(),json!(next));
    obj.insert("status".into(),json!(status));
    if retired { obj.insert("enabled".into(),json!(0)); }
    Ok(device)
}

pub fn devices(conn:&Connection,now:i64)->Result<Vec<Value>,Box<dyn Error>> {
    let data=rows(conn,"SELECT d.*,r.name AS room_name,r.building,i.fingerprint AS identity_fingerprint,
        i.state AS identity_state,h.config AS previous_config,
        valid.measured_at AS last_valid_at,valid.temperature AS last_valid_temperature,
        CASE WHEN newest.error<>'' THEN newest.error WHEN newest.seq IS NULL THEN NULL
        WHEN newest.measured_at IS NULL THEN 'unknown_time'
        WHEN newest.temperature IS NULL OR newest.temperature NOT BETWEEN -40 AND 60 THEN 'outside_report_range' END AS measurement_issue
        FROM sensor_devices d JOIN rooms r ON r.id=d.room_id
        LEFT JOIN sensor_identities i ON i.device_id=d.id
        LEFT JOIN sensor_config_history h ON h.device_id=d.id AND h.version=d.config_version
        LEFT JOIN sensor_records newest ON newest.device_id=d.id AND newest.seq=(
            SELECT seq FROM sensor_records WHERE device_id=d.id AND room_id=d.room_id ORDER BY seq DESC LIMIT 1)
        LEFT JOIN sensor_records valid ON valid.device_id=d.id AND valid.seq=(
            SELECT seq FROM sensor_records WHERE device_id=d.id AND room_id=d.room_id AND measured_at IS NOT NULL
            AND error='' AND temperature BETWEEN -40 AND 60 ORDER BY measured_at DESC,seq DESC LIMIT 1)
        ORDER BY r.building,r.name,d.name",[])?;
    data.into_iter().map(|device|public_device(conn,device,now)).collect()
}

pub fn boot_debug(conn:&Connection,device:&str,now:i64)->Result<(u16,Value),Box<dyn Error>> {
    let model:Option<String>=conn.query_row("SELECT model FROM sensor_devices WHERE id=?",[device],|r|r.get(0)).optional()?;
    match model.as_deref() {
        None=>return Ok((404,json!({"detail":"Датчик не найден"}))),
        Some("c3-sht40-v1")=>{},
        Some(_)=>return Ok((410,json!({"detail":"Поддержка модели завершена. История показаний доступна в карточке."}))),
    }
    let Some(mut data)=rows(conn,"SELECT command_id,duration_s,send_now,preserve_schedule,expires_at,accepted_at FROM sensor_boot_debug WHERE device_id=?",[device])?.pop() else {
        return Ok((200,Value::Null));
    };
    let status=if !data["accepted_at"].is_null() {"accepted"} else if number(&data,"expires_at")?<=now {"expired"} else {"pending"};
    data["send_now"]=json!(number(&data,"send_now")?!=0);
    data["preserve_schedule"]=json!(number(&data,"preserve_schedule")?!=0);
    data["status"]=json!(status);
    Ok((200,data))
}


#[cfg(test)]
mod tests {
    use super::*;

    fn example_database()->Connection {
        let conn=Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE sensor_devices(id TEXT);
            INSERT INTO sensor_devices VALUES ('one'),('two'),('empty');
            CREATE TABLE sensor_records(device_id TEXT,seq INTEGER,measured_at INTEGER,
                received_at INTEGER,time_quality TEXT,temperature REAL,humidity REAL,
                battery_mv INTEGER,error TEXT);
            INSERT INTO sensor_records VALUES('one',1,100,200,'synced',20,50.5,3000,'');
            INSERT INTO sensor_records VALUES('two',3,100,201,'synced',21,51,3001,'');
            INSERT INTO sensor_records VALUES('one',2,NULL,202,'unknown',NULL,0.00001,3002,'bad, error');").unwrap();
        conn.execute("UPDATE sensor_records SET error=? WHERE seq=2",["bad, \"error\"\nnew"]).unwrap();
        conn
    }

    #[tokio::test]
    async fn csv_matches_sensor_history_dialect_and_device_scope() {
        let header=CSV_HEADER;
        let body=export_records(example_database(),"one".into()).unwrap().unwrap();
        let bytes=axum::body::to_bytes(body,usize::MAX).await.unwrap();
        assert_eq!(std::str::from_utf8(&bytes).unwrap(),format!("{header}2,,202,unknown,,1e-05,3002,\"bad, \"\"error\"\"\nnew\"\r\n1,100,200,synced,20.0,50.5,3000,\r\n"));
        let body=export_records(example_database(),"empty".into()).unwrap().unwrap();
        let bytes=axum::body::to_bytes(body,usize::MAX).await.unwrap();
        assert_eq!(std::str::from_utf8(&bytes).unwrap(),header);
        assert!(export_records(example_database(),"missing".into()).unwrap().is_none());
    }

    #[tokio::test]
    async fn csv_stream_exports_multiple_batches_and_propagates_read_failures() {
        let conn=example_database();
        conn.execute_batch("WITH RECURSIVE seq(n) AS (VALUES(3) UNION ALL SELECT n+1 FROM seq WHERE n<1001)
            INSERT INTO sensor_records SELECT 'one',n,100,200,'synced',20,50.5,3000,'' FROM seq").unwrap();
        let body=export_records(conn,"one".into()).unwrap().unwrap();
        let bytes=axum::body::to_bytes(body,usize::MAX).await.unwrap();
        let csv=std::str::from_utf8(&bytes).unwrap();
        assert_eq!(csv.split("\r\n").filter(|line|!line.is_empty()).count(),1002);
        assert!(csv.starts_with(&format!("{CSV_HEADER}1001,")));
        assert!(csv.ends_with("1,100,200,synced,20.0,50.5,3000,\r\n"));

        let conn=example_database();
        conn.execute("DROP TABLE sensor_records",[]).unwrap();
        let body=export_records(conn,"one".into()).unwrap().unwrap();
        assert!(axum::body::to_bytes(body,usize::MAX).await.is_err());
    }

}
