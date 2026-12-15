//! Sensor bootstrap metadata (certificate CA and sync capabilities).
use super::*;

pub(super) fn sensor_certificate(conn: &Connection) -> Result<String, Box<dyn Error + Send + Sync>> {
    let saved: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = 'sensor_ca_pem'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(saved) = saved {
        if !saved.is_empty() {
            if saved.len() > 8000 {
                return Err("Цепочка сертификатов превышает 8000 байт".into());
            }
            let raw = saved.as_bytes();
            if raw.windows(12).any(|w| w == b"PRIVATE KEY") {
                return Err("Invalid sensor CA chain".into());
            }
            let certs = if raw.windows(25).any(|w| w == b"-----BEGIN CERTIFICATE-----") {
                openssl::x509::X509::stack_from_pem(raw)?
            } else {
                vec![openssl::x509::X509::from_der(raw)?]
            };
            if certs.is_empty() {
                return Err("Сертификаты не найдены.".into());
            }
            return Ok(saved);
        }
    }
    let path = std::env::var("TERMOKONTUR_SENSOR_CA_FILE").unwrap_or_default();
    if !path.is_empty() {
        let raw = std::fs::read(&path)?;
        if raw.len() > 8000 || raw.windows(12).any(|w| w == b"PRIVATE KEY") {
            return Err("Invalid sensor CA chain".into());
        }
        let certs = if raw.windows(25).any(|w| w == b"-----BEGIN CERTIFICATE-----") {
            openssl::x509::X509::stack_from_pem(&raw)?
        } else {
            vec![openssl::x509::X509::from_der(&raw)?]
        };
        if certs.is_empty() {
            return Err("Missing sensor CA certificate".into());
        }
        return Ok(String::from_utf8(raw)?);
    }
    Ok(String::new())
}

pub(super) fn bootstrap(conn: &Connection) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let certificate = match sensor_certificate(conn) {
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

        let resp = bootstrap(&conn).unwrap();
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
