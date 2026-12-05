//! Isolated experiment, not a production replacement.
use axum::{
    http::{header, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::any,
    Json, Router,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::json;
use std::{error::Error, path::Path, time::Duration};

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
        _ => return Err("Usage: termokontur-prototype [--check-db OFFLINE_COPY]".into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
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
