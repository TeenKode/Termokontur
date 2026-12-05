//! Isolated experiment, not a production replacement.
use axum::{
    http::{header, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::any,
    Json, Router,
};
use rusqlite::{types::ValueRef, Connection, OpenFlags};
use serde_json::{json, Map, Value};
use std::{collections::HashMap, error::Error, path::Path, time::Duration};

async fn health(method: Method) -> Response {
    if method == Method::GET {
        Json(json!({"ok": true, "service": "termokontur"})).into_response()
    } else {
        (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "GET")],
            Json(json!({"detail": "Method Not Allowed"})),
        )
            .into_response()
    }
}

async fn security_headers(request: axum::extract::Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'"),
    );
    response
}

fn app() -> Router {
    Router::new()
        .route("/health", any(health))
        .layer(middleware::from_fn(security_headers))
}

// Only use an offline SQLite backup, never the live database.
fn check_db(path: &Path) -> rusqlite::Result<i64> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.pragma_update(None, "query_only", true)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    conn.query_row("SELECT COUNT(*) FROM rooms", [], |row| row.get(0))
}

// Experimental offline catalog, with the same SQLite ordering and MAX join as Python.
fn list_rooms(path: &Path, include_inactive: bool) -> Result<Vec<Value>, Box<dyn Error>> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.pragma_update(None, "query_only", true)?;
    conn.execute_batch("BEGIN")?;
    let mut users: HashMap<i64, Vec<Value>> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT b.room_id, b.user_id, COALESCE(u.first_name, '') AS first_name, COALESCE(u.last_name, '') AS last_name, COALESCE(u.username, '') AS username FROM max_bindings b LEFT JOIN max_users u ON u.user_id=b.user_id ORDER BY CASE WHEN COALESCE(u.first_name, '')='' AND COALESCE(u.last_name, '')='' THEN 1 ELSE 0 END, u.last_name COLLATE NOCASE, u.first_name COLLATE NOCASE, b.user_id")?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, json!({"user_id": row.get::<_, String>(1)?, "first_name": row.get::<_, String>(2)?, "last_name": row.get::<_, String>(3)?, "username": row.get::<_, String>(4)?}))))?;
        for row in rows {
            let (id, user) = row?;
            users.entry(id).or_default().push(user);
        }
    }
    let mut stmt = conn.prepare(if include_inactive { "SELECT * FROM rooms ORDER BY building, name" } else { "SELECT * FROM rooms WHERE active=1 ORDER BY building, name" })?;
    let names: Vec<String> = stmt.column_names().iter().map(|name| (*name).to_owned()).collect();
    let mut query = stmt.query([])?;
    let mut rooms = Vec::new();
    while let Some(row) = query.next()? {
        let mut room = Map::new();
        for (index, name) in names.iter().enumerate() {
            let value = match row.get_ref(index)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(value) => json!(value),
                ValueRef::Real(value) => json!(value),
                ValueRef::Text(value) => json!(std::str::from_utf8(value)?),
                ValueRef::Blob(_) => return Err("Room catalog contains unsupported binary data".into()),
            };
            room.insert(name.clone(), value);
        }
        let id: i64 = row.get("id")?;
        room.insert("max_users".into(), json!(users.remove(&id).unwrap_or_default()));
        rooms.push(Value::Object(room));
    }
    Ok(rooms)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:18092").await?;
            eprintln!("Experimental server on http://127.0.0.1:18092/health");
            axum::serve(listener, app())
                .with_graceful_shutdown(async { let _ = tokio::signal::ctrl_c().await; })
                .await?;
        }
        [flag, path] if flag == "--check-db" => {
            let count = check_db(Path::new(path))?;
            println!("{}", json!({"ok": true, "rooms": count}));
        }
        [flag, path] if flag == "--list-rooms" => {
            println!("{}", json!(list_rooms(Path::new(path), false)?));
        }
        [flag, path, option] if flag == "--list-rooms" && option == "--include-inactive" => {
            println!("{}", json!(list_rooms(Path::new(path), true)?));
        }
        _ => return Err("Usage: termokontur-prototype [--check-db OFFLINE_COPY | --list-rooms OFFLINE_COPY [--include-inactive]]".into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::{to_bytes, Body}, http::{Request, StatusCode}};
    use tower::ServiceExt;

    #[tokio::test]
    async fn health_matches_python_contract() {
        let res = app().oneshot(Request::builder().uri("/health").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(res.headers()[header::X_FRAME_OPTIONS], "DENY");
        assert_eq!(res.headers()[header::REFERRER_POLICY], "no-referrer");
        assert!(res.headers().contains_key(header::CONTENT_SECURITY_POLICY));
        let body = to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), json!({"ok": true, "service": "termokontur"}));
    }

    #[tokio::test]
    async fn health_rejects_other_methods_like_python() {
        for method in ["POST", "PUT", "PATCH", "DELETE", "OPTIONS"] {
            let res = app().oneshot(Request::builder().method(method).uri("/health").body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
            assert_eq!(res.headers()[header::ALLOW], "GET");
            let body = to_bytes(res.into_body(), 1024).await.unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), json!({"detail": "Method Not Allowed"}));
        }
    }

    #[tokio::test]
    async fn unimplemented_routes_do_not_succeed() {
        let res = app().oneshot(Request::builder().uri("/api/rooms").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn sqlite_fixture_and_missing_file() {
        let dir = std::env::temp_dir().join(format!("termokontur-rust-test-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("test.sqlite3");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE rooms(id INTEGER PRIMARY KEY); INSERT INTO rooms VALUES (1),(2);").unwrap();
        }
        let before = std::fs::read(&path).unwrap();
        assert_eq!(check_db(&path).unwrap(), 2);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let missing = dir.join("missing.sqlite3");
        assert!(check_db(&missing).is_err());
        assert!(!missing.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
