//! Firmware upload storage and reads from an already cached local release.
use super::*;
use axum::body::Body;
use ring::digest::{digest, SHA256};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use std::{
    error::Error,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

const MAX_KIT: usize = 16 * 1024 * 1024;
const MAX_RELEASE: usize = 0x20000 + 0x1c0000 + 65_536;

fn sha256(bytes: &[u8]) -> String {
    digest(&SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn json_error(status: StatusCode, detail: impl Into<String>) -> Response {
    (status, Json(json!({"detail": detail.into()}))).into_response()
}

fn now_stamp(conn: &Connection) -> rusqlite::Result<String> {
    conn.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%S+00:00','now')",
        [],
        |r| r.get(0),
    )
}

pub(crate) fn cached_release(path: &std::path::Path) -> Option<super::firmware_kit::FactoryImage> {
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take((MAX_RELEASE + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_RELEASE {
        return None;
    }
    let kit = super::firmware_kit::read_kit(&bytes).ok()?;
    (kit.version == env!("CARGO_PKG_VERSION")).then_some(kit)
}

pub(crate) fn cached_release_for_db(db: &Path) -> Option<super::firmware_kit::FactoryImage> {
    let version = env!("CARGO_PKG_VERSION");
    cached_release(&db.parent()?.join("firmware").join(format!("{version}.zip")))
}

pub(crate) fn cached_factory(conn: &Connection) -> Option<super::firmware_kit::FactoryImage> {
    let app_version = env!("CARGO_PKG_VERSION");
    // Python resolves this cache beside the configured DB. Never consult the
    // current directory, a home directory, or the network in this prototype.
    let path = conn.path().and_then(|p| {
        if p == ":memory:" {
            return None;
        }
        let db = PathBuf::from(p);
        Some(
            db.parent()?
                .join("firmware")
                .join(format!("{app_version}.zip")),
        )
    });
    if let Some(bundle) = path.as_deref().and_then(cached_release) {
        return Some(bundle);
    }
    let row = conn
        .query_row(
            "SELECT version,sha256,source_commit,image FROM sensor_installers WHERE version=?",
            [&app_version],
            |row| {
                Ok(super::firmware_kit::FactoryImage {
                    version: row.get(0)?,
                    sha256: row.get(1)?,
                    source_commit: row.get(2)?,
                    image: row.get(3)?,
                })
            },
        )
        .optional()
        .ok()
        .flatten()?;
    Some(row)
}

pub(super) fn upload(
    conn: &Connection,
    data: &[u8],
    installer: bool,
) -> Result<Response, Box<dyn Error>> {
    if installer {
        if data.len() > MAX_KIT {
            return Ok(json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Комплект превышает 16 МиБ",
            ));
        }
        let kit = match super::firmware_kit::read_kit(data) {
            Ok(kit) => kit,
            Err(err) => {
                return Ok(json_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("Неверный комплект: {err}"),
                ))
            }
        };
        let old: Option<(i64, String)> = conn
            .query_row(
                "SELECT id,sha256 FROM sensor_installers WHERE version=?",
                [&kit.version],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((id, sha)) = old {
            return if sha == kit.sha256 {
                Ok(Json(json!({"id":id,"version":kit.version})).into_response())
            } else {
                Ok(json_error(
                    StatusCode::CONFLICT,
                    "Эта версия уже загружена. Используйте комплект с новым номером версии.",
                ))
            };
        }
        let stamp = now_stamp(conn)?;
        let id = conn.query_row(
            "INSERT INTO sensor_installers(version,sha256,source_commit,image,created_at) VALUES(?,?,?,?,?) RETURNING id",
            params![kit.version, kit.sha256, kit.source_commit, kit.image, stamp],
            |row| row.get::<_, i64>(0),
        )?;
        return Ok(Json(json!({"id":id,"version":kit.version})).into_response());
    }

    let version = match super::firmware_kit::app_version(data) {
        Ok(version) => version,
        Err(err) => return Ok(json_error(StatusCode::UNPROCESSABLE_ENTITY, err)),
    };
    let sha = sha256(data);
    if version == env!("CARGO_PKG_VERSION") {
        if let Some(bundle) = cached_factory(conn) {
            let esp = bundle
                .image
                .get(super::firmware_kit::APP_OFFSET..)
                .ok_or("invalid cached firmware image")?;
            if sha256(esp) != sha {
                return Ok(json_error(
                    StatusCode::CONFLICT,
                    "Этот номер уже использует прошивка из комплекта панели",
                ));
            }
        }
    }
    let stamp = now_stamp(conn)?;
    let inserted = conn.execute(
        "INSERT INTO sensor_firmware(version,model,sha256,image,created_at) VALUES(?, 'c3-sht40-v1', ?, ?, ?)",
        params![version, sha, data, stamp],
    );
    match inserted {
        Ok(_) => {
            let id = conn.last_insert_rowid();
            Ok(Json(json!({"id":id,"version":version})).into_response())
        }
        Err(err)
            if matches!(
                err.sqlite_error_code(),
                Some(rusqlite::ErrorCode::ConstraintViolation)
            ) =>
        {
            Ok(json_error(StatusCode::CONFLICT, "Эта версия уже загружена"))
        }
        Err(err) => Err(Box::new(err)),
    }
}

pub(super) fn bundled(
    conn: &Connection,
    requested: Option<(&str, &str)>,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    if let Some((_, target)) = requested {
        let Some(name) = target.strip_suffix(".bin") else {
            return Ok(error(StatusCode::NOT_FOUND, "Not Found"));
        };
        if !matches!(name, "esp32-c3" | "esp32-c3-factory") {
            return Ok(invalid(vec![
                json!({"type":"literal_error","loc":["path","target"],"msg":"Input should be 'esp32-c3' or 'esp32-c3-factory'","input":name,"ctx":{"expected":"'esp32-c3' or 'esp32-c3-factory'"}}),
            ]));
        }
    }
    let Some(factory) = cached_factory(conn) else {
        if requested.is_some() {
            return Ok(error(
                StatusCode::NOT_FOUND,
                "Прошивка этой версии недоступна",
            ));
        }
        return Ok(Json(Value::Null).into_response());
    };
    let esp = factory
        .image
        .get(super::firmware_kit::APP_OFFSET..)
        .ok_or("invalid bundled firmware image")?;
    if let Some((version, target)) = requested {
        if version != factory.version {
            return Ok(json_error(
                StatusCode::NOT_FOUND,
                "Прошивка этой версии недоступна",
            ));
        }
        let (image, filename_target) = match target {
            "esp32-c3.bin" => (esp, "esp32-c3"),
            "esp32-c3-factory.bin" => (factory.image.as_slice(), "esp32-c3-factory"),
            _ => {
                return Ok(json_error(
                    StatusCode::NOT_FOUND,
                    "Прошивка этой версии недоступна",
                ))
            }
        };
        let disposition = format!(
            "attachment; filename=\"termokontur-{filename_target}-{}.bin\"",
            factory.version
        );
        return Ok((
            [
                (header::CONTENT_TYPE, "application/octet-stream"),
                (header::CONTENT_DISPOSITION, disposition.as_str()),
            ],
            Body::from(image.to_vec()),
        )
            .into_response());
    }
    Ok(Json(json!({
        "version": factory.version,
        "factory": {"sha256": factory.sha256, "size": factory.image.len()},
        "esp32": {"sha256": sha256(esp), "size": esp.len()},
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn empty_bundle_is_null_and_invalid_upload_is_rejected() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../../termokontur/schema_v1.sql"))
            .unwrap();
        let response = bundled(&conn, None).unwrap();
        assert_eq!(to_bytes(response.into_body(), 1024).await.unwrap(), "null");
        assert_eq!(
            upload(&conn, b"bad", false).unwrap().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            upload(&conn, b"bad", true).unwrap().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    #[tokio::test]
    async fn stored_bundle_metadata_and_images_match_contract() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../../termokontur/schema_v1.sql"))
            .unwrap();
        let image = vec![0x5a; super::super::firmware_kit::APP_OFFSET + 256];
        conn.execute(
            "INSERT INTO sensor_installers(version,sha256,source_commit,image,created_at) VALUES(?,?,?,?,?)",
            rusqlite::params![env!("CARGO_PKG_VERSION"), "factory-sha", "commit", image, "2026-01-01"],
        ).unwrap();
        let metadata = bundled(&conn, None).unwrap();
        let body = to_bytes(metadata.into_body(), 4096).await.unwrap();
        let data: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(data["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(data["factory"]["sha256"], "factory-sha");
        assert_eq!(data["factory"]["size"], image.len());
        let response = bundled(
            &conn,
            Some((env!("CARGO_PKG_VERSION"), "esp32-c3-factory.bin")),
        )
        .unwrap();
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/octet-stream"
        );
        assert_eq!(
            to_bytes(response.into_body(), image.len() + 1)
                .await
                .unwrap()
                .as_ref(),
            image.as_slice()
        );
        assert_eq!(
            bundled(&conn, Some(("old", "esp32-c3.bin")))
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }
}
