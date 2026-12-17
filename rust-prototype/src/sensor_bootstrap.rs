//! Sensor bootstrap metadata (certificate CA and sync capabilities).
use super::*;

pub(super) fn bootstrap(conn: &Connection, runtime: Option<&TlsRuntime>) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let certificate = match tls_http::sensor_certificate(conn, runtime) {
        Ok(c) => c,
        Err(_) => {
            return Ok((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": "Проверьте сертификат сервера для датчиков"})),
            )
                .into_response())
        }
    };
    if certificate.len() > 8000 {
        return Ok((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": "Цепочка сертификатов превышает 8000 байт"})),
        )
            .into_response());
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs() as i64;
    let body = json!({
        "time": now,
        "ca": certificate,
        "sync_replay": true,
        "usb_powered_sync": true,
        "sync_tail_loss": true,
        "sync_next_send": true,
        "sync_legacy_shapes": true,
        "boot_debug": true
    });
    let mut headers = HeaderMap::new();
    headers.insert(header::CACHE_CONTROL, "no-store".parse()?);
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*".parse()?);
    Ok((StatusCode::OK, headers, Json(body)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn test_bootstrap_endpoint() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT);",
        )
        .unwrap();

        let resp = bootstrap(&conn, None).unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(resp.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");

        let body_bytes = to_bytes(resp.into_body(), 4096).await.unwrap();
        let val: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(val["sync_replay"], json!(true));
        assert_eq!(val["usb_powered_sync"], json!(true));
        assert_eq!(val["sync_tail_loss"], json!(true));
        assert_eq!(val["sync_next_send"], json!(true));
        assert_eq!(val["sync_legacy_shapes"], json!(true));
        assert_eq!(val["boot_debug"], json!(true));
        assert!(val["time"].is_i64());
    }
}
