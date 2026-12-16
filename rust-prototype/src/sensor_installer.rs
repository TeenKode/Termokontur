//! Installer upload, metadata and factory image downloads.
use super::*;

pub(super) async fn installer(
    State(state): State<Snapshot>,
    method: Method,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Response {
    if state.writable && method == Method::POST {
        return firmware_http::upload(state, headers, request, true).await;
    }
    protected(state, method, headers, None, Operation::Installer).await
}

pub(super) async fn installer_image(
    State(state): State<Snapshot>,
    method: Method,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    protected(state, method, headers, None, Operation::InstallerImage(id)).await
}

type InstallerResult = Result<Response, Box<dyn Error + Send + Sync>>;

pub(super) fn latest(conn: &Connection) -> InstallerResult {
    let metadata = conn
        .query_row(
            "SELECT id,version,sha256,source_commit,length(image) AS size
         FROM sensor_installers ORDER BY id DESC LIMIT 1",
            [],
            |row| {
                Ok(json!({
                    "id": row.get::<_, i64>(0)?,
                    "version": row.get::<_, String>(1)?,
                    "sha256": row.get::<_, String>(2)?,
                    "source_commit": row.get::<_, String>(3)?,
                    "size": row.get::<_, i64>(4)?,
                }))
            },
        )
        .optional()?;
    Ok(Json(json!(metadata)).into_response())
}

pub(super) fn image(conn: &Connection, installer_id: &str) -> InstallerResult {
    let Some(id) = integer(installer_id) else {
        return Ok(invalid(vec![integer_error(
            "path",
            "installer_id",
            installer_id,
        )]));
    };
    let image = conn
        .query_row(
            "SELECT image FROM sensor_installers WHERE id=?",
            [id],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()?;
    Ok(match image {
        Some(bytes) => (
            [
                (header::CONTENT_TYPE, "application/octet-stream"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            bytes,
        )
            .into_response(),
        None => error(StatusCode::NOT_FOUND, "Комплект не найден"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn metadata_and_image_match_the_installer_contract() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../../termokontur/schema_v1.sql"))
            .unwrap();

        let empty = latest(&conn).unwrap();
        assert_eq!(empty.status(), StatusCode::OK);
        assert_eq!(to_bytes(empty.into_body(), 1024).await.unwrap(), "null");

        conn.execute(
            "INSERT INTO sensor_installers(id,version,sha256,source_commit,image,created_at)
             VALUES(?,?,?,?,?,?)",
            rusqlite::params![
                3,
                "1.20.0",
                "older-sha",
                "old-commit",
                &[1_u8, 2][..],
                "2026-01-01"
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sensor_installers(id,version,sha256,source_commit,image,created_at)
             VALUES(?,?,?,?,?,?)",
            rusqlite::params![
                7,
                "1.19.0",
                "newer-sha",
                "new-commit",
                &[0_u8, 255, 128][..],
                "2026-01-02"
            ],
        )
        .unwrap();

        let metadata = latest(&conn).unwrap();
        assert_eq!(metadata.status(), StatusCode::OK);
        let body = to_bytes(metadata.into_body(), 1024).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            json!({
                "id": 7, "version": "1.19.0", "sha256": "newer-sha",
                "source_commit": "new-commit", "size": 3,
            })
        );

        for (id, expected) in [("3", &vec![1, 2]), ("7", &vec![0, 255, 128])] {
            let response = image(&conn, id).unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "application/octet-stream"
            );
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            assert_eq!(
                to_bytes(response.into_body(), 1024).await.unwrap().as_ref(),
                expected.as_slice()
            );
        }

        let missing = image(&conn, "99").unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let body = to_bytes(missing.into_body(), 1024).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            json!({"detail":"Комплект не найден"})
        );

        let invalid = image(&conn, "bad").unwrap();
        assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = to_bytes(invalid.into_body(), 1024).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            json!({"detail":[integer_error("path", "installer_id", "bad")]})
        );
    }
}
