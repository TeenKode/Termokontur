//! Bounded validation of ESP32-C3 factory firmware ZIP kits.
use ring::digest::{digest, SHA256};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    io::{Cursor, Read},
};

const MAX_FIRMWARE: usize = 0x1c0000;
const MAX_FACTORY: usize = APP_OFFSET + MAX_FIRMWARE;
const MAX_MANIFEST: usize = 65_536;
pub(crate) const APP_OFFSET: usize = 0x20000;

#[derive(Debug)]
pub(crate) struct FactoryImage {
    pub(crate) version: String,
    pub(crate) sha256: String,
    pub(crate) source_commit: String,
    pub(crate) image: Vec<u8>,
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    hex(digest(&SHA256, bytes).as_ref())
}

fn app_fields(version: &str) -> Option<[u32; 3]> {
    let parts: Vec<_> = version.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let mut values = [0; 3];
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        values[idx] = part.parse().ok()?;
    }
    Some(values)
}

pub(crate) fn app_version(image: &[u8]) -> Result<String, String> {
    if image.len() < 256 || image.len() > MAX_FIRMWARE || image.first() != Some(&0xe9) {
        return Err("Неверный формат или размер прошивки".to_owned());
    }
    if u16::from_le_bytes([image[12], image[13]]) != 5
        || u32::from_le_bytes(image[32..36].try_into().unwrap()) != 0xabcd5432
    {
        return Err("Выберите прошивку для ESP32-C3".to_owned());
    }
    let version_raw = &image[48..80];
    let version_end = version_raw
        .iter()
        .position(|b| *b == 0)
        .unwrap_or(version_raw.len());
    let version = String::from_utf8_lossy(&version_raw[..version_end]).into_owned();
    let project_raw = &image[80..112];
    let project_end = project_raw
        .iter()
        .position(|b| *b == 0)
        .unwrap_or(project_raw.len());
    if app_fields(&version).is_none() || &project_raw[..project_end] != b"termokontur-sensor" {
        return Err("Прошивка не подходит: проверьте проект и версию".to_owned());
    }
    Ok(version)
}

fn archive_error() -> String {
    "ZIP повреждён, зашифрован или использует неподдерживаемое сжатие".to_owned()
}

fn bounded_entry<R: Read>(reader: R, limit: usize, name: &str) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| archive_error())?;
    if bytes.len() > limit {
        return Err(format!("Файл {name} слишком большой"));
    }
    Ok(bytes)
}

pub(crate) fn read_kit(data: &[u8]) -> Result<FactoryImage, String> {
    let cursor = Cursor::new(data);
    let mut archive = zip::ZipArchive::new(cursor).map_err(|_| archive_error())?;
    // zip indexes entries by name, so its public iterator may already have
    // collapsed duplicates. Count the original central directory records.
    let mut records = data
        .get(archive.central_directory_start() as usize..)
        .ok_or_else(archive_error)?;
    let mut count = 0;
    while records.starts_with(b"PK\x01\x02") {
        let header = records.get(..46).ok_or_else(archive_error)?;
        let extra: usize = [28, 30, 32]
            .iter()
            .map(|&i| u16::from_le_bytes([header[i], header[i + 1]]) as usize)
            .sum();
        records = records.get(46 + extra..).ok_or_else(archive_error)?;
        count += 1;
    }
    if count != archive.len() {
        return Err("ZIP повреждён: неверные пути или повторяющиеся файлы".into());
    }
    let mut names = std::collections::HashSet::new();
    let mut manifest_index = None;
    let mut factory_index = None;
    for index in 0..archive.len() {
        let file = archive.by_index(index).map_err(|_| archive_error())?;
        let name = file.name().to_owned();
        if !names.insert(name.clone())
            || name.starts_with('/')
            || name.split('/').any(|part| part == "..")
        {
            return Err("ZIP повреждён: неверные пути или повторяющиеся файлы".to_owned());
        }
        if name == "manifest.json" {
            manifest_index = Some(index);
        }
        if name == "factory.bin" {
            factory_index = Some(index);
        }
    }
    let manifest_index = manifest_index.ok_or_else(|| "'manifest.json'".to_owned())?;
    let manifest_file = archive
        .by_index(manifest_index)
        .map_err(|_| archive_error())?;
    if manifest_file.size() > MAX_MANIFEST as u64 {
        return Err("Манифест комплекта слишком большой".to_owned());
    }
    let manifest_bytes = bounded_entry(manifest_file, MAX_MANIFEST, "manifest.json")?;
    let manifest: Value = serde_json::from_slice(&manifest_bytes)
        .map_err(|_| "Манифест комплекта повреждён".to_owned())?;
    let factory_index = factory_index.ok_or_else(|| "'factory.bin'".to_owned())?;
    let factory_file = archive
        .by_index(factory_index)
        .map_err(|_| archive_error())?;
    if factory_file.size() > MAX_FACTORY as u64 {
        return Err("Файл factory.bin слишком большой".to_owned());
    }
    let image = bounded_entry(factory_file, MAX_FACTORY, "factory.bin")?;
    let sha = sha256(&image);
    let file_entry = manifest.get("files").and_then(|v| v.get("factory.bin"));
    let expected_size = file_entry
        .and_then(|v| v.get("size"))
        .and_then(Value::as_u64);
    let expected_sha = file_entry
        .and_then(|v| v.get("sha256"))
        .and_then(Value::as_str);
    if expected_size != Some(image.len() as u64) || expected_sha != Some(sha.as_str()) {
        return Err("Комплект повреждён: проверка factory.bin не пройдена".to_owned());
    }
    if image.len() < APP_OFFSET + 256
        || image[0] != 0xe9
        || u16::from_le_bytes([image[12], image[13]]) != 5
    {
        return Err("Нужен заводской образ ESP32-C3".to_owned());
    }
    let version = app_version(&image[APP_OFFSET..])?;
    if manifest.get("version").and_then(Value::as_str) != Some(version.as_str()) {
        return Err("Версия образа не совпадает с манифестом".to_owned());
    }
    let version_numbers = app_fields(&version).expect("app_version validates the version");
    if version_numbers < [0, 1, 4] {
        return Err("Нужна прошивка 0.1.4 или новее с USB-настройкой".to_owned());
    }
    if image[0x9000..0xf000].iter().any(|byte| *byte != 0xff) {
        return Err("Комплект содержит чужие настройки. Загрузите чистую сборку.".to_owned());
    }
    let mut partitions: BTreeMap<String, (u8, u8, u32, u32)> = BTreeMap::new();
    for pos in (0x8000..0x9000 - 31).step_by(32) {
        let magic = u16::from_le_bytes([image[pos], image[pos + 1]]);
        if magic != 0x50aa {
            break;
        }
        let kind = image[pos + 2];
        let subtype = image[pos + 3];
        let offset = u32::from_le_bytes(image[pos + 4..pos + 8].try_into().unwrap());
        let size = u32::from_le_bytes(image[pos + 8..pos + 12].try_into().unwrap());
        let raw_name = &image[pos + 12..pos + 28];
        let end = raw_name
            .iter()
            .position(|b| *b == 0)
            .unwrap_or(raw_name.len());
        let name = std::str::from_utf8(&raw_name[..end])
            .map_err(|_| "Неподдерживаемая разметка памяти".to_owned())?
            .to_owned();
        partitions.insert(name, (kind, subtype, offset, size));
    }
    let mut expected = BTreeMap::from([
        ("nvs".to_owned(), (1, 2, 0x9000, 0x6000)),
        ("otadata".to_owned(), (1, 0, 0xf000, 0x2000)),
        ("phy_init".to_owned(), (1, 1, 0x11000, 0x1000)),
        ("ota_0".to_owned(), (0, 16, 0x20000, 0x1c0000)),
        ("ota_1".to_owned(), (0, 17, 0x1e0000, 0x1c0000)),
        ("datalog".to_owned(), (1, 64, 0x3a0000, 0x60000)),
    ]);
    if version_numbers >= [1, 1, 5] {
        expected.insert("factory_setup".to_owned(), (1, 65, 0x12000, 0x4000));
    }
    if partitions != expected {
        return Err("Неподдерживаемая разметка памяти".to_owned());
    }
    if image[0x12000..0x16000].iter().any(|byte| *byte != 0xff) {
        return Err("Заводской комплект содержит персональные настройки".to_owned());
    }
    let commit = manifest
        .get("source_commit")
        .and_then(Value::as_str)
        .unwrap_or("");
    if commit.len() != 40
        || !commit
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err("В комплекте неверно указан исходный коммит".to_owned());
    }
    Ok(FactoryImage {
        version,
        sha256: sha,
        source_commit: commit.to_owned(),
        image,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn app(version: &str) -> Vec<u8> {
        let mut image = vec![0xff; 256];
        image[0] = 0xe9;
        image[12..14].copy_from_slice(&5u16.to_le_bytes());
        image[32..36].copy_from_slice(&0xabcd5432u32.to_le_bytes());
        image[48..80].fill(0);
        image[48..48 + version.len()].copy_from_slice(version.as_bytes());
        image[80..112].fill(0);
        image[80..98].copy_from_slice(b"termokontur-sensor");
        image
    }

    fn kit(version: &str) -> Vec<u8> {
        let mut image = vec![0xff; 0x21000];
        image[0] = 0xe9;
        image[12..14].copy_from_slice(&5u16.to_le_bytes());
        let firmware = app(version);
        image[APP_OFFSET..APP_OFFSET + firmware.len()].copy_from_slice(&firmware);
        let mut entries = vec![
            ("nvs", 1u8, 2u8, 0x9000u32, 0x6000u32),
            ("otadata", 1, 0, 0xf000, 0x2000),
            ("phy_init", 1, 1, 0x11000, 0x1000),
            ("ota_0", 0, 16, 0x20000, 0x1c0000),
            ("ota_1", 0, 17, 0x1e0000, 0x1c0000),
            ("datalog", 1, 64, 0x3a0000, 0x60000),
        ];
        if app_fields(version).unwrap() >= [1, 1, 5] {
            entries.push(("factory_setup", 1, 65, 0x12000, 0x4000));
        }
        for (index, (name, kind, subtype, offset, size)) in entries.iter().enumerate() {
            let pos = 0x8000 + index * 32;
            image[pos..pos + 2].copy_from_slice(&0x50aau16.to_le_bytes());
            image[pos + 2] = *kind;
            image[pos + 3] = *subtype;
            image[pos + 4..pos + 8].copy_from_slice(&offset.to_le_bytes());
            image[pos + 8..pos + 12].copy_from_slice(&size.to_le_bytes());
            image[pos + 12..pos + 28].fill(0);
            image[pos + 12..pos + 12 + name.len()].copy_from_slice(name.as_bytes());
        }
        let manifest = serde_json::json!({"version":version,"source_commit":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "files":{"factory.bin":{"size":image.len(),"sha256":sha256(&image)}}});
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        writer.start_file("factory.bin", options).unwrap();
        writer.write_all(&image).unwrap();
        writer.start_file("manifest.json", options).unwrap();
        writer
            .write_all(serde_json::to_string(&manifest).unwrap().as_bytes())
            .unwrap();
        writer.finish().unwrap().into_inner()
    }

    #[tokio::test]
    async fn local_bundle_ota_reaches_sync_and_app_only_download() {
        use axum::{
            body::{to_bytes, Body},
            http::{header, Request, StatusCode},
        };
        use tower::ServiceExt;
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("fixture.sqlite3");
        crate::db_init::initialize(&db).unwrap();
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("INSERT INTO admin_account(id,salt,password_hash) VALUES(1,'stub','stub');
            INSERT INTO rooms(id,building,name,created_at) VALUES(1,'A','101','2026-01-01T00:00:00+00:00')").unwrap();
        conn.execute("INSERT INTO sensor_devices(id,name,room_id,enrollment_until,token_hash,config,created_at)
            VALUES('s','sensor',1,0,?,json_object('version',1),'2026-01-01T00:00:00+00:00')",
            [crate::sensor_write::digest("fixture")]).unwrap();
        let secret = "local-test-key-for-a-disposable-database";
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let auth = crate::auth::sign_admin_cookie(&conn, secret, now).unwrap();
        let app = crate::offline_http::build_live_router(db.clone(), secret, None);
        let version = env!("CARGO_PKG_VERSION");
        let ota = |v: &str| {
            Request::put(format!("/api/sensors/devices/s/ota?bundled_version={v}"))
                .header(header::COOKIE, format!("tk_session={auth}"))
                .body(Body::empty())
                .unwrap()
        };
        assert_eq!(
            app.clone().oneshot(ota(version)).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        let dir = temp.path().join("firmware");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join(format!("{version}.zip"));
        std::fs::write(&path, b"incomplete").unwrap();
        assert!(super::super::firmware_store::cached_release(&path).is_none());
        std::fs::write(&path, kit(version)).unwrap();
        let bundle = super::super::firmware_store::cached_release(&path).unwrap();
        let ready = super::super::net_ops::firmware_ready(&bundle);
        assert_eq!(ready["status"], "ready");
        let expected = &bundle.image[APP_OFFSET..];
        assert_eq!(
            app.clone().oneshot(ota("0.0.1")).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            app.clone().oneshot(ota(version)).await.unwrap().status(),
            StatusCode::OK
        );
        let payload = serde_json::json!({"model":"c3-sht40-v1","firmware":"1.0.0","records":[],
            "next_seq":1,"lost":0,"rssi":-60,"battery_mv":3300,"config_version":0,"boots":1});
        let req = Request::post("/api/sensors/devices/s/sync")
            .header(header::AUTHORIZATION, "Bearer fixture")
            .body(Body::from(payload.to_string()))
            .unwrap();
        let response = app.clone().oneshot(req).await.unwrap();
        let data: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(data["ota"]["sha256"], sha256(expected), "{data}");
        let id = data["ota"]["id"].as_i64().unwrap();
        let req = Request::get(format!("/api/sensors/devices/s/firmware/{id}"))
            .header(header::AUTHORIZATION, "Bearer fixture")
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(response.into_body(), expected.len())
                .await
                .unwrap()
                .as_ref(),
            expected
        );
        conn.execute("UPDATE sensor_firmware SET sha256='other'", [])
            .unwrap();
        assert_eq!(
            app.oneshot(ota(version)).await.unwrap().status(),
            StatusCode::CONFLICT
        );
    }

    #[test]
    fn reads_app_version_and_rejects_other_project() {
        assert_eq!(app_version(&app("1.2.3")).unwrap(), "1.2.3");
        let mut image = app("1.2.3");
        image[80] = b'x';
        assert!(app_version(&image).is_err());
        assert!(app_version(&[0xe9; 255]).is_err());
    }

    #[test]
    fn rejects_invalid_zip_and_duplicate_entries() {
        assert!(read_kit(b"not zip").is_err());
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        use std::io::Write;
        writer.start_file("manifest.json", options).unwrap();
        writer.write_all(b"{}").unwrap();
        assert!(writer.start_file("manifest.json", options).is_err());
    }

    #[test]
    fn validates_factory_layout_and_manifest() {
        let parsed = read_kit(&kit("0.1.4")).unwrap();
        assert_eq!(parsed.version, "0.1.4");
        assert_eq!(parsed.source_commit, "a".repeat(40));
        assert_eq!(parsed.sha256, sha256(&parsed.image));
        assert!(read_kit(&kit("0.1.3")).unwrap_err().contains("0.1.4"));
    }
}
