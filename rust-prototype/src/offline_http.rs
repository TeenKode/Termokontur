//! Opt-in, loopback-only HTTP experiment on a disposable offline database.
use axum::{
    body::Bytes,
    extract::{Query, State},
    http::{header, HeaderMap, Method, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::any,
    Json, Router,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde_json::json;
use std::{collections::HashMap, error::Error, path::{Path, PathBuf}, sync::Arc, time::{Duration, SystemTime, UNIX_EPOCH}};

#[path = "assignments.rs"]
mod assignments;
#[path = "notify.rs"]
mod notify;
#[path = "pairing.rs"]
mod pairing;
#[path = "subscriptions.rs"]
mod subscriptions;
#[path = "calendar_write.rs"]
mod calendar_write;
#[path = "admin_max.rs"]
mod admin_max;
#[path = "admin_read.rs"]
mod admin_read;
#[path = "daily.rs"]
pub(crate) mod daily;
#[path = "dashboard.rs"]
mod dashboard;
#[path = "dashboard_history.rs"]
mod dashboard_history;
#[path = "local_time.rs"]
pub(crate) mod local_time;
#[path = "scheduled_alerts.rs"]
pub(crate) mod scheduled_alerts;
use local_time::{local_zone,local_day,day_bounds};

#[path = "auth_http.rs"]
mod auth_http;
#[path = "settings_http.rs"]
mod settings_http;
#[path = "firmware_http.rs"]
mod firmware_http;
#[path = "firmware_store.rs"]
pub(crate) mod firmware_store;
#[path = "firmware_kit.rs"]
pub(crate) mod firmware_kit;
#[path = "sensor_installer.rs"]
mod sensor_installer;
#[path = "reports_http.rs"]
pub(crate) mod reports_http;
#[path = "backups_http.rs"]
pub(crate) mod backups_http;
#[path = "static_ui.rs"]
mod static_ui;
#[path = "updates_http.rs"]
pub(crate) mod updates_http;
#[path = "tls_http.rs"]
pub(crate) mod tls_http;
#[path = "sensor_bootstrap.rs"]
mod sensor_bootstrap;
#[path = "report_exports.rs"]
mod report_exports;
#[path = "max_http.rs"]
mod max_http;
#[path = "net_ops.rs"]
pub(crate) mod net_ops;

#[derive(Clone)]
pub(crate) struct TlsRuntime {
    pub running_pair: (String, String, String),
    pub restart_tx: tokio::sync::watch::Sender<bool>,
}

#[derive(Clone, Copy)]
pub(crate) struct IsHttps(pub bool);

#[derive(Clone)]
struct Snapshot {
    path: PathBuf,
    secret: Arc<str>,
    writable: bool,
    failed_logins: Arc<std::sync::Mutex<HashMap<String, Vec<std::time::Instant>>>>,
    pub(crate) tls_runtime: Option<Arc<TlsRuntime>>,
}

fn cookie(headers: &HeaderMap) -> Option<String> {
    let mut found = None;
    for value in headers.get_all(header::COOKIE) {
        for pair in value.to_str().ok()?.split(';') {
            if let Some((name, value)) = pair.trim().split_once('=') {
                if name.trim() == "tk_session" {
                    if found.is_some() { return None; }
                    found = Some(value.trim().to_owned());
                }
            }
        }
    }
    found
}

fn error(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({"detail": detail}))).into_response()
}

type AdminGet = fn(&Connection, i64, &HashMap<String,String>) -> Result<Response,Box<dyn Error+Send+Sync>>;

enum Operation {
    Session,
    Daily,
    Dashboard,
    History,
    Admin(AdminGet),
    Rooms,
    Readings,
    Corrections(String),
    ExportRooms,
    ExportReadings,
    SensorRecords(String),
    SensorCsv(String),
    Installer,
    InstallerImage(String),
    SensorEvents(String),
    SensorFirmware,
    UploadPermit,
    Bundle(Option<(String,String)>),
    SensorMqtt,
    SensorClaims,
    SensorBoard(String),
    SensorSetup(bool),
    SensorDevices,
    SensorBootDebug(String),
    Reports,
    ReportsXlsx,
    ReportsPdf,
    BackupsList,
    BackupsDownload(String),
    UpdateStatus,
    FirmwareDebug,
    TlsStatus,
    TlsSensorCa,
}

type QueryResult = Result<Query<HashMap<String, String>>, axum::extract::rejection::QueryRejection>;

fn input_bool(value: &serde_json::Value) -> Option<bool> {
    use serde_json::Value;
    match value {
        Value::Bool(value) => Some(*value),
        Value::Number(n) if n.as_i64() == Some(0) => Some(false),
        Value::Number(n) if n.as_i64() == Some(1) => Some(true),
        Value::Number(n) if n.as_f64() == Some(0.0) => Some(false),
        Value::Number(n) if n.as_f64() == Some(1.0) => Some(true),
        Value::String(s) => match s.to_ascii_lowercase().as_str() {
            "1" | "true" | "t" | "yes" | "y" | "on" => Some(true),
            "0" | "false" | "f" | "no" | "n" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn integer(value: &str) -> Option<i64> {
    let value = value.trim();
    if let Some((whole, fraction)) = value.split_once('.') {
        if !fraction.is_empty() && fraction.bytes().all(|b| b == b'0') {
            return whole.parse().ok();
        }
        return None;
    }
    value.parse().ok()
}

fn integer_error(location: &str, name: &str, value: &str) -> serde_json::Value {
    json!({"type":"int_parsing","loc":[location,name],"msg":"Input should be a valid integer, unable to parse string as an integer","input":value})
}

fn invalid(errors: Vec<serde_json::Value>) -> Response {
    (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"detail":errors}))).into_response()
}

async fn rooms(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult, body: Bytes) -> Response {
    if state.writable && method == Method::POST {
        return admin_write(state,headers,body,AdminWrite::CreateRoom).await;
    }
    protected(state, method, headers, Some(query), Operation::Rooms).await
}

async fn readings(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult, body: Bytes) -> Response {
    if state.writable && method == Method::POST {
        return admin_write(state,headers,body,AdminWrite::ManualReading).await;
    }
    protected(state, method, headers, Some(query), Operation::Readings).await
}

async fn corrections(State(state): State<Snapshot>, method: Method, headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<String>) -> Response {
    protected(state, method, headers, None, Operation::Corrections(id)).await
}


async fn export_rooms(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult) -> Response {
    protected(state,method,headers,Some(query),Operation::ExportRooms).await
}

async fn export_readings(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult) -> Response {
    protected(state,method,headers,Some(query),Operation::ExportReadings).await
}

fn csv_response(body: String, filename: &'static str) -> Response {
    ([(header::CONTENT_TYPE,"text/csv; charset=utf-8"),(header::CONTENT_DISPOSITION,filename)],body).into_response()
}


async fn sensor_csv(
    State(state): State<Snapshot>, method: Method, headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    protected(state, method, headers, None, Operation::SensorCsv(id)).await
}

async fn sensor_records(State(state):State<Snapshot>,method:Method,headers:HeaderMap,axum::extract::Path(id):axum::extract::Path<String>,query:QueryResult)->Response {
    protected(state,method,headers,Some(query),Operation::SensorRecords(id)).await
}
async fn sensor_events(State(state):State<Snapshot>,method:Method,headers:HeaderMap,axum::extract::Path(id):axum::extract::Path<String>)->Response {
    protected(state,method,headers,None,Operation::SensorEvents(id)).await
}
async fn sensor_devices(State(state):State<Snapshot>,method:Method,headers:HeaderMap,body:Bytes)->Response {
    if state.writable && method==Method::POST {return admin_write(state,headers,body,AdminWrite::SensorCreate).await;}
    protected(state,method,headers,None,Operation::SensorDevices).await
}
async fn sensor_boot_debug(State(state):State<Snapshot>,method:Method,headers:HeaderMap,axum::extract::Path(id):axum::extract::Path<String>,query:QueryResult,body:Bytes)->Response {
    if state.writable && method==Method::PUT {
        return admin_write(state,headers,body,AdminWrite::DebugQueue(id)).await;
    }
    if state.writable && method==Method::DELETE {
        let command=match query {Ok(Query(q))=>q.get("command_id").cloned(),Err(_)=>return error(StatusCode::UNPROCESSABLE_ENTITY,"Invalid query")};
        return admin_write(state,headers,body,AdminWrite::DebugCancel(id,command)).await;
    }
    protected(state,method,headers,None,Operation::SensorBootDebug(id)).await
}
async fn sensor_firmware(State(state):State<Snapshot>,method:Method,headers:HeaderMap,request:axum::extract::Request)->Response {
    if state.writable && method==Method::POST { return firmware_http::upload(state,headers,request,false).await; }
    protected(state,method,headers,None,Operation::SensorFirmware).await
}

fn bounded_query(query:&HashMap<String,String>,name:&str,max:i64,errors:&mut Vec<serde_json::Value>)->Option<i64> {
    let raw=query.get(name)?;
    let parsed=integer(raw);
    match parsed {
        None=>errors.push(integer_error("query",name,raw)),
        Some(n) if n<1=>errors.push(json!({"type":"greater_than_equal","loc":["query",name],"msg":"Input should be greater than or equal to 1","input":raw,"ctx":{"ge":1}})),
        Some(n) if n>max=>errors.push(json!({"type":"less_than_equal","loc":["query",name],"msg":format!("Input should be less than or equal to {max}"),"input":raw,"ctx":{"le":max}})),
        _=>{},
    }
    parsed
}

async fn get_session(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult) -> Response {
    protected(state, method, headers, Some(query), Operation::Session).await
}

async fn get_daily(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult) -> Response {
    protected(state, method, headers, Some(query), Operation::Daily).await
}

async fn get_dashboard(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult) -> Response {
    protected(state, method, headers, Some(query), Operation::Dashboard).await
}

async fn get_dashboard_history(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult) -> Response {
    protected(state, method, headers, Some(query), Operation::History).await
}

async fn get_audit(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult) -> Response {
    protected(state, method, headers, Some(query), Operation::Admin(admin_read::audit)).await
}

async fn get_building_accounts(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult) -> Response {
    protected(state, method, headers, Some(query), Operation::Admin(admin_read::accounts)).await
}

async fn get_reports_subscriptions(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult, body: Bytes) -> Response {
    if state.writable && method == Method::POST {
        return admin_write(state,headers,body,AdminWrite::SubscriptionCreate).await;
    }
    protected(state, method, headers, Some(query), Operation::Admin(admin_read::subscriptions)).await
}

async fn get_school_calendar(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult, body: Bytes) -> Response {
    if state.writable && method == Method::PUT {
        return admin_write(state,headers,body,AdminWrite::Calendar).await;
    }
    protected(state, method, headers, Some(query), Operation::Admin(admin_read::calendar)).await
}

async fn get_max_users(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult) -> Response {
    protected(state, method, headers, Some(query), Operation::Admin(admin_max::users)).await
}

async fn get_max_pairing_codes(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult, body: Bytes) -> Response {
    if state.writable && method == Method::POST {
        return admin_write(state,headers,body,AdminWrite::PairingBulk(false)).await;
    }
    protected(state, method, headers, Some(query), Operation::Admin(admin_max::codes)).await
}

async fn get_notifications_recipients(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult) -> Response {
    protected(state, method, headers, Some(query), Operation::Admin(admin_max::recipients)).await
}

async fn get_notifications_history(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult) -> Response {
    protected(state, method, headers, Some(query), Operation::Admin(admin_max::history)).await
}

async fn subscription(State(state): State<Snapshot>, method: Method, headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<String>, body: Bytes) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND,"Not Found"); }
    if method == Method::PATCH { return admin_write(state,headers,body,AdminWrite::SubscriptionPatch(id)).await; }
    if method == Method::DELETE { return admin_write(state,headers,body,AdminWrite::SubscriptionDelete(id)).await; }
    (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"PATCH, DELETE")],Json(json!({"detail":"Method Not Allowed"}))).into_response()
}

async fn pairing_csv(State(state): State<Snapshot>, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND,"Not Found"); }
    if method == Method::POST { return admin_write(state,headers,body,AdminWrite::PairingBulk(true)).await; }
    (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"POST")],Json(json!({"detail":"Method Not Allowed"}))).into_response()
}

async fn room_pairing(State(state): State<Snapshot>, method: Method, headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<String>, body: Bytes) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND,"Not Found"); }
    if method == Method::POST { return admin_write(state,headers,body,AdminWrite::PairingIssue(id)).await; }
    if method == Method::DELETE { return admin_write(state,headers,body,AdminWrite::PairingRevoke(id)).await; }
    (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"POST, DELETE")],Json(json!({"detail":"Method Not Allowed"}))).into_response()
}

async fn unbind(State(state): State<Snapshot>, method: Method, headers: HeaderMap, axum::extract::Path((id,user)): axum::extract::Path<(String,String)>, body: Bytes) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND,"Not Found"); }
    if method == Method::DELETE { return admin_write(state,headers,body,AdminWrite::Unbind(id,user)).await; }
    (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"DELETE")],Json(json!({"detail":"Method Not Allowed"}))).into_response()
}

async fn assign_rooms(State(state): State<Snapshot>, method: Method, headers: HeaderMap, axum::extract::Path(user): axum::extract::Path<String>, body: Bytes) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND,"Not Found"); }
    if method == Method::PUT { return admin_write(state,headers,body,AdminWrite::Assign(user)).await; }
    (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"PUT")],Json(json!({"detail":"Method Not Allowed"}))).into_response()
}

async fn send_notification(State(state): State<Snapshot>, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND,"Not Found"); }
    if method == Method::POST { return admin_write(state,headers,body,AdminWrite::Notify).await; }
    (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"POST")],Json(json!({"detail":"Method Not Allowed"}))).into_response()
}

async fn protected(state: Snapshot, method: Method, headers: HeaderMap, query: Option<QueryResult>, operation: Operation) -> Response {
    if method != Method::GET {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    let cookie = cookie(&headers).unwrap_or_default();
    let result = tokio::task::spawn_blocking(move || -> Result<Response, Box<dyn Error + Send + Sync>> {
        let conn = Connection::open_with_flags(&state.path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::from_secs(15))?;
        conn.pragma_update(None, "query_only", true)?;
        conn.execute_batch("BEGIN")?;
        let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
        let mut session = super::auth::session(&conn, &state.secret, &cookie, now)?;
        let authenticated = session["authenticated"] == true;
        if matches!(operation, Operation::Session) {
            if authenticated { session["timezone"] = json!(local_zone(&conn)?); }
            return Ok(Json(session).into_response());
        }
        let scoped = matches!(operation, Operation::Dashboard | Operation::History | Operation::Daily | Operation::Reports | Operation::ReportsXlsx | Operation::ReportsPdf);
        let building = session.get("building");
        if !authenticated || building.is_some() && (!scoped || building.and_then(|v| v.as_str()).is_none_or(str::is_empty)) {
            return Ok(error(StatusCode::UNAUTHORIZED, if scoped {"Войдите в панель"} else {"Войдите как администратор"}));
        }
        let scope = building.and_then(|v|v.as_str()).unwrap_or("");
        let query = match query {
            Some(Ok(Query(q))) => q,
            Some(Err(_)) => return Ok(error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid query")),
            None => HashMap::new(),
        };
        match operation {
            Operation::Session => unreachable!(),
            Operation::Admin(read) => read(&conn,now,&query),
            Operation::Dashboard => dashboard::dashboard(&conn,now,scope),
            Operation::History => dashboard_history::history(&conn,now,scope,&query),
            Operation::Daily => Ok(Json(daily::summary(&conn,now,scope)?).into_response()),
            Operation::Rooms => {
                let include = match query.get("include_inactive") {
                    None => false,
                    Some(value) => match value.to_ascii_lowercase().as_str() {
                        "1" | "true" | "t" | "on" | "yes" | "y" => true,
                        "0" | "false" | "f" | "off" | "no" | "n" => false,
                        _ => return Ok(invalid(vec![json!({"type":"bool_parsing","loc":["query","include_inactive"],"msg":"Input should be a valid boolean, unable to interpret input","input":value})])),
                    },
                };
                let rows = super::list_rooms_on(&conn, include).map_err(|_| "Unable to read catalog")?;
                Ok(Json(json!(rows)).into_response())
            }
            Operation::Readings => {
                let mut errors = Vec::new();
                let room = query.get("room_id").and_then(|v| {
                    let result = integer(v);
                    if result.is_none() { errors.push(integer_error("query","room_id",v)); }
                    result
                });
                let limit = match query.get("limit") {
                    None => 200,
                    Some(v) => match integer(v) {
                        Some(n) if n < 1 => {
                            errors.push(json!({"type":"greater_than_equal","loc":["query","limit"],"msg":"Input should be greater than or equal to 1","input":v,"ctx":{"ge":1}}));
                            n
                        }
                        Some(n) if n > 1000 => {
                            errors.push(json!({"type":"less_than_equal","loc":["query","limit"],"msg":"Input should be less than or equal to 1000","input":v,"ctx":{"le":1000}}));
                            n
                        }
                        Some(n) => n,
                        None => { errors.push(integer_error("query","limit",v)); 200 }
                    }
                };
                if !errors.is_empty() { return Ok(invalid(errors)); }
                let rows = super::list_readings_on(&conn, room, limit).map_err(|_| "Unable to read history")?;
                Ok(Json(json!(rows)).into_response())
            }

            Operation::ExportRooms => {
                let include = match query.get("include_inactive") {
                    None => true,
                    Some(value) => match value.to_ascii_lowercase().as_str() {
                        "1"|"true"|"t"|"on"|"yes"|"y" => true,
                        "0"|"false"|"f"|"off"|"no"|"n" => false,
                        _ => return Ok(invalid(vec![json!({"type":"bool_parsing","loc":["query","include_inactive"],"msg":"Input should be a valid boolean, unable to interpret input","input":value})])),
                    },
                };
                let rows = super::list_rooms_on(&conn,include).map_err(|_| "Unable to export rooms")?;
                Ok(csv_response(super::csv_export::rooms(&rows),"attachment; filename=\"termokontur-rooms.csv\""))
            }
            Operation::ExportReadings => {
                let room = match query.get("room_id") {
                    None => None,
                    Some(v) => match integer(v) {
                        Some(id) => Some(id),
                        None => return Ok(invalid(vec![integer_error("query","room_id",v)])),
                    }
                };
                let rows = super::list_readings_on(&conn,room,50000).map_err(|_| "Unable to export readings")?;
                Ok(csv_response(super::csv_export::readings(&rows),"attachment; filename=\"termokontur.csv\""))
            }

            Operation::SensorRecords(device)=>{
                let mut errors=Vec::new();
                let limit=bounded_query(&query,"limit",5000,&mut errors).unwrap_or(500);
                let before=bounded_query(&query,"before_seq",9007199254740991,&mut errors);
                if !errors.is_empty() {return Ok(invalid(errors));}
                match super::sensor_read::records(&conn,&device,limit,before).map_err(|_|"Unable to read sensor records")? {
                    Some(rows)=>Ok(Json(json!(rows)).into_response()),
                    None=>Ok(error(StatusCode::NOT_FOUND,"Датчик не найден")),
                }
            }
            Operation::Installer => sensor_installer::latest(&conn),
            Operation::InstallerImage(id) => sensor_installer::image(&conn, &id),
            Operation::SensorCsv(device) => {
                let filename: String = device.chars().map(|ch| match ch {
                    'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' => ch,
                    _ => '_',
                }).collect();
                let Some(body) = super::sensor_read::export_records(conn, device)
                    .map_err(|_| "Unable to export sensor history")? else {
                    return Ok(error(StatusCode::NOT_FOUND, "Датчик не найден"));
                };
                let disposition = format!("attachment; filename=\"{filename}.csv\"");
                Ok(([
                    (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
                    (header::CONTENT_DISPOSITION, disposition.as_str()),
                ], body).into_response())
            }
            Operation::SensorEvents(device)=>{
                match super::sensor_read::events(&conn,&device).map_err(|_|"Unable to read sensor events")? {
                    Some(rows)=>Ok(Json(json!(rows)).into_response()),
                    None=>Ok(error(StatusCode::NOT_FOUND,"Датчик не найден")),
                }
            }
            Operation::SensorDevices=>{
                let rows=super::sensor_read::devices(&conn,now).map_err(|_|"Unable to read sensor catalog")?;
                Ok(Json(json!(rows)).into_response())
            }
            Operation::SensorBootDebug(device)=>{
                let (status,body)=super::sensor_read::boot_debug(&conn,&device,now).map_err(|_|"Unable to read boot debug")?;
                Ok((StatusCode::from_u16(status)?,Json(body)).into_response())
            }
            Operation::SensorClaims=>{
                let rows=super::sensor_identity::claims(&conn).map_err(|_|"Unable to read sensor claims")?;
                Ok(Json(json!(rows)).into_response())
            }
            Operation::SensorSetup(usb)=>{
                let data=super::sensor_setup::read(&conn,usb).map_err(|_|"Unable to read sensor setup")?;
                Ok(([(header::CACHE_CONTROL,"no-store")],Json(data)).into_response())
            }
            Operation::SensorBoard(hardware)=>{
                let (status,body)=super::sensor_identity::check_board(&conn,&hardware).map_err(|_|"Unable to check board")?;
                Ok((StatusCode::from_u16(status)?,Json(body)).into_response())
            }
            Operation::SensorMqtt=>{
                let data=super::sensor_mqtt::public(&conn).map_err(|_|"Unable to read MQTT settings")?;
                Ok(Json(data).into_response())
            }
            Operation::UploadPermit => Ok(StatusCode::NO_CONTENT.into_response()),
            Operation::Bundle(selection) => firmware_store::bundled(&conn,selection.as_ref().map(|(v,t)|(v.as_str(),t.as_str()))),
            Operation::SensorFirmware=>{
                let rows=super::sensor_read::firmware(&conn).map_err(|_|"Unable to read firmware metadata")?;
                Ok(Json(json!(rows)).into_response())
            }
            Operation::Corrections(id) => {
                let Some(id) = integer(&id) else {
                    return Ok(invalid(vec![integer_error("path","reading_id",&id)]));
                };
                match super::reading_corrections_on(&conn, id).map_err(|_| "Unable to read corrections")? {
                    Some(rows) => Ok(Json(json!(rows)).into_response()),
                    None => Ok(error(StatusCode::NOT_FOUND, "Измерение не найдено")),
                }
            }
            Operation::Reports => reports_http::get(&conn, scope, now, &query),
            Operation::ReportsXlsx => report_exports::export_xlsx(&conn, scope, now, &query),
            Operation::ReportsPdf => report_exports::export_pdf(&conn, scope, now, &query),
            Operation::BackupsList => {
                let path_str: String = conn.query_row("PRAGMA database_list", [], |r| r.get(2))?;
                backups_http::list(Path::new(&path_str))
            }
            Operation::BackupsDownload(name) => {
                let path_str: String = conn.query_row("PRAGMA database_list", [], |r| r.get(2))?;
                backups_http::download(Path::new(&path_str), &name)
            }
            Operation::UpdateStatus => {
                let path_str: String = conn.query_row("PRAGMA database_list", [], |r| r.get(2))?;
                updates_http::status(Path::new(&path_str))
            }
            Operation::TlsStatus => {
                let path_str: String = conn.query_row("PRAGMA database_list", [], |r| r.get(2))?;
                tls_http::status(&conn, Path::new(&path_str), state.tls_runtime.as_deref())
            }
            Operation::TlsSensorCa => tls_http::sensor_ca_get(&conn, state.tls_runtime.as_deref()),
            Operation::FirmwareDebug => Ok(static_ui::firmware_debug_html()),
        }
    }).await;
    match result {
        Ok(Ok(response)) => response,
        _ => error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}


fn manual_payload(body: &[u8]) -> Result<serde_json::Value, Vec<serde_json::Value>> {
    use serde_json::Value;
    let input: Value = serde_json::from_slice(body).map_err(|_| vec![json!({
        "type":"json_invalid","loc":["body"],"msg":"Invalid JSON","input":null
    })])?;
    let mut errors = Vec::new();
    let room = match input.get("room_id") {
        None => { errors.push(json!({"type":"missing","loc":["body","room_id"],"msg":"Field required","input":input})); None },
        Some(v) => {
            let parsed = v.as_i64().or_else(|| v.as_str().and_then(integer))
                .or_else(|| v.as_bool().map(i64::from))
                .or_else(|| v.as_f64().filter(|n| n.fract()==0.0 && *n >= i64::MIN as f64 && *n < i64::MAX as f64).map(|n| n as i64));
            match parsed {
                Some(n) if n <= 0 => errors.push(json!({"type":"greater_than","loc":["body","room_id"],"msg":"Input should be greater than 0","input":v,"ctx":{"gt":0}})),
                None if v.is_string() => errors.push(integer_error("body","room_id",v.as_str().unwrap_or_default())),
                None => errors.push(json!({"type":"int_type","loc":["body","room_id"],"msg":"Input should be a valid integer","input":v})),
                _ => {},
            }
            parsed
        }
    };
    let temperature = match input.get("value") {
        None => { errors.push(json!({"type":"missing","loc":["body","value"],"msg":"Field required","input":input})); None },
        Some(v) => {
            let parsed = v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                .or_else(|| v.as_bool().map(|b| if b {1.0} else {0.0}));
            match parsed {
                Some(n) if !n.is_finite() => errors.push(json!({"type":"finite_number","loc":["body","value"],"msg":"Input should be a finite number","input":v})),
                Some(n) if n < -40.0 => errors.push(json!({"type":"greater_than_equal","loc":["body","value"],"msg":"Input should be greater than or equal to -40","input":v,"ctx":{"ge":-40.0}})),
                Some(n) if n > 60.0 => errors.push(json!({"type":"less_than_equal","loc":["body","value"],"msg":"Input should be less than or equal to 60","input":v,"ctx":{"le":60.0}})),
                None if v.is_string() => errors.push(json!({"type":"float_parsing","loc":["body","value"],"msg":"Input should be a valid number, unable to parse string as a number","input":v})),
                None => errors.push(json!({"type":"float_type","loc":["body","value"],"msg":"Input should be a valid number","input":v})),
                _ => {},
            }
            parsed
        }
    };
    if !errors.is_empty() { return Err(errors); }
    Ok(json!({"room_id":room,"value":temperature,"source":"manual","reporter":"Администратор"}))
}


fn room_create_payload(body: &[u8]) -> Result<serde_json::Value, Vec<serde_json::Value>> {
    use serde_json::Value;
    let input: Value = serde_json::from_slice(body).map_err(|_| vec![json!({
        "type":"json_invalid","loc":["body"],"msg":"Invalid JSON","input":null
    })])?;
    let mut errors = Vec::new();
    let mut result = serde_json::Map::new();
    for (name, default, min, max) in [
        ("building",None,1,100), ("floor",Some(""),0,30),
        ("name",None,1,100), ("kind",Some("Кабинет"),1,80),
    ] {
        match input.get(name) {
            None => match default {
                Some(v) => { result.insert(name.into(),json!(v)); },
                None => errors.push(json!({"type":"missing","loc":["body",name],"msg":"Field required","input":input})),
            },
            Some(v) => match v.as_str() {
                Some(s) if s.chars().count() < min => errors.push(json!({"type":"string_too_short","loc":["body",name],"msg":format!("String should have at least {min} character{}",if min==1 {""} else {"s"}),"input":v,"ctx":{"min_length":min}})),
                Some(s) if s.chars().count() > max => errors.push(json!({"type":"string_too_long","loc":["body",name],"msg":format!("String should have at most {max} characters"),"input":v,"ctx":{"max_length":max}})),
                Some(s) => { result.insert(name.into(),json!(s)); },
                None => errors.push(json!({"type":"string_type","loc":["body",name],"msg":"Input should be a valid string","input":v})),
            },
        }
    }
    for (name, default) in [("min_temp",18.0),("max_temp",24.0)] {
        match input.get(name) {
            None => { result.insert(name.into(),json!(default)); },
            Some(v) => {
                let number = v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                    .or_else(|| v.as_bool().map(|b| if b {1.0} else {0.0}));
                match number {
                    Some(n) if !n.is_finite() => errors.push(json!({"type":"finite_number","loc":["body",name],"msg":"Input should be a finite number","input":v})),
                    Some(n) if n < -40.0 => errors.push(json!({"type":"greater_than_equal","loc":["body",name],"msg":"Input should be greater than or equal to -40","input":v,"ctx":{"ge":-40.0}})),
                    Some(n) if n > 60.0 => errors.push(json!({"type":"less_than_equal","loc":["body",name],"msg":"Input should be less than or equal to 60","input":v,"ctx":{"le":60.0}})),
                    Some(n) => { result.insert(name.into(),json!(n)); },
                    None if v.is_string() => errors.push(json!({"type":"float_parsing","loc":["body",name],"msg":"Input should be a valid number, unable to parse string as a number","input":v})),
                    None => errors.push(json!({"type":"float_type","loc":["body",name],"msg":"Input should be a valid number","input":v})),
                }
            }
        }
    }
    if !errors.is_empty() { return Err(errors); }
    Ok(Value::Object(result))
}


fn room_object(body: &[u8]) -> Result<serde_json::Map<String,serde_json::Value>, Vec<serde_json::Value>> {
    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(serde_json::Value::Object(obj)) => Ok(obj),
        Ok(v) => Err(vec![json!({"type":"model_attributes_type","loc":["body"],"msg":"Input should be a valid dictionary or object to extract fields from","input":v})]),
        Err(_) => Err(vec![json!({"type":"json_invalid","loc":["body"],"msg":"Invalid JSON","input":null})]),
    }
}

fn patch_payload(body: &[u8]) -> Result<serde_json::Value, Vec<serde_json::Value>> {
    use serde_json::Value;
    let original = room_object(body)?;
    let mut checked = original.clone();
    checked.retain(|_,v| !v.is_null());
    checked.entry("building").or_insert(json!("placeholder"));
    checked.entry("name").or_insert(json!("placeholder"));
    let encoded = serde_json::to_vec(&checked).expect("JSON map serialization");
    let normalized = room_create_payload(&encoded)?;
    let mut patch = serde_json::Map::new();
    for name in ["building","floor","name","kind","min_temp","max_temp"] {
        if let Some(v) = original.get(name) {
            patch.insert(name.into(),if v.is_null() {Value::Null} else {normalized[name].clone()});
        }
    }
    if let Some(v) = original.get("active") {
        let flag = v.as_bool().or_else(|| match v.as_i64() {
            Some(0) => Some(false), Some(1) => Some(true), _ => None,
        }).or_else(|| v.as_str().and_then(|s| match s.to_ascii_lowercase().as_str() {
            "1"|"true"|"t"|"on"|"yes"|"y" => Some(true),
            "0"|"false"|"f"|"off"|"no"|"n" => Some(false),
            _ => None,
        }));
        if v.is_null() { patch.insert("active".into(),Value::Null); }
        else if let Some(b) = flag { patch.insert("active".into(),json!(b)); }
        else { return Err(vec![json!({"type":"bool_parsing","loc":["body","active"],"msg":"Input should be a valid boolean, unable to interpret input","input":v})]); }
    }
    Ok(Value::Object(patch))
}

fn bulk_payload(body: &[u8]) -> Result<serde_json::Value, Vec<serde_json::Value>> {
    let mut original = room_object(body)?;
    let names = original.get("names").cloned();
    original.insert("name".into(),json!("placeholder"));
    let encoded = serde_json::to_vec(&original).expect("JSON map serialization");
    let mut checked = room_create_payload(&encoded)?;
    let Some(names) = names else {
        return Err(vec![json!({"type":"missing","loc":["body","names"],"msg":"Field required","input":original})]);
    };
    let Some(array) = names.as_array() else {
        return Err(vec![json!({"type":"list_type","loc":["body","names"],"msg":"Input should be a valid list","input":names})]);
    };
    let mut errors = Vec::new();
    if array.is_empty() {
        errors.push(json!({"type":"too_short","loc":["body","names"],"msg":"List should have at least 1 item after validation, not 0","input":names,"ctx":{"field_type":"List","min_length":1,"actual_length":0}}));
    }
    if array.len()>250 {
        errors.push(json!({"type":"too_long","loc":["body","names"],"msg":format!("List should have at most 250 items after validation, not {}",array.len()),"input":names,"ctx":{"field_type":"List","max_length":250,"actual_length":array.len()}}));
    }
    for (i,v) in array.iter().enumerate() {
        if !v.is_string() { errors.push(json!({"type":"string_type","loc":["body","names",i],"msg":"Input should be a valid string","input":v})); }
    }
    if !errors.is_empty() { return Err(errors); }
    checked["names"] = names;
    Ok(checked)
}

enum AdminWrite {
    Upload(bool),
    SubscriptionCreate,
    SubscriptionPatch(String),
    SubscriptionDelete(String),
    PairingBulk(bool),
    PairingIssue(String),
    PairingRevoke(String),
    Unbind(String,String),
    Assign(String),
    Notify,
    ManualReading,
    CreateRoom,
    PatchRoom(String),
    BulkRooms,
    SensorConfig(String),
    SensorPatch(String),
    DebugQueue(String),
    DebugCancel(String,Option<String>),
    SensorCreate,
    SensorRekey(String),
    SensorOta(String,HashMap<String,String>),
    SensorMqttConfig,
    ClaimApprove(String),
    ClaimReject(String),
    FactoryPrepare,
    SensorOnboard,
    SensorSetup,
    Calendar,
    ChangePassword(bool),
    SaveBuildingAccount(String),
    DeleteBuildingAccount(String),
    PutSettings,
    PatchSettings,
    RotateIngestKey,
    BackupCreate,
    BackupDelete(String),
    BackupImport,
    BackupRestore,
    MaintenancePrune,
    UpdateRequest,
    TlsCertUpload(Option<Vec<u8>>, Option<Vec<u8>>, String),
    TlsCertDelete,
    TlsApply,
    TlsSensorCaUpload(Vec<Vec<u8>>),
    TlsSensorCaDelete,
}

impl AdminWrite {
    fn route(&self) -> &'static str {
        match self {
            Self::Upload(true) => "/api/sensors/installer",
            Self::Upload(false) => "/api/sensors/firmware",
            Self::SubscriptionCreate => "/api/reports/subscriptions",
            Self::SubscriptionPatch(_) | Self::SubscriptionDelete(_) => "/api/reports/subscriptions/{subscription_id}",
            Self::PairingBulk(false) => "/api/max/pairing-codes",
            Self::PairingBulk(true) => "/api/max/pairing-codes.csv",
            Self::PairingIssue(_) | Self::PairingRevoke(_) => "/api/rooms/{room_id}/pairing",
            Self::Unbind(_,_) => "/api/rooms/{room_id}/max-bindings/{user_id}",
            Self::Assign(_) => "/api/max/users/{user_id}/rooms",
            Self::Notify => "/api/notifications/send",
            Self::ManualReading => "/api/readings",
            Self::CreateRoom => "/api/rooms",
            Self::PatchRoom(_) => "/api/rooms/{room_id}",
            Self::BulkRooms => "/api/rooms/bulk",
            Self::SensorConfig(_) => "/api/sensors/devices/{device}/config",
            Self::SensorPatch(_) => "/api/sensors/devices/{device}",
            Self::DebugQueue(_) | Self::DebugCancel(_,_) => "/api/sensors/devices/{device}/boot-debug",
            Self::SensorCreate => "/api/sensors/devices",
            Self::SensorRekey(_) => "/api/sensors/devices/{device}/rekey",
            Self::SensorOta(_,_) => "/api/sensors/devices/{device}/ota",
            Self::SensorMqttConfig => "/api/sensors/mqtt",
            Self::ClaimApprove(_) => "/api/sensors/claims/{fp}/approve",
            Self::ClaimReject(_) => "/api/sensors/claims/{fp}/reject",
            Self::FactoryPrepare => "/api/sensors/usb/prepare",
            Self::SensorOnboard => "/api/sensors/onboard",
            Self::SensorSetup => "/api/sensors/defaults",
            Self::Calendar => "/api/school-calendar",
            Self::ChangePassword(_) => "/api/settings/password",
            Self::SaveBuildingAccount(_) | Self::DeleteBuildingAccount(_) => "/api/building-accounts/{username}",
            Self::PutSettings | Self::PatchSettings => "/api/settings",
            Self::RotateIngestKey => "/api/settings/ingest-key",
            Self::BackupCreate => "/api/backups",
            Self::BackupDelete(_) => "/api/backups/{name}",
            Self::BackupImport => "/api/backups/import",
            Self::BackupRestore => "/api/backups/restore",
            Self::MaintenancePrune => "/api/maintenance/prune",
            Self::UpdateRequest => "/api/update/request",
            Self::TlsCertUpload(_, _, _) | Self::TlsCertDelete => "/api/tls/certificate",
            Self::TlsApply => "/api/tls/apply",
            Self::TlsSensorCaUpload(_) | Self::TlsSensorCaDelete => "/api/tls/sensor-ca",
        }
    }

    fn method(&self) -> &'static str {
        match self {
            Self::SubscriptionDelete(_) | Self::PairingRevoke(_) | Self::Unbind(_,_) | Self::DeleteBuildingAccount(_) | Self::BackupDelete(_) | Self::TlsCertDelete | Self::TlsSensorCaDelete => "DELETE",
            Self::Assign(_) | Self::SaveBuildingAccount(_) => "PUT",
            Self::SubscriptionPatch(_) | Self::PatchRoom(_) | Self::SensorPatch(_) | Self::PatchSettings => "PATCH",
            Self::SensorConfig(_) | Self::DebugQueue(_) | Self::SensorOta(_,_) | Self::SensorMqttConfig | Self::SensorSetup | Self::Calendar | Self::PutSettings => "PUT",
            Self::DebugCancel(_,_) => "DELETE",
            _ => "POST"
        }
    }

    fn target(&self) -> String {
        match self {
            Self::SubscriptionPatch(id) | Self::SubscriptionDelete(id) => format!("subscription_id={id}").chars().take(200).collect(),
            Self::Assign(user) => format!("user_id={user}").chars().take(200).collect(),
            Self::Unbind(id,user) => format!("room_id={id}, user_id={user}").chars().take(200).collect(),
            Self::PairingIssue(id) | Self::PairingRevoke(id) | Self::PatchRoom(id)=>format!("room_id={id}").chars().take(200).collect(), Self::SensorConfig(id)|Self::SensorPatch(id)|Self::DebugQueue(id)|Self::DebugCancel(id,_)|Self::SensorRekey(id)|Self::SensorOta(id,_)=>format!("device={id}").chars().take(200).collect(),
            Self::SaveBuildingAccount(username) | Self::DeleteBuildingAccount(username) => format!("username={username}").chars().take(200).collect(),
            Self::BackupDelete(name) => format!("name={name}").chars().take(200).collect(),
            _=>String::new()
        }
    }

    fn response(&self, conn: &Connection, body: &[u8], now: i64, tls_runtime: Option<&TlsRuntime>) -> Result<Response, Box<dyn Error>> {
        let input = match self {
            Self::Upload(_) => Ok(json!(null)),
            Self::SubscriptionCreate | Self::SubscriptionPatch(_) | Self::PairingBulk(_) | Self::Assign(_) | Self::Notify => room_object(body).map(serde_json::Value::Object),
            Self::SubscriptionDelete(_) | Self::PairingIssue(_) | Self::PairingRevoke(_) | Self::Unbind(_,_) => Ok(json!({})),
            Self::ManualReading => manual_payload(body),
            Self::CreateRoom => room_create_payload(body),
            Self::PatchRoom(_) => patch_payload(body),
            Self::BulkRooms => bulk_payload(body),
            Self::SensorConfig(_) | Self::SensorPatch(_) | Self::DebugQueue(_) | Self::SensorCreate | Self::SensorMqttConfig | Self::ClaimApprove(_) | Self::FactoryPrepare | Self::Calendar | Self::SensorSetup | Self::SensorOnboard | Self::ChangePassword(_) | Self::SaveBuildingAccount(_) | Self::PutSettings | Self::PatchSettings => room_object(body).map(serde_json::Value::Object),
            Self::DebugCancel(_,_) | Self::SensorRekey(_) | Self::SensorOta(_,_) | Self::ClaimReject(_) | Self::DeleteBuildingAccount(_) | Self::RotateIngestKey | Self::BackupCreate | Self::BackupDelete(_) | Self::BackupImport | Self::UpdateRequest | Self::TlsCertUpload(_, _, _) | Self::TlsCertDelete | Self::TlsApply | Self::TlsSensorCaUpload(_) | Self::TlsSensorCaDelete => Ok(json!({})),
            Self::BackupRestore | Self::MaintenancePrune => room_object(body).map(serde_json::Value::Object),
        };
        let input = match input {
            Ok(value) => value,
            Err(errors) => return Ok(invalid(errors)),
        };
        match self {
            Self::Upload(installer) => firmware_store::upload(conn,body,*installer),
            Self::SubscriptionCreate => subscriptions::create(conn,&input),
            Self::SubscriptionPatch(id) => subscriptions::change(conn,id,Some(&input)),
            Self::SubscriptionDelete(id) => subscriptions::change(conn,id,None),
            Self::Assign(user) => assignments::assign(conn,user,&input),
            Self::Notify => notify::send(conn,&input,now),
            Self::PairingBulk(csv) => pairing::bulk(conn,&input,*csv),
            Self::PairingIssue(id) => pairing::room(conn,id,None,true),
            Self::PairingRevoke(id) => pairing::room(conn,id,None,false),
            Self::Unbind(id,user) => pairing::room(conn,id,Some(user),false),
            Self::ManualReading => {
                let result = super::offline_write::add_reading_on(conn,&input)?;
                match result.get("error").and_then(serde_json::Value::as_str) {
                    Some(detail) => Ok(error(StatusCode::UNPROCESSABLE_ENTITY,detail)),
                    None => Ok((StatusCode::CREATED,Json(result["reading"].clone())).into_response()),
                }
            }
            Self::CreateRoom => {
                // Python trims strings, then checks empty names before min/max.
                for name in ["building","name","kind"] {
                    if input[name].as_str().is_none_or(|s| s.trim().is_empty()) {
                        return Ok(error(StatusCode::UNPROCESSABLE_ENTITY,"Заполните название, корпус и тип помещения"));
                    }
                }
                if input["min_temp"].as_f64() >= input["max_temp"].as_f64() {
                    return Ok(error(StatusCode::UNPROCESSABLE_ENTITY,"Минимум должен быть ниже максимума"));
                }
                let result = super::offline_room_write::create_on(conn,&input)?;
                match result.get("error").and_then(serde_json::Value::as_str) {
                    Some("Кабинет с таким названием уже есть в этом корпусе") =>
                        Ok(error(StatusCode::CONFLICT,"Кабинет с таким названием уже есть в этом корпусе")),
                    Some(detail) => Ok(error(StatusCode::UNPROCESSABLE_ENTITY,detail)),
                    None => Ok((StatusCode::CREATED,Json(result)).into_response()),
                }
            }
            Self::PatchRoom(raw_id) => {
                let Some(id) = integer(raw_id) else { return Ok(invalid(vec![integer_error("path","room_id",raw_id)])); };
                let exists: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM rooms WHERE id=?)",[id],|r|r.get(0))?;
                if !exists { return Ok(error(StatusCode::NOT_FOUND,"Кабинет не найден")); }
                if input.as_object().is_some_and(|m|m.values().any(serde_json::Value::is_null)) {
                    return Ok(error(StatusCode::UNPROCESSABLE_ENTITY,"Заполните обязательные поля"));
                }
                let result = super::offline_room_write::patch_on(conn,&json!({"room_id":id,"patch":input}))?;
                match result.get("error").and_then(serde_json::Value::as_str) {
                    Some("Кабинет с таким названием уже существует") => Ok(error(StatusCode::CONFLICT,"Кабинет с таким названием уже существует")),
                    Some(detail) => Ok(error(StatusCode::UNPROCESSABLE_ENTITY,detail)),
                    None => Ok(Json(result).into_response()),
                }
            }
            Self::SensorConfig(id) | Self::SensorPatch(id) => {
                let obj=input.as_object().ok_or("invalid sensor input")?;
                let (status,body)=if matches!(self,Self::SensorConfig(_)) {super::sensor_write::configure(conn,id,obj)?} else {super::sensor_write::patch(conn,id,obj)?};
                Ok((StatusCode::from_u16(status)?,Json(body)).into_response())
            }
            Self::DebugQueue(id) | Self::DebugCancel(id,_) => {
                let (status,body)=match self {
                    Self::DebugQueue(_)=>super::sensor_write::debug_queue(conn,id,input.as_object().ok_or("invalid debug input")?)?,
                    Self::DebugCancel(_,command)=>super::sensor_write::debug_cancel(conn,id,command.as_deref())?,
                    _=>unreachable!(),
                };
                Ok((StatusCode::from_u16(status)?,Json(body)).into_response())
            }
            Self::SensorCreate | Self::SensorRekey(_) => {
                let (status,body)=match self {
                    Self::SensorCreate=>super::sensor_write::create(conn,input.as_object().ok_or("invalid create input")?)?,
                    Self::SensorRekey(id)=>super::sensor_write::rekey(conn,id)?,
                    _=>unreachable!(),
                };
                Ok((StatusCode::from_u16(status)?,Json(body)).into_response())
            }
            Self::SensorOta(id,query) => {
                let mut errors=Vec::new();
                let firmware_id=bounded_query(query,"firmware_id",i64::MAX,&mut errors);
                let bundled=query.get("bundled_version").map(String::as_str);
                if let Some(v)=bundled {
                    if v.chars().count()>11 {errors.push(json!({"type":"string_too_long","loc":["query","bundled_version"],"msg":"String should have at most 11 characters","input":v,"ctx":{"max_length":11}}));}
                }
                if !errors.is_empty(){return Ok(invalid(errors));}
                let (status,body)=super::sensor_write::ota_target(conn,id,firmware_id,bundled)?;
                Ok((StatusCode::from_u16(status)?,Json(body)).into_response())
            }
            Self::ClaimApprove(fp) | Self::ClaimReject(fp) => {
                let (status,body)=if matches!(self,Self::ClaimApprove(_)){super::sensor_identity::approve_claim(conn,fp,input.as_object().ok_or("invalid claim")?)?}else{super::sensor_identity::reject(conn,fp)?};
                Ok((StatusCode::from_u16(status)?,Json(body)).into_response())
            }
            Self::Calendar => calendar_write::save(conn,&input,now).map_err(|err|err as Box<dyn Error>),
            Self::ChangePassword(is_https) => auth_http::change_password(conn,&input,*is_https).map_err(|err|err as Box<dyn Error>),
            Self::SaveBuildingAccount(username) => auth_http::save_building_account(conn,username,&input).map_err(|err|err as Box<dyn Error>),
            Self::DeleteBuildingAccount(username) => auth_http::delete_building_account(conn,username).map_err(|err|err as Box<dyn Error>),
            Self::PutSettings => settings_http::put(conn,&input).map_err(|err|err as Box<dyn Error>),
            Self::PatchSettings => settings_http::patch(conn,&input).map_err(|err|err as Box<dyn Error>),
            Self::RotateIngestKey => settings_http::rotate_ingest_key(conn).map_err(|err|err as Box<dyn Error>),
            Self::SensorSetup => {
                let (status,body)=super::sensor_setup::save(conn,input.as_object().ok_or("invalid setup input")?)?;
                let mut response=(StatusCode::from_u16(status)?,Json(body)).into_response();
                if status==200 {response.headers_mut().insert(header::CACHE_CONTROL,header::HeaderValue::from_static("no-store"));}
                Ok(response)
            }
            Self::SensorOnboard => {
                let (status,body)=super::sensor_identity::onboard(conn,input.as_object().ok_or("invalid onboard input")?)?;
                Ok((StatusCode::from_u16(status)?,Json(body)).into_response())
            }
            Self::FactoryPrepare => {
                let (status,body)=super::sensor_identity::prepare_factory(conn,input.as_object().ok_or("invalid factory input")?)?;
                let mut response=(StatusCode::from_u16(status)?,Json(body)).into_response();
                if status==200 {response.headers_mut().insert(header::CACHE_CONTROL,header::HeaderValue::from_static("no-store"));}
                Ok(response)
            }
            Self::SensorMqttConfig => {
                let (status,body)=super::sensor_mqtt::configure(conn,input.as_object().ok_or("invalid MQTT input")?)?;
                Ok((StatusCode::from_u16(status)?,Json(body)).into_response())
            }
            Self::BulkRooms => {
                if input["min_temp"].as_f64() >= input["max_temp"].as_f64() {
                    return Ok(error(StatusCode::UNPROCESSABLE_ENTITY,"Минимум должен быть ниже максимума"));
                }
                let result = super::offline_room_write::bulk_on(conn,&input)?;
                match result.get("error").and_then(serde_json::Value::as_str) {
                    Some(detail) => Ok(error(StatusCode::UNPROCESSABLE_ENTITY,detail)),
                    None => Ok(Json(result).into_response()),
                }
            }
            Self::BackupCreate | Self::BackupRestore | Self::MaintenancePrune => unreachable!(),
            Self::BackupDelete(name) => {
                let path_str: String = conn.query_row("PRAGMA database_list", [], |r| r.get(2))?;
                backups_http::remove(Path::new(&path_str), name).map_err(|e| e.to_string().into())
            }
            Self::BackupImport => {
                let path_str: String = conn.query_row("PRAGMA database_list", [], |r| r.get(2))?;
                backups_http::import_backup(Path::new(&path_str), body).map_err(|e| e.to_string().into())
            }
            Self::UpdateRequest => {
                let path_str: String = conn.query_row("PRAGMA database_list", [], |r| r.get(2))?;
                updates_http::request_update(Path::new(&path_str)).map_err(|e| e.to_string().into())
            }
            Self::TlsCertUpload(cert, key, password) => {
                let path_str: String = conn.query_row("PRAGMA database_list", [], |r| r.get(2))?;
                match tls_http::upload_certificate(conn, Path::new(&path_str), cert.as_deref(), key.as_deref(), password, tls_runtime) {
                    Ok(resp) => Ok(resp),
                    Err(e) => Ok(error(StatusCode::UNPROCESSABLE_ENTITY, &e.to_string())),
                }
            }
            Self::TlsCertDelete => {
                let path_str: String = conn.query_row("PRAGMA database_list", [], |r| r.get(2))?;
                tls_http::delete_certificate(conn, Path::new(&path_str), tls_runtime).map_err(|e| e.to_string().into())
            }
            Self::TlsApply => {
                let path_str: String = conn.query_row("PRAGMA database_list", [], |r| r.get(2))?;
                tls_http::apply(conn, Path::new(&path_str), tls_runtime).map_err(|e| e.to_string().into())
            }
            Self::TlsSensorCaUpload(files) => {
                match tls_http::sensor_ca_upload(conn, tls_runtime, files) {
                    Ok(resp) => Ok(resp),
                    Err(e) => Ok(error(StatusCode::UNPROCESSABLE_ENTITY, &e.to_string())),
                }
            }
            Self::TlsSensorCaDelete => {
                tls_http::sensor_ca_delete(conn, tls_runtime).map_err(|e| e.to_string().into())
            }
        }
    }
}

fn verify_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else { return true; };
    let Ok(origin) = origin.to_str() else { return false; };
    if origin.is_empty() { return true; }
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    origin == format!("http://{host}") || origin == format!("https://{host}")
}

fn admin_on_copy(state: Snapshot, headers: HeaderMap, body: Bytes, operation: AdminWrite) -> Result<Response, Box<dyn Error>> {
    let Some(token) = cookie(&headers) else { return Ok(error(StatusCode::UNAUTHORIZED,"Войдите как администратор")); };
    let mut conn = Connection::open_with_flags(&state.path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.pragma_update(None,"foreign_keys",true)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
    let session = super::auth::session(&tx, &state.secret, &token, now)?;
    if session.get("authenticated").and_then(serde_json::Value::as_bool) != Some(true)
        || session.get("building").is_some() {
        return Ok(error(StatusCode::UNAUTHORIZED,"Войдите как администратор"));
    }
    if !verify_origin(&headers) { return Ok(error(StatusCode::FORBIDDEN,"Недопустимый источник запроса")); }
    let response = if body.len() > 65536 && !matches!(operation, AdminWrite::Upload(_) | AdminWrite::BackupImport) {
        tx.rollback()?;
        error(StatusCode::PAYLOAD_TOO_LARGE,"Request body too large")
    } else if matches!(operation, AdminWrite::BackupCreate) {
        tx.rollback()?;
        backups_http::create(&state.path).map_err(|e| e as Box<dyn Error>)?
    } else if matches!(
        operation,
        AdminWrite::BackupRestore | AdminWrite::MaintenancePrune
    ) {
        let input = match room_object(&body) {
            Ok(m) => serde_json::Value::Object(m),
            Err(e) => {
                tx.rollback()?;
                return Ok(invalid(e));
            }
        };
        tx.rollback()?;
        drop(conn);
        let resp = if matches!(operation, AdminWrite::BackupRestore) {
            backups_http::restore(&state.path, &input).map_err(|e| e as Box<dyn Error>)?
        } else {
            backups_http::prune(&state.path, &input).map_err(|e| e as Box<dyn Error>)?
        };
        conn = Connection::open_with_flags(&state.path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.busy_timeout(Duration::from_secs(15))?;
        resp
    } else {
        let old_pair = matches!(operation, AdminWrite::TlsCertUpload(..) | AdminWrite::TlsCertDelete)
            .then(|| tls_http::current_pair(&tx));
        let response = operation.response(&tx,&body,now,state.tls_runtime.as_deref())?;
        if response.status().is_success() {
            tx.commit()?;
            if let Some(old) = old_pair {
                let active = state.tls_runtime.as_deref().map(|rt| &rt.running_pair);
                tls_http::cleanup_replaced(&state.path, &old, &tls_http::current_pair(&conn), active);
            }
        } else { tx.rollback()?; }
        response
    };
    // Match Python's separate, best-effort operational audit. Never log bodies,
    // cookie values, credentials or arbitrary request headers.
    let audit = (|| -> rusqlite::Result<()> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("INSERT INTO admin_audit(recorded_at,method,route,target,status) VALUES(strftime('%Y-%m-%dT%H:%M:%S+00:00','now'),?,?,?,?)",
            rusqlite::params![operation.method(),operation.route(),operation.target(),i64::from(response.status().as_u16())])?;
        tx.execute("DELETE FROM admin_audit WHERE id <= (SELECT MAX(id)-20000 FROM admin_audit)",[])?;
        tx.commit()
    })();
    if audit.is_err() { eprintln!("Experimental administrative audit write failed"); }
    Ok(response)
}

async fn admin_write(state: Snapshot, headers: HeaderMap, body: Bytes, operation: AdminWrite) -> Response {
    let result = tokio::task::spawn_blocking(move || {
        admin_on_copy(state,headers,body,operation).unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR,"Internal Server Error"))
    }).await;
    result.unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR,"Internal Server Error"))
}


fn ingest_payload(body: &[u8]) -> Result<serde_json::Value, Vec<serde_json::Value>> {
    use serde_json::Value;
    let mut payload = manual_payload(body)?;
    let input: Value = serde_json::from_slice(body).expect("already parsed");
    let mut errors = Vec::new();
    let mut string = |name: &str, nullable: bool| -> Option<String> {
        match input.get(name) {
            None => None,
            Some(Value::Null) if nullable => None,
            Some(v) => match v.as_str() {
                Some(text) if text.chars().count() <= 128 => Some(text.to_owned()),
                Some(_) => {
                    errors.push(json!({"type":"string_too_long","loc":["body",name],"msg":"String should have at most 128 characters","input":v,"ctx":{"max_length":128}}));
                    None
                }
                None => {
                    errors.push(json!({"type":"string_type","loc":["body",name],"msg":"Input should be a valid string","input":v}));
                    None
                }
            }
        }
    };
    let device = string("device",false).unwrap_or_default();
    let event = string("event_id",true);
    if !errors.is_empty() { return Err(errors); }
    let external_id = event.filter(|v| !v.is_empty()).map(|event| {
        use std::fmt::Write;
        // Python's existing protocol uses literal backslash-zero delimiters.
        let identity = format!("{}\\0{}\\0{}",payload["room_id"],device,event);
        let hash = ring::digest::digest(&ring::digest::SHA256,identity.as_bytes());
        let mut id = String::from("ha:");
        for byte in hash.as_ref() { let _ = write!(id,"{byte:02x}"); }
        id
    });
    payload["source"] = json!("ha");
    payload["reporter"] = json!(device);
    payload["external_id"] = json!(external_id);
    Ok(payload)
}

pub(crate) fn same_secret(expected: &str, provided: &str) -> bool {
    // HMAC verification provides a constant-time comparison of fixed-length tags.
    use ring::hmac;
    let message = b"termokontur-ingest-key-check";
    let expected = hmac::Key::new(hmac::HMAC_SHA256,expected.as_bytes());
    let provided = hmac::Key::new(hmac::HMAC_SHA256,provided.as_bytes());
    let tag = hmac::sign(&provided,message);
    hmac::verify(&expected,message,tag.as_ref()).is_ok()
}

fn ingest_on_copy(state: Snapshot, headers: HeaderMap, body: Bytes) -> Result<Response, Box<dyn Error>> {
    if body.len() > 65536 { return Ok(error(StatusCode::PAYLOAD_TOO_LARGE,"Request body too large")); }
    let payload = match ingest_payload(&body) {
        Ok(v) => v,
        Err(errors) => return Ok(invalid(errors)),
    };
    let mut conn = Connection::open_with_flags(&state.path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.pragma_update(None,"foreign_keys",true)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let expected: Option<String> = tx.query_row("SELECT value FROM settings WHERE key='ingest_key'",[],|r| r.get(0)).optional()?;
    let Some(expected) = expected.filter(|s| s.chars().count()>=20 && !s.starts_with("REPLACE_WITH_")) else {
        return Ok(error(StatusCode::SERVICE_UNAVAILABLE,"Приём от датчиков не настроен"));
    };
    let mut values = headers.get_all("x-api-key").iter();
    let provided = values.next().and_then(|v| v.to_str().ok());
    if values.next().is_some() || provided.is_none_or(|s| s.is_empty() || !same_secret(&expected,s)) {
        return Ok(error(StatusCode::UNAUTHORIZED,"Неверный ключ"));
    }
    let result = super::offline_write::add_reading_on(&tx,&payload)?;
    if let Some(detail) = result.get("error").and_then(serde_json::Value::as_str) {
        return Ok(error(StatusCode::UNPROCESSABLE_ENTITY,detail));
    }
    tx.commit()?;
    Ok(Json(result).into_response())
}

async fn ingest(State(state): State<Snapshot>, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if !state.writable {
        return error(StatusCode::NOT_FOUND,"Not Found");
    }
    if method != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"POST")],Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    let result = tokio::task::spawn_blocking(move || {
        ingest_on_copy(state,headers,body).unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR,"Internal Server Error"))
    }).await;
    result.unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR,"Internal Server Error"))
}


async fn bulk_rooms(State(state): State<Snapshot>, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND,"Not Found"); }
    if method != Method::POST { return (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"POST")],Json(json!({"detail":"Method Not Allowed"}))).into_response(); }
    admin_write(state,headers,body,AdminWrite::BulkRooms).await
}

async fn patch_room(State(state): State<Snapshot>, method: Method, headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<String>, body: Bytes) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND,"Not Found"); }
    if method != Method::PATCH { return (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"PATCH")],Json(json!({"detail":"Method Not Allowed"}))).into_response(); }
    admin_write(state,headers,body,AdminWrite::PatchRoom(id)).await
}

async fn sensor_config(State(state):State<Snapshot>,method:Method,headers:HeaderMap,axum::extract::Path(id):axum::extract::Path<String>,body:Bytes)->Response {
    if !state.writable {return error(StatusCode::NOT_FOUND,"Not Found");}
    if method!=Method::PUT {return (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"PUT")],Json(json!({"detail":"Method Not Allowed"}))).into_response();}
    admin_write(state,headers,body,AdminWrite::SensorConfig(id)).await
}
async fn sensor_patch(State(state):State<Snapshot>,method:Method,headers:HeaderMap,axum::extract::Path(id):axum::extract::Path<String>,body:Bytes)->Response {
    if !state.writable {return error(StatusCode::NOT_FOUND,"Not Found");}
    if method!=Method::PATCH {return (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"PATCH")],Json(json!({"detail":"Method Not Allowed"}))).into_response();}
    admin_write(state,headers,body,AdminWrite::SensorPatch(id)).await
}

async fn sensor_rekey(State(state):State<Snapshot>,method:Method,headers:HeaderMap,axum::extract::Path(id):axum::extract::Path<String>,body:Bytes)->Response {
    if !state.writable {return error(StatusCode::NOT_FOUND,"Not Found");}
    if method!=Method::POST {return (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"POST")],Json(json!({"detail":"Method Not Allowed"}))).into_response();}
    admin_write(state,headers,body,AdminWrite::SensorRekey(id)).await
}


async fn sensor_enroll(State(state):State<Snapshot>,method:Method,body:Bytes)->Response {
    if !state.writable{return error(StatusCode::NOT_FOUND,"Not Found");}
    if method!=Method::POST{return (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"POST")],Json(json!({"detail":"Method Not Allowed"}))).into_response();}
    if body.len()>65536{return error(StatusCode::PAYLOAD_TOO_LARGE,"Request body too large");}
    let input=match room_object(&body){Ok(v)=>v,Err(e)=>return invalid(e)};
    let result=tokio::task::spawn_blocking(move || {
        let work=||->Result<Response,Box<dyn Error>>{
        let mut conn=Connection::open_with_flags(&state.path,OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.busy_timeout(Duration::from_secs(15))?;
        conn.pragma_update(None,"foreign_keys",true)?;
        let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (status,body)=super::sensor_write::enroll(&tx,&input)?;
        if status==200{tx.commit()?;}else{tx.rollback()?;}
        Ok((StatusCode::from_u16(status)?,Json(body)).into_response())
        };
        work().unwrap_or_else(|_|error(StatusCode::INTERNAL_SERVER_ERROR,"Internal Server Error"))
    }).await;
    result.unwrap_or_else(|_|error(StatusCode::INTERNAL_SERVER_ERROR,"Internal Server Error"))
}


async fn sensor_sync(State(state):State<Snapshot>,method:Method,headers:HeaderMap,axum::extract::Path(id):axum::extract::Path<String>,body:Bytes)->Response {
    if !state.writable{return error(StatusCode::NOT_FOUND,"Not Found");}
    if method!=Method::POST{return (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"POST")],Json(json!({"detail":"Method Not Allowed"}))).into_response();}
    if body.len()>65536{return error(StatusCode::PAYLOAD_TOO_LARGE,"Request body too large");}
    let input=match room_object(&body){Ok(v)=>v,Err(e)=>return invalid(e)};
    let authorization=headers.get(header::AUTHORIZATION).and_then(|v|v.to_str().ok()).unwrap_or("").to_owned();
    let result=tokio::task::spawn_blocking(move || {
        let work=||->Result<Response,Box<dyn Error>>{
            let mut conn=Connection::open_with_flags(&state.path,OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            conn.busy_timeout(Duration::from_secs(15))?;
            conn.pragma_update(None,"foreign_keys",true)?;
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (status,body)=super::sensor_sync::sync(&tx,&id,&authorization,&input)?;
            if status==200{tx.commit()?;}else{tx.rollback()?;}
            Ok((StatusCode::from_u16(status)?,Json(body)).into_response())
        };
        work().unwrap_or_else(|_|error(StatusCode::INTERNAL_SERVER_ERROR,"Internal Server Error"))
    }).await;
    result.unwrap_or_else(|_|error(StatusCode::INTERNAL_SERVER_ERROR,"Internal Server Error"))
}


async fn sensor_ota(State(state):State<Snapshot>,method:Method,headers:HeaderMap,axum::extract::Path(id):axum::extract::Path<String>,query:QueryResult,body:Bytes)->Response {
    if !state.writable{return error(StatusCode::NOT_FOUND,"Not Found");}
    if method!=Method::PUT{return (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"PUT")],Json(json!({"detail":"Method Not Allowed"}))).into_response();}
    let query=match query {Ok(Query(q))=>q,Err(_)=>return error(StatusCode::UNPROCESSABLE_ENTITY,"Invalid query")};
    admin_write(state,headers,body,AdminWrite::SensorOta(id,query)).await
}

async fn sensor_firmware_image(State(state):State<Snapshot>,method:Method,headers:HeaderMap,axum::extract::Path((id,raw)):axum::extract::Path<(String,String)>)->Response {
    if method!=Method::GET{return (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"GET")],Json(json!({"detail":"Method Not Allowed"}))).into_response();}
    let Some(firmware_id)=integer(&raw) else{return invalid(vec![integer_error("path","firmware_id",&raw)]);};
    let authorization=headers.get(header::AUTHORIZATION).and_then(|v|v.to_str().ok()).unwrap_or("").to_owned();
    let result=tokio::task::spawn_blocking(move || {
        let work=||->Result<Response,Box<dyn Error>>{
            let conn=Connection::open_with_flags(&state.path,OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            conn.busy_timeout(Duration::from_secs(15))?;
            conn.pragma_update(None,"query_only",true)?;
            conn.execute_batch("BEGIN")?;
            match super::sensor_write::firmware_image(&conn,&id,firmware_id,&authorization)? {
                super::sensor_write::ImageResult::Image(image)=>Ok(([(header::CONTENT_TYPE,"application/octet-stream")],image).into_response()),
                super::sensor_write::ImageResult::Error((status,body))=>Ok((StatusCode::from_u16(status)?,Json(body)).into_response()),
            }
        };
        work().unwrap_or_else(|_|error(StatusCode::INTERNAL_SERVER_ERROR,"Internal Server Error"))
    }).await;
    result.unwrap_or_else(|_|error(StatusCode::INTERNAL_SERVER_ERROR,"Internal Server Error"))
}

async fn sensor_mqtt(State(state):State<Snapshot>,method:Method,headers:HeaderMap,body:Bytes)->Response {
    if state.writable&&method==Method::PUT {return admin_write(state,headers,body,AdminWrite::SensorMqttConfig).await;}
    protected(state,method,headers,None,Operation::SensorMqtt).await
}


async fn identity_request(state:Snapshot,method:Method,body:Bytes,proof:bool)->Response {
    if !state.writable{return error(StatusCode::NOT_FOUND,"Not Found");}
    if method!=Method::POST{return (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"POST")],Json(json!({"detail":"Method Not Allowed"}))).into_response();}
    if body.len()>65536{return error(StatusCode::PAYLOAD_TOO_LARGE,"Request body too large");}
    let input=match room_object(&body){Ok(v)=>v,Err(e)=>return invalid(e)};
    let result=tokio::task::spawn_blocking(move || {
        let work=||->Result<Response,Box<dyn Error>>{
            let mut conn=Connection::open_with_flags(&state.path,OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            conn.busy_timeout(Duration::from_secs(15))?;
            conn.pragma_update(None,"foreign_keys",true)?;
            let (status,body)=if proof{super::sensor_identity::prove(&mut conn,&input)?}else{super::sensor_identity::challenge(&mut conn,&input)?};
            Ok((StatusCode::from_u16(status)?,Json(body)).into_response())
        };
        work().unwrap_or_else(|_|error(StatusCode::INTERNAL_SERVER_ERROR,"Internal Server Error"))
    }).await;
    result.unwrap_or_else(|_|error(StatusCode::INTERNAL_SERVER_ERROR,"Internal Server Error"))
}
async fn sensor_challenge(State(state):State<Snapshot>,method:Method,body:Bytes)->Response {
    identity_request(state,method,body,false).await
}
async fn sensor_prove(State(state):State<Snapshot>,method:Method,body:Bytes)->Response {
    identity_request(state,method,body,true).await
}


async fn sensor_claims(State(state):State<Snapshot>,method:Method,headers:HeaderMap)->Response{
    protected(state,method,headers,None,Operation::SensorClaims).await
}
async fn sensor_board(State(state):State<Snapshot>,method:Method,headers:HeaderMap,axum::extract::Path(hardware):axum::extract::Path<String>)->Response{
    protected(state,method,headers,None,Operation::SensorBoard(hardware)).await
}
async fn claim_approve(State(state):State<Snapshot>,method:Method,headers:HeaderMap,axum::extract::Path(fp):axum::extract::Path<String>,body:Bytes)->Response{
    if !state.writable{return error(StatusCode::NOT_FOUND,"Not Found");}
    if method!=Method::POST{return (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"POST")],Json(json!({"detail":"Method Not Allowed"}))).into_response();}
    admin_write(state,headers,body,AdminWrite::ClaimApprove(fp)).await
}
async fn claim_reject(State(state):State<Snapshot>,method:Method,headers:HeaderMap,axum::extract::Path(fp):axum::extract::Path<String>,body:Bytes)->Response{
    if !state.writable{return error(StatusCode::NOT_FOUND,"Not Found");}
    if method!=Method::POST{return (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"POST")],Json(json!({"detail":"Method Not Allowed"}))).into_response();}
    admin_write(state,headers,body,AdminWrite::ClaimReject(fp)).await
}

async fn sensor_setup(State(state):State<Snapshot>,method:Method,headers:HeaderMap,body:Bytes)->Response{
    if state.writable && method==Method::PUT {
        return admin_write(state,headers,body,AdminWrite::SensorSetup).await;
    }
    protected(state,method,headers,None,Operation::SensorSetup(false)).await
}
async fn usb_options(State(state):State<Snapshot>,method:Method,headers:HeaderMap)->Response{
    protected(state,method,headers,None,Operation::SensorSetup(true)).await
}

async fn sensor_onboard(State(state):State<Snapshot>,method:Method,headers:HeaderMap,body:Bytes)->Response{
    if !state.writable{return error(StatusCode::NOT_FOUND,"Not Found");}
    if method!=Method::POST{return (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"POST")],Json(json!({"detail":"Method Not Allowed"}))).into_response();}
    admin_write(state,headers,body,AdminWrite::SensorOnboard).await
}

async fn factory_prepare(State(state):State<Snapshot>,method:Method,headers:HeaderMap,body:Bytes)->Response{
    if !state.writable{return error(StatusCode::NOT_FOUND,"Not Found");}
    if method!=Method::POST{return (StatusCode::METHOD_NOT_ALLOWED,[(header::ALLOW,"POST")],Json(json!({"detail":"Method Not Allowed"}))).into_response();}
    admin_write(state,headers,body,AdminWrite::FactoryPrepare).await
}

async fn login(
    State(state): State<Snapshot>,
    method: Method,
    headers: HeaderMap,
    connect: Option<axum::extract::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    https: Option<axum::extract::Extension<IsHttps>>,
    body: Bytes,
) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND, "Not Found"); }
    if method != Method::POST { return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")], Json(json!({"detail": "Method Not Allowed"}))).into_response(); }
    let ip = connect.map(|c| c.0.0.ip().to_string()).unwrap_or_else(|| "unknown".into());
    let is_https = https.is_some_and(|h| h.0 .0);
    auth_http::login(state, headers, ip, is_https, body).await
}

async fn logout(
    State(state): State<Snapshot>,
    method: Method,
    headers: HeaderMap,
    https: Option<axum::extract::Extension<IsHttps>>,
) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND, "Not Found"); }
    if method != Method::POST { return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")], Json(json!({"detail": "Method Not Allowed"}))).into_response(); }
    let is_https = https.is_some_and(|h| h.0 .0);
    auth_http::logout(state, headers, is_https).await
}

async fn change_password(
    State(state): State<Snapshot>,
    method: Method,
    headers: HeaderMap,
    https: Option<axum::extract::Extension<IsHttps>>,
    body: Bytes,
) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND, "Not Found"); }
    if method != Method::POST { return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")], Json(json!({"detail": "Method Not Allowed"}))).into_response(); }
    let is_https = https.is_some_and(|h| h.0 .0);
    admin_write(state, headers, body, AdminWrite::ChangePassword(is_https)).await
}

async fn building_account(
    State(state): State<Snapshot>,
    method: Method,
    headers: HeaderMap,
    axum::extract::Path(username): axum::extract::Path<String>,
    body: Bytes,
) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND, "Not Found"); }
    if method == Method::PUT {
        return admin_write(state, headers, body, AdminWrite::SaveBuildingAccount(username)).await;
    }
    if method == Method::DELETE {
        return admin_write(state, headers, Bytes::new(), AdminWrite::DeleteBuildingAccount(username)).await;
    }
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "PUT, DELETE")], Json(json!({"detail": "Method Not Allowed"}))).into_response()
}

async fn settings_route(State(state): State<Snapshot>, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if state.writable && method == Method::PUT {
        return admin_write(state, headers, body, AdminWrite::PutSettings).await;
    }
    if state.writable && method == Method::PATCH {
        return admin_write(state, headers, body, AdminWrite::PatchSettings).await;
    }
    protected(state, method, headers, None, Operation::Admin(settings_http::get)).await
}

async fn ingest_key(State(state): State<Snapshot>, method: Method, headers: HeaderMap) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND, "Not Found"); }
    if method != Method::POST { return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")], Json(json!({"detail": "Method Not Allowed"}))).into_response(); }
    admin_write(state, headers, Bytes::new(), AdminWrite::RotateIngestKey).await
}

async fn index_html(method: Method) -> Response {
    if method != Method::GET {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    tokio::task::spawn_blocking(static_ui::index_html)
        .await
        .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))
}

async fn static_asset(method: Method, axum::extract::Path(path): axum::extract::Path<String>) -> Response {
    if method != Method::GET {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    tokio::task::spawn_blocking(move || static_ui::static_asset(&path))
        .await
        .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))
}

async fn firmware_debug(State(state): State<Snapshot>, method: Method, headers: HeaderMap) -> Response {
    if method != Method::GET {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    protected(state, method, headers, None, Operation::FirmwareDebug).await
}

async fn reports(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult) -> Response {
    if method != Method::GET {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    protected(state, method, headers, Some(query), Operation::Reports).await
}

async fn backups_route(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult, body: Bytes) -> Response {
    if state.writable && method == Method::POST {
        return admin_write(state, headers, body, AdminWrite::BackupCreate).await;
    }
    if method == Method::GET {
        return protected(state, method, headers, Some(query), Operation::BackupsList).await;
    }
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET, POST")], Json(json!({"detail":"Method Not Allowed"}))).into_response()
}

async fn backup_item(State(state): State<Snapshot>, method: Method, headers: HeaderMap, axum::extract::Path(name): axum::extract::Path<String>, query: QueryResult, body: Bytes) -> Response {
    if state.writable && method == Method::DELETE {
        return admin_write(state, headers, body, AdminWrite::BackupDelete(name)).await;
    }
    if method == Method::GET {
        return protected(state, method, headers, Some(query), Operation::BackupsDownload(name)).await;
    }
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET, DELETE")], Json(json!({"detail":"Method Not Allowed"}))).into_response()
}

async fn backup_import(State(state): State<Snapshot>, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND, "Not Found"); }
    if method != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    admin_write(state, headers, body, AdminWrite::BackupImport).await
}

async fn backup_restore(State(state): State<Snapshot>, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND, "Not Found"); }
    if method != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    admin_write(state, headers, body, AdminWrite::BackupRestore).await
}

async fn maintenance_prune(State(state): State<Snapshot>, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND, "Not Found"); }
    if method != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    admin_write(state, headers, body, AdminWrite::MaintenancePrune).await
}

async fn update_status(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult) -> Response {
    if method != Method::GET {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    protected(state, method, headers, Some(query), Operation::UpdateStatus).await
}

async fn update_request(State(state): State<Snapshot>, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND, "Not Found"); }
    if method != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    admin_write(state, headers, body, AdminWrite::UpdateRequest).await
}

async fn tls_status(State(state): State<Snapshot>, method: Method, headers: HeaderMap) -> Response {
    if method != Method::GET {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    protected(state, method, headers, None, Operation::TlsStatus).await
}

async fn tls_apply(State(state): State<Snapshot>, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND, "Not Found"); }
    if method != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    admin_write(state, headers, body, AdminWrite::TlsApply).await
}

async fn tls_certificate(
    State(state): State<Snapshot>,
    method: Method,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND, "Not Found"); }
    if method == Method::DELETE {
        return admin_write(state, headers, Bytes::new(), AdminWrite::TlsCertDelete).await;
    }
    if method != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST, DELETE")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    use axum::extract::FromRequest;
    let Ok(mut multipart) = axum::extract::Multipart::from_request(request, &state).await else {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "Выберите хотя бы один файл.");
    };
    let mut cert: Option<Vec<u8>> = None;
    let mut key: Option<Vec<u8>> = None;
    let mut password = String::new();
    while let Ok(Some(field)) = multipart.next_field().await {
        let name = field.name().unwrap_or("").to_owned();
        if name == "password" {
            if let Ok(text) = field.text().await {
                password = text;
            }
        } else if name == "certificate" || name == "key" {
            let Ok(bytes) = field.bytes().await else {
                return error(StatusCode::PAYLOAD_TOO_LARGE, "Максимум 256 КБ на файл.");
            };
            if bytes.len() > 262_144 {
                return error(StatusCode::PAYLOAD_TOO_LARGE, "Максимум 256 КБ на файл.");
            }
            if !bytes.is_empty() {
                if name == "certificate" { cert = Some(bytes.to_vec()); } else { key = Some(bytes.to_vec()); }
            }
        }
    }
    admin_write(state, headers, Bytes::new(), AdminWrite::TlsCertUpload(cert, key, password)).await
}

async fn tls_sensor_ca(
    State(state): State<Snapshot>,
    method: Method,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Response {
    if method == Method::GET {
        return protected(state, method, headers, None, Operation::TlsSensorCa).await;
    }
    if !state.writable { return error(StatusCode::NOT_FOUND, "Not Found"); }
    if method == Method::DELETE {
        return admin_write(state, headers, Bytes::new(), AdminWrite::TlsSensorCaDelete).await;
    }
    if method != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET, POST, DELETE")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    use axum::extract::FromRequest;
    let Ok(mut multipart) = axum::extract::Multipart::from_request(request, &state).await else {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "Выберите от одного до восьми сертификатов.");
    };
    let mut files: Vec<Vec<u8>> = Vec::new();
    let mut total = 0usize;
    while let Ok(Some(field)) = multipart.next_field().await {
        if field.name() == Some("certificates") {
            let Ok(bytes) = field.bytes().await else {
                return error(StatusCode::PAYLOAD_TOO_LARGE, "Максимум 256 КБ на все файлы.");
            };
            total += bytes.len();
            if total > 262_144 {
                return error(StatusCode::PAYLOAD_TOO_LARGE, "Максимум 256 КБ на все файлы.");
            }
            if !bytes.is_empty() {
                files.push(bytes.to_vec());
            }
        }
    }
    admin_write(state, headers, Bytes::new(), AdminWrite::TlsSensorCaUpload(files)).await
}

async fn sensor_bootstrap_route(State(state): State<Snapshot>, method: Method) -> Response {
    if method != Method::GET && method != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET, POST")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    let result = tokio::task::spawn_blocking(move || -> Result<Response, Box<dyn Error + Send + Sync>> {
        let conn = Connection::open_with_flags(&state.path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::from_secs(15))?;
        conn.pragma_update(None, "query_only", true)?;
        conn.execute_batch("BEGIN")?;
        sensor_bootstrap::bootstrap(&conn, state.tls_runtime.as_deref())
    }).await;
    result
        .ok()
        .and_then(Result::ok)
        .unwrap_or_else(|| error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))
}

async fn async_admin_guard(state: &Snapshot, headers: &HeaderMap, mutating: bool) -> Result<(), Response> {
    let Some(token) = cookie(headers) else {
        return Err(error(StatusCode::UNAUTHORIZED, "Войдите как администратор"));
    };
    let path = state.path.clone();
    let secret = state.secret.clone();
    let ok = tokio::task::spawn_blocking(move || -> Result<bool, Box<dyn Error + Send + Sync>> {
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::from_secs(15))?;
        conn.pragma_update(None, "query_only", true)?;
        conn.execute_batch("BEGIN")?;
        let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
        let session = super::auth::session(&conn, &secret, &token, now)?;
        Ok(session.get("authenticated").and_then(serde_json::Value::as_bool) == Some(true)
            && session.get("building").is_none())
    })
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or(false);
    if !ok {
        return Err(error(StatusCode::UNAUTHORIZED, "Войдите как администратор"));
    }
    if mutating && !verify_origin(headers) {
        return Err(error(StatusCode::FORBIDDEN, "Недопустимый источник запроса"));
    }
    Ok(())
}

async fn record_audit_async(state: &Snapshot, method: &'static str, route: &'static str, target: String, status: u16) {
    let path = state.path.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let Ok(mut conn) = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE) else { return; };
        let _ = conn.busy_timeout(Duration::from_secs(15));
        if let Ok(tx) = conn.transaction_with_behavior(TransactionBehavior::Immediate) {
            let _ = tx.execute(
                "INSERT INTO admin_audit(recorded_at,method,route,target,status) VALUES(strftime('%Y-%m-%dT%H:%M:%S+00:00','now'),?,?,?,?)",
                rusqlite::params![method, route, target, i64::from(status)],
            );
            let _ = tx.execute("DELETE FROM admin_audit WHERE id <= (SELECT MAX(id)-20000 FROM admin_audit)", []);
            let _ = tx.commit();
        };
    }).await;
}

async fn reports_export_xlsx(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult) -> Response {
    if method != Method::GET {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    protected(state, method, headers, Some(query), Operation::ReportsXlsx).await
}

async fn reports_export_pdf(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult) -> Response {
    if method != Method::GET {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    protected(state, method, headers, Some(query), Operation::ReportsPdf).await
}

async fn max_diagnostics(State(state): State<Snapshot>, method: Method, headers: HeaderMap) -> Response {
    if method != Method::GET {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    if let Err(resp) = async_admin_guard(&state, &headers, false).await { return resp; }
    max_http::diagnostics(state).await.unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))
}

async fn max_refresh_user(State(state): State<Snapshot>, method: Method, headers: HeaderMap, axum::extract::Path(user_id): axum::extract::Path<String>) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND, "Not Found"); }
    if method != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    if let Err(resp) = async_admin_guard(&state, &headers, true).await { return resp; }
    let target = format!("user_id={user_id}").chars().take(200).collect();
    let resp = max_http::refresh_user(state.clone(), user_id).await.unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"));
    record_audit_async(&state, "POST", "/api/max/users/{user_id}/refresh", target, resp.status().as_u16()).await;
    resp
}

async fn settings_max_token(State(state): State<Snapshot>, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND, "Not Found"); }
    if method != Method::PUT {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "PUT")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    if let Err(resp) = async_admin_guard(&state, &headers, true).await { return resp; }
    let input = match room_object(&body) { Ok(m) => serde_json::Value::Object(m), Err(e) => {
        let resp = invalid(e);
        record_audit_async(&state, "PUT", "/api/settings/max-token", String::new(), resp.status().as_u16()).await;
        return resp;
    }};
    let resp = max_http::set_max_token(state.clone(), input).await.unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"));
    record_audit_async(&state, "PUT", "/api/settings/max-token", String::new(), resp.status().as_u16()).await;
    resp
}

async fn settings_max_webhook(State(state): State<Snapshot>, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND, "Not Found"); }
    if method != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    if let Err(resp) = async_admin_guard(&state, &headers, true).await { return resp; }
    let input = match room_object(&body) { Ok(m) => serde_json::Value::Object(m), Err(e) => {
        let resp = invalid(e);
        record_audit_async(&state, "POST", "/api/settings/max-webhook", String::new(), resp.status().as_u16()).await;
        return resp;
    }};
    let resp = max_http::set_max_webhook(state.clone(), input).await.unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"));
    record_audit_async(&state, "POST", "/api/settings/max-webhook", String::new(), resp.status().as_u16()).await;
    resp
}

async fn settings_max_polling(State(state): State<Snapshot>, method: Method, headers: HeaderMap) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND, "Not Found"); }
    if method != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    if let Err(resp) = async_admin_guard(&state, &headers, true).await { return resp; }
    let resp = max_http::set_max_polling(state.clone()).await.unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"));
    record_audit_async(&state, "POST", "/api/settings/max-polling", String::new(), resp.status().as_u16()).await;
    resp
}

async fn max_webhook_route(State(state): State<Snapshot>, method: Method, headers: HeaderMap, body: Bytes) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND, "Not Found"); }
    if method != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    max_http::webhook(state, headers, body).await
}

async fn update_check_route(State(state): State<Snapshot>, method: Method, headers: HeaderMap) -> Response {
    if method != Method::GET {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    if let Err(resp) = async_admin_guard(&state, &headers, false).await { return resp; }
    net_ops::update_check(state.path).await.unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))
}

async fn firmware_retry_route(State(state): State<Snapshot>, method: Method, headers: HeaderMap) -> Response {
    if !state.writable { return error(StatusCode::NOT_FOUND, "Not Found"); }
    if method != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    if let Err(resp) = async_admin_guard(&state, &headers, true).await { return resp; }
    let resp = net_ops::firmware_retry(state.path.clone()).await.unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"));
    record_audit_async(&state, "POST", "/api/sensors/firmware/bundled/retry", String::new(), resp.status().as_u16()).await;
    resp
}

async fn openapi_contract() -> impl IntoResponse {
    static DOC: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let schema = DOC.get_or_init(|| include_str!("openapi.json").replacen(
        "__TERMOKONTUR_BUILD_VERSION__", env!("CARGO_PKG_VERSION"), 1));
    ([(header::CONTENT_TYPE, "application/json")], schema.as_str())
}

fn build_router(state: Snapshot) -> Router {
    let api = Router::new()
        .route("/", any(index_html))
        .route("/openapi.json", axum::routing::get(openapi_contract))
        .route("/static/{*path}", any(static_asset))
        .route("/sensors/firmware-debug", any(firmware_debug))
        .route("/api/reports", any(reports))
        .route("/api/reports/export.xlsx", any(reports_export_xlsx))
        .route("/api/reports/export.pdf", any(reports_export_pdf))
        .route("/api/max/diagnostics", any(max_diagnostics))
        .route("/api/max/users/{user_id}/refresh", any(max_refresh_user))
        .route("/api/settings/max-token", any(settings_max_token))
        .route("/api/settings/max-webhook", any(settings_max_webhook))
        .route("/api/settings/max-polling", any(settings_max_polling))
        .route("/api/max/webhook", any(max_webhook_route))
        .route("/api/update/check", any(update_check_route))
        .route("/api/sensors/firmware/bundled/retry", any(firmware_retry_route))
        .route("/api/backups", any(backups_route))
        .route("/api/backups/{name}", any(backup_item))
        .route("/api/backups/import", any(backup_import).layer(axum::extract::DefaultBodyLimit::max(1073741824)))
        .route("/api/backups/restore", any(backup_restore))
        .route("/api/maintenance/prune", any(maintenance_prune))
        .route("/api/update/status", any(update_status))
        .route("/api/update/request", any(update_request))
        .route("/api/tls/status", any(tls_status))
        .route("/api/tls/apply", any(tls_apply))
        .route("/api/tls/certificate", any(tls_certificate).layer(axum::extract::DefaultBodyLimit::max(600 * 1024)))
        .route("/api/tls/sensor-ca", any(tls_sensor_ca).layer(axum::extract::DefaultBodyLimit::max(400 * 1024)))
        .route("/api/sensors/bootstrap", any(sensor_bootstrap_route))
        .route("/api/rooms", any(rooms))
        .route("/api/login", any(login))
        .route("/api/logout", any(logout))
        .route("/api/settings/password", any(change_password))
        .route("/api/building-accounts/{username}", any(building_account))
        .route("/api/settings", any(settings_route))
        .route("/api/settings/ingest-key", any(ingest_key))
        .route("/api/reports/subscriptions/{id}", any(subscription))
        .route("/api/max/pairing-codes.csv", any(pairing_csv))
        .route("/api/rooms/{id}/pairing", any(room_pairing))
        .route("/api/rooms/{id}/max-bindings/{user}", any(unbind))
        .route("/api/max/users/{user}/rooms", any(assign_rooms))
        .route("/api/notifications/send", any(send_notification))
        .route("/api/session", any(get_session))
        .route("/api/daily", any(get_daily))
        .route("/api/dashboard", any(get_dashboard))
        .route("/api/dashboard/history", any(get_dashboard_history))
        .route("/api/audit", any(get_audit))
        .route("/api/building-accounts", any(get_building_accounts))
        .route("/api/reports/subscriptions", any(get_reports_subscriptions))
        .route("/api/school-calendar", any(get_school_calendar))
        .route("/api/max/users", any(get_max_users))
        .route("/api/max/pairing-codes", any(get_max_pairing_codes))
        .route("/api/notifications/recipients", any(get_notifications_recipients))
        .route("/api/notifications/history", any(get_notifications_history))
        .route("/api/sensors/installer", any(sensor_installer::installer).layer(axum::extract::DefaultBodyLimit::max(firmware_http::MAX_KIT+65536)))
        .route("/api/sensors/installer/{id}/factory.bin", any(sensor_installer::installer_image))
        .route("/api/sensors/devices/{id}/records.csv", any(sensor_csv))
        .route("/api/sensors/devices/{id}/records",any(sensor_records))
        .route("/api/sensors/devices/{id}/events",any(sensor_events))
        .route("/api/sensors/firmware",any(sensor_firmware))
        .route("/api/sensors/firmware/bundled",any(firmware_http::bundle))
        .route("/api/sensors/firmware/bundled/{version}/{target}",any(firmware_http::download))
        .route("/api/sensors/devices",any(sensor_devices))
        .route("/api/sensors/mqtt",any(sensor_mqtt))
        .route("/api/sensors/enroll",any(sensor_enroll))
        .route("/api/sensors/auth/challenge",any(sensor_challenge))
        .route("/api/sensors/auth/prove",any(sensor_prove))
        .route("/api/sensors/claims",any(sensor_claims))
        .route("/api/sensors/claims/{fp}/approve",any(claim_approve))
        .route("/api/sensors/claims/{fp}/reject",any(claim_reject))
        .route("/api/sensors/usb/check/{hardware_id}",any(sensor_board))
        .route("/api/sensors/usb/prepare",any(factory_prepare))
        .route("/api/sensors/onboard",any(sensor_onboard))
        .route("/api/sensors/defaults",any(sensor_setup))
        .route("/api/sensors/usb/options",any(usb_options))
        .route("/api/sensors/devices/{id}/sync",any(sensor_sync))
        .route("/api/sensors/devices/{id}/ota",any(sensor_ota))
        .route("/api/sensors/devices/{id}/firmware/{firmware_id}",any(sensor_firmware_image))
        .route("/api/sensors/devices/{id}/config",any(sensor_config))
        .route("/api/sensors/devices/{id}/rekey",any(sensor_rekey))
        .route("/api/sensors/devices/{id}",any(sensor_patch))
        .route("/api/sensors/devices/{id}/boot-debug",any(sensor_boot_debug))
        .route("/api/rooms/export.csv", any(export_rooms))
        .route("/api/export.csv", any(export_readings))
        .route("/api/rooms/bulk", any(bulk_rooms))
        .route("/api/rooms/{id}", any(patch_room))
        .route("/api/readings", any(readings))
        .route("/api/ingest", any(ingest))
        .route("/api/readings/{id}/corrections", any(corrections))
        .with_state(state)
        .layer(middleware::from_fn(super::security_headers));
    super::app().merge(api)
}

pub async fn serve(path: &Path, destination: Option<&Path>) -> Result<(), Box<dyn Error>> {
    let secret = std::env::var("TERMOKONTUR_SECRET")?;
    if secret.chars().count() < 32 || secret.starts_with("REPLACE_WITH_") {
        return Err("Set a unique test TERMOKONTUR_SECRET (at least 32 characters)".into());
    }
    super::check_db(path)?;
    let writable = destination.is_some();
    let path = if let Some(target) = destination {
        super::offline_write::copy_snapshot(path,target)?;
        target
    } else { path };
    let state = Snapshot { path: path.canonicalize()?, secret: Arc::from(secret), writable, failed_logins: Arc::default(), tls_runtime: None };
    let router = build_router(state);
    let listener = loop {
        match tokio::net::TcpListener::bind("127.0.0.1:18092").await {
            Ok(l) => break l,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(e) => return Err(e.into()),
        }
    };
    eprintln!("Experimental {} snapshot server on 127.0.0.1:18092", if writable {"writable copy"} else {"read-only"});
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
        .with_graceful_shutdown(async { let _ = tokio::signal::ctrl_c().await; })
        .await?;
    Ok(())
}

pub(crate) fn build_live_router(
    path: PathBuf,
    secret: &str,
    tls_runtime: Option<Arc<TlsRuntime>>,
) -> Router {
    let state = Snapshot {
        path: path.clone(),
        secret: Arc::from(secret),
        writable: true,
        failed_logins: Arc::default(),
        tls_runtime,
    };
    let gate_db = Arc::new(path);
    build_router(state).layer(middleware::from_fn(move |req: axum::extract::Request, next: middleware::Next| {
        let db = gate_db.clone();
        async move {
            let mutating = matches!(
                req.method().as_str(),
                "POST" | "PUT" | "PATCH" | "DELETE"
            );
            let restoring = req.method() == Method::POST && req.uri().path() == "/api/backups/restore";
            if mutating && !restoring {
                let db_bg = db.clone();
                match tokio::task::spawn_blocking(move || crate::write_gate::activity(&db_bg)).await {
                    Ok(Ok(guard)) => {
                        let resp = next.run(req).await;
                        drop(guard);
                        resp
                    }
                    Ok(Err(busy)) => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        [(header::RETRY_AFTER, "5")],
                        Json(json!({"detail": busy.0})),
                    )
                        .into_response(),
                    Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
                }
            } else if restoring {
                let db_bg = db.clone();
                match tokio::task::spawn_blocking(move || crate::write_gate::exclusive(&db_bg, false)).await {
                    Ok(Ok(guard)) => {
                        let resp = next.run(req).await;
                        drop(guard);
                        resp
                    }
                    Ok(Err(busy)) => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        [(header::RETRY_AFTER, "5")],
                        Json(json!({"detail": busy.0})),
                    )
                        .into_response(),
                    Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
                }
            } else {
                next.run(req).await
            }
        }
    }))
}
