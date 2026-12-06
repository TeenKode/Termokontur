//! Opt-in, loopback-only HTTP experiment on a disposable offline database.
use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, Method, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::any,
    Json, Router,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::json;
use std::{collections::HashMap, error::Error, path::{Path, PathBuf}, sync::Arc, time::{Duration, SystemTime, UNIX_EPOCH}};

#[derive(Clone)]
struct Snapshot {
    path: PathBuf,
    secret: Arc<str>,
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

enum Operation {
    Rooms,
    Readings,
    Corrections(String),
}

type QueryResult = Result<Query<HashMap<String, String>>, axum::extract::rejection::QueryRejection>;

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

async fn rooms(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult) -> Response {
    protected(state, method, headers, Some(query), Operation::Rooms).await
}

async fn readings(State(state): State<Snapshot>, method: Method, headers: HeaderMap, query: QueryResult) -> Response {
    protected(state, method, headers, Some(query), Operation::Readings).await
}

async fn corrections(State(state): State<Snapshot>, method: Method, headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<String>) -> Response {
    protected(state, method, headers, None, Operation::Corrections(id)).await
}

async fn protected(state: Snapshot, method: Method, headers: HeaderMap, query: Option<QueryResult>, operation: Operation) -> Response {
    if method != Method::GET {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET")], Json(json!({"detail":"Method Not Allowed"}))).into_response();
    }
    let Some(cookie) = cookie(&headers) else {
        return error(StatusCode::UNAUTHORIZED, "Войдите как администратор");
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Response, Box<dyn Error + Send + Sync>> {
        let conn = Connection::open_with_flags(&state.path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::from_secs(15))?;
        conn.pragma_update(None, "query_only", true)?;
        conn.execute_batch("BEGIN")?;
        let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
        let session = super::auth::session(&conn, &state.secret, &cookie, now)?;
        if session.get("authenticated").and_then(serde_json::Value::as_bool) != Some(true)
            || session.get("building").is_some() {
            return Ok(error(StatusCode::UNAUTHORIZED, "Войдите как администратор"));
        }
        let query = match query {
            Some(Ok(Query(q))) => q,
            Some(Err(_)) => return Ok(error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid query")),
            None => HashMap::new(),
        };
        match operation {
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
            Operation::Corrections(id) => {
                let Some(id) = integer(&id) else {
                    return Ok(invalid(vec![integer_error("path","reading_id",&id)]));
                };
                match super::reading_corrections_on(&conn, id).map_err(|_| "Unable to read corrections")? {
                    Some(rows) => Ok(Json(json!(rows)).into_response()),
                    None => Ok(error(StatusCode::NOT_FOUND, "Измерение не найдено")),
                }
            }
        }
    }).await;
    match result {
        Ok(Ok(response)) => response,
        _ => error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

pub async fn serve(path: &Path) -> Result<(), Box<dyn Error>> {
    let secret = std::env::var("TERMOKONTUR_SECRET")?;
    if secret.chars().count() < 32 || secret.starts_with("REPLACE_WITH_") {
        return Err("Set a unique test TERMOKONTUR_SECRET (at least 32 characters)".into());
    }
    super::check_db(path)?;
    let state = Snapshot { path: path.canonicalize()?, secret: Arc::from(secret) };
    let api = Router::new().route("/api/rooms", any(rooms))
        .route("/api/readings", any(readings))
        .route("/api/readings/{id}/corrections", any(corrections))
        .with_state(state)
        .layer(middleware::from_fn(super::security_headers));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:18092").await?;
    eprintln!("Experimental read-only snapshot server on 127.0.0.1:18092");
    axum::serve(listener, super::app().merge(api))
        .with_graceful_shutdown(async { let _ = tokio::signal::ctrl_c().await; })
        .await?;
    Ok(())
}
