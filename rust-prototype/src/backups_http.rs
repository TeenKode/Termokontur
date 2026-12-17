use axum::{
    body::Body,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
};
use rusqlite::{backup::Backup, params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::{
    error::Error,
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
    time::Duration,
};

const REQUIRED_TABLES: &[&str] = &["rooms", "readings", "settings", "admin_account", "max_bindings"];
const MAX_IMPORT_BYTES: u64 = 1_073_741_824;

fn backup_dir(db_path: &Path) -> io::Result<PathBuf> {
    let parent = db_path.parent().unwrap_or_else(|| Path::new("."));
    let folder = parent.join("backups");
    fs::create_dir_all(&folder)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700))?;
    }
    Ok(folder)
}

fn generate_filename(kind: &str) -> Result<String, Box<dyn Error + Send + Sync>> {
    if !matches!(kind, "manual" | "auto" | "import" | "pre-restore") {
        return Err("Недопустимый тип резервной копии".into());
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let iso = super::updates_http::unix_to_iso(now);
    let stamp = iso.chars().filter(|&c| c != '-' && c != ':' && c != '+').take(15).collect::<String>() + "Z";
    let hex = crate::auth::random_hex(6)?;
    Ok(format!("termokontur-{kind}-{stamp}-{hex}.sqlite3"))
}

fn json_error(status: StatusCode, detail: impl Into<String>) -> Response {
    (status, axum::Json(json!({"detail": detail.into()}))).into_response()
}

fn is_valid_backup_name(name: &str) -> bool {
    if !name.ends_with(".sqlite3") {
        return false;
    }
    if let Some(rest) = name.strip_prefix("pre-update-") {
        let Some(stem) = rest.strip_suffix(".sqlite3") else {
            return false;
        };
        let Some((stamp, sha)) = stem.split_once('-') else {
            return false;
        };
        return stamp.len() == 16
            && stamp
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b'T' || b == b'Z')
            && sha.len() == 40
            && sha
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    }
    let valid_prefixes = [
        "termokontur-manual-",
        "termokontur-auto-",
        "termokontur-import-",
        "termokontur-pre-restore-",
    ];
    valid_prefixes.iter().any(|p| name.starts_with(p))
}

fn validate_backup_path(db_path: &Path, name: &str) -> Result<PathBuf, (StatusCode, &'static str)> {
    if !is_valid_backup_name(name) {
        return Err((StatusCode::NOT_FOUND, "Недопустимое имя резервной копии"));
    }
    let root = match backup_dir(db_path) {
        Ok(r) => r,
        Err(_) => return Err((StatusCode::NOT_FOUND, "Резервная копия не найдена")),
    };
    let root = match root.canonicalize() {
        Ok(r) => r,
        Err(_) => return Err((StatusCode::NOT_FOUND, "Резервная копия не найдена")),
    };
    let target = root.join(name);
    if target.is_symlink() {
        return Err((StatusCode::NOT_FOUND, "Резервная копия не найдена"));
    }
    let canonical_target = match target.canonicalize() {
        Ok(t) => t,
        Err(_) => return Err((StatusCode::NOT_FOUND, "Резервная копия не найдена")),
    };
    if !canonical_target.starts_with(&root) || !canonical_target.is_file() {
        return Err((StatusCode::NOT_FOUND, "Резервная копия не найдена"));
    }
    Ok(canonical_target)
}

fn copy_conn_to_file(src: &Connection, dest: &Path) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(dest)?;
    let result = (|| -> Result<(), Box<dyn Error + Send + Sync>> {
        let mut dst = Connection::open_with_flags(dest, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        dst.busy_timeout(Duration::from_secs(30))?;
        Backup::new(src, &mut dst)?.run_to_completion(1024, Duration::ZERO, None)?;
        dst.pragma_update(None, "journal_mode", "DELETE")?;
        Ok(())
    })();
    if let Err(err) = result {
        let _ = fs::remove_file(dest);
        return Err(err);
    }
    Ok(())
}

fn copy_database(source: &Path, dest: &Path) -> Result<(), Box<dyn Error + Send + Sync>> {
    let src = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    src.busy_timeout(Duration::from_secs(30))?;
    copy_conn_to_file(&src, dest)
}

fn overwrite_database(source: &Path, dest: &Path) -> Result<(), Box<dyn Error + Send + Sync>> {
    let src = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    src.busy_timeout(Duration::from_secs(30))?;
    let mut dst = Connection::open_with_flags(dest, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    dst.busy_timeout(Duration::from_secs(30))?;
    Backup::new(&src, &mut dst)?.run_to_completion(1024, Duration::ZERO, None)?;
    Ok(())
}

struct TempDbCleanup(PathBuf);

impl Drop for TempDbCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        if let Some(s) = self.0.to_str() {
            let _ = fs::remove_file(format!("{s}-wal"));
            let _ = fs::remove_file(format!("{s}-shm"));
        }
    }
}

pub(crate) fn prune_max_delivery(conn: &Connection, days: i64) -> rusqlite::Result<()> {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let cutoff = super::updates_http::unix_to_iso(now_secs - days * 86400);
    let history_cutoff = super::updates_http::unix_to_iso(now_secs - 180 * 86400);
    conn.execute(
        "DELETE FROM max_outbox WHERE delivered_at IS NOT NULL AND delivered_at < ?1",
        params![cutoff],
    )?;
    conn.execute(
        "DELETE FROM max_inbox WHERE state='complete' AND updated_at < ?1
         AND NOT EXISTS (SELECT 1 FROM max_outbox WHERE max_outbox.event_id=max_inbox.event_id)",
        params![cutoff],
    )?;
    conn.execute(
        "DELETE FROM max_outbox WHERE event_id IN (SELECT event_id FROM max_delivery_failures WHERE failed_at < ?1)",
        params![history_cutoff],
    )?;
    conn.execute(
        "DELETE FROM notification_batches WHERE created_at < ?1",
        params![history_cutoff],
    )?;
    Ok(())
}

pub(super) fn inspect(path: &Path) -> Result<(), String> {
    let metadata = fs::metadata(path).map_err(|_| "Невозможно прочитать SQLite-файл")?;
    if metadata.len() < 4096 {
        return Err("Файл слишком мал для резервной копии SQLite".into());
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| "Невозможно прочитать SQLite-файл")?;
    conn.busy_timeout(Duration::from_secs(5)).map_err(|_| "Невозможно прочитать SQLite-файл")?;
    conn.execute_batch("PRAGMA trusted_schema=OFF").map_err(|_| "Невозможно прочитать SQLite-файл")?;

    let quick_check: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))
        .map_err(|_| "Невозможно прочитать SQLite-файл")?;
    if quick_check != "ok" {
        return Err("Резервная копия повреждена".into());
    }

    let mut stmt = conn.prepare("SELECT name, type FROM sqlite_master").map_err(|_| "Невозможно прочитать SQLite-файл")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }).map_err(|_| "Невозможно прочитать SQLite-файл")?;

    let mut tables = std::collections::HashSet::new();
    let mut has_unsupported = false;
    for row in rows {
        let (name, kind) = row.map_err(|_| "Невозможно прочитать SQLite-файл")?;
        if kind == "table" {
            tables.insert(name);
        } else if kind == "trigger" || kind == "view" {
            has_unsupported = true;
        }
    }

    for req in REQUIRED_TABLES {
        if !tables.contains(*req) {
            return Err("Файл не является резервной копией Термоконтура".into());
        }
    }

    if has_unsupported {
        return Err("Файл содержит неподдерживаемые объекты SQLite".into());
    }

    let admin_exists: bool = conn.query_row("SELECT 1 FROM admin_account WHERE id=1", [], |_| Ok(true))
        .optional().map_err(|_| "Невозможно прочитать SQLite-файл")?.unwrap_or(false);
    if !admin_exists {
        return Err("Резервная копия не содержит учётную запись администратора".into());
    }

    Ok(())
}

fn publish_backup(db_path: &Path, dest: &Path, validate: bool) -> Result<(), Box<dyn Error + Send + Sync>> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp_name = format!(".backup-{}.sqlite3", crate::auth::random_hex(6)?);
    let tmp_path = parent.join(tmp_name);
    let _ = fs::remove_file(&tmp_path);
    copy_database(db_path, &tmp_path)?;
    if validate {
        if let Err(e) = inspect(&tmp_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(e.into());
        }
    }
    if let Err(e) = fs::rename(&tmp_path, dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e.into());
    }
    Ok(())
}

pub(crate) fn create_update_backup(
    db_path: &Path,
    target_path: &Path,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let parent = target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(parent)?;
    if !parent.is_dir() {
        return Err("Родительский путь резервной копии не является каталогом".into());
    }
    #[cfg(unix)]
    if fs::symlink_metadata(target_path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err("Целевой путь резервной копии не должен быть символической ссылкой".into());
    }
    let _guard = crate::write_gate::exclusive(db_path, true)?;
    publish_backup(db_path, target_path, false)?;
    Ok(())
}

pub(super) fn list(db_path: &Path) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let folder = match backup_dir(db_path) {
        Ok(f) => f,
        Err(_) => return Ok(axum::Json(json!([])).into_response()),
    };
    let mut entries = Vec::new();
    if let Ok(read_dir) = fs::read_dir(folder) {
        for entry in read_dir.flatten() {
            let path = entry.path();
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if is_valid_backup_name(name) {
                    if let Ok(meta) = path.metadata() {
                        let size = meta.len();
                        let created_at = meta.modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| super::updates_http::unix_to_iso(d.as_secs() as i64))
                            .unwrap_or_else(|| "1970-01-01T00:00:00+00:00".to_string());
                        entries.json_push_or_similar(json!({
                            "name": name,
                            "size": size,
                            "created_at": created_at
                        }));
                    }
                }
            }
        }
    }
    entries.sort_by(|a, b| {
        b.get("created_at").and_then(Value::as_str).unwrap_or("")
            .cmp(a.get("created_at").and_then(Value::as_str).unwrap_or(""))
    });
    Ok(axum::Json(entries).into_response())
}

trait JsonPush {
    fn json_push_or_similar(&mut self, val: Value);
}
impl JsonPush for Vec<Value> {
    fn json_push_or_similar(&mut self, val: Value) {
        self.push(val);
    }
}

pub(super) fn create(db_path: &Path) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let folder = backup_dir(db_path)?;
    let filename = generate_filename("manual")?;
    let dest = folder.join(&filename);
    publish_backup(db_path, &dest, true)?;
    let meta = fs::metadata(&dest)?;
    let created_at = meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| super::updates_http::unix_to_iso(d.as_secs() as i64))
        .unwrap_or_else(|| "1970-01-01T00:00:00+00:00".to_string());
    Ok(axum::Json(json!({
        "name": filename,
        "size": meta.len(),
        "created_at": created_at
    })).into_response())
}

pub(super) fn download(db_path: &Path, name: &str) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let path = match validate_backup_path(db_path, name) {
        Ok(p) => p,
        Err((code, msg)) => {
            return Ok(super::error(code, msg));
        }
    };
    let bytes = fs::read(&path)?;
    let mut response = Body::from(bytes).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, header::HeaderValue::from_static("application/octet-stream"));
    let disp = format!("attachment; filename=\"{name}\"");
    if let Ok(val) = header::HeaderValue::from_str(&disp) {
        headers.insert(header::CONTENT_DISPOSITION, val);
    }
    headers.insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    Ok(response)
}

pub(super) fn remove(db_path: &Path, name: &str) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let path = match validate_backup_path(db_path, name) {
        Ok(p) => p,
        Err((code, msg)) => {
            return Ok(super::error(code, msg));
        }
    };
    fs::remove_file(path)?;
    Ok(axum::Json(json!({"ok": true})).into_response())
}

pub(super) fn import_backup(db_path: &Path, body: &[u8]) -> Result<Response, Box<dyn Error + Send + Sync>> {
    if body.len() as u64 > MAX_IMPORT_BYTES {
        let limit_str = "Максимальный размер загружаемой копии — 1 073 741 824 байт".to_string();
        return Ok((StatusCode::PAYLOAD_TOO_LARGE, limit_str).into_response());
    }
    let folder = backup_dir(db_path)?;
    let tmp_name = format!("tmp-{}.sqlite3", crate::auth::random_hex(6)?);
    let tmp_path = folder.join(tmp_name);
    let _ = fs::remove_file(&tmp_path);
    fs::write(&tmp_path, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }

    if let Err(err) = inspect(&tmp_path) {
        let _ = fs::remove_file(&tmp_path);
        return Ok((StatusCode::UNPROCESSABLE_ENTITY, err).into_response());
    }

    let filename = generate_filename("import")?;
    let dest = folder.join(&filename);
    if fs::rename(&tmp_path, &dest).is_err() {
        let _ = fs::remove_file(&tmp_path);
        return Ok((StatusCode::UNPROCESSABLE_ENTITY, "Невозможно сохранить резервную копию").into_response());
    }
    let size = body.len();
    Ok(axum::Json(json!({
        "name": filename,
        "size": size
    })).into_response())
}

pub(super) fn restore(db_path: &Path, input: &serde_json::Value) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let Some(name) = input.get("name").and_then(Value::as_str) else {
        return Ok(json_error(StatusCode::UNPROCESSABLE_ENTITY, "Отсутствует имя резервной копии"));
    };
    let Some(password) = input.get("password").and_then(Value::as_str) else {
        return Ok(json_error(StatusCode::UNPROCESSABLE_ENTITY, "Отсутствует пароль"));
    };

    let current_epoch = {
        let live = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        live.busy_timeout(Duration::from_secs(30))?;
        if !crate::auth::verify_password(&live, "", password).unwrap_or(false) {
            return Ok(json_error(StatusCode::FORBIDDEN, "Неверный пароль администратора"));
        }
        live.query_row("SELECT session_epoch FROM admin_account WHERE id=1", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
    };

    let source_path = match validate_backup_path(db_path, name) {
        Ok(p) => p,
        Err(_) => return Ok(json_error(StatusCode::UNPROCESSABLE_ENTITY, "Резервная копия не найдена")),
    };
    if let Err(msg) = inspect(&source_path) {
        return Ok(json_error(StatusCode::UNPROCESSABLE_ENTITY, msg));
    }

    let folder = backup_dir(db_path)?;
    let staged_path = folder.join(format!(".restore-{}.sqlite3", crate::auth::random_hex(6)?));
    let _cleanup = TempDbCleanup(staged_path.clone());
    copy_database(&source_path, &staged_path)?;

    if crate::db_init::initialize(&staged_path).is_err() {
        return Ok(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Не удалось обновить схему резервной копии",
        ));
    }
    if let Err(msg) = inspect(&staged_path) {
        return Ok(json_error(StatusCode::UNPROCESSABLE_ENTITY, msg));
    }

    {
        let staged_conn = Connection::open_with_flags(&staged_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        staged_conn.busy_timeout(Duration::from_secs(30))?;
        staged_conn.execute(
            "UPDATE admin_account SET session_epoch=MAX(session_epoch, ?1)+1 WHERE id=1",
            params![current_epoch],
        )?;
        staged_conn.execute("UPDATE sensor_devices SET restore_pending=1 WHERE token_hash IS NOT NULL", [])?;
        staged_conn.execute(
            "UPDATE sensor_devices SET config_restore_pending=1 WHERE hardware_id IS NOT NULL",
            [],
        )?;
        let _ = staged_conn.execute("DELETE FROM sensor_boot_debug", []);
    }

    let safety_name = generate_filename("pre-restore")?;
    let safety_path = folder.join(&safety_name);
    if let Err(e) = publish_backup(db_path, &safety_path, false) {
        return Ok(json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()));
    }

    if let Err(e) = overwrite_database(&staged_path, db_path) {
        let _ = fs::remove_file(&safety_path);
        return Ok(json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()));
    }

    let mut response = axum::Json(json!({
        "restored": name,
        "safety_backup": safety_name,
        "relogin_required": true
    }))
    .into_response();

    let cookie_val = "tk_session=; Max-Age=0; Path=/; SameSite=Strict";
    if let Ok(val) = header::HeaderValue::from_str(cookie_val) {
        response.headers_mut().insert(header::SET_COOKIE, val);
    }
    Ok(response)
}

pub(super) fn prune(db_path: &Path, input: &serde_json::Value) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let Some(password) = input.get("password").and_then(Value::as_str) else {
        return Ok(json_error(StatusCode::UNPROCESSABLE_ENTITY, "Отсутствует пароль"));
    };

    let retention_days: i64 = {
        let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::from_secs(30))?;
        if !crate::auth::verify_password(&conn, "", password).unwrap_or(false) {
            return Ok(json_error(StatusCode::FORBIDDEN, "Неверный пароль администратора"));
        }
        conn.query_row(
            "SELECT value FROM settings WHERE key='retention_days'",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap_or_else(|_| "0".to_string())
        .parse()
        .unwrap_or(0)
    };
    if retention_days == 0 {
        return Ok(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "В настройках отключено удаление старых измерений",
        ));
    }
    if !(30..=3650).contains(&retention_days) {
        return Ok(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Недопустимый срок хранения",
        ));
    }

    let folder = backup_dir(db_path)?;
    let snapshot_name = generate_filename("manual")?;
    let snapshot_path = folder.join(&snapshot_name);
    if let Err(e) = publish_backup(db_path, &snapshot_path, true) {
        return Ok(json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()));
    }

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    let cutoff_secs = now_secs - retention_days * 86400;
    let cutoff_iso = super::updates_http::unix_to_iso(cutoff_secs);

    let mut write_conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    write_conn.busy_timeout(Duration::from_secs(30))?;
    let tx = write_conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let deleted_readings = tx.execute("DELETE FROM readings WHERE observed_at < ?1", params![cutoff_iso])?;
    tx.execute(
        "INSERT OR IGNORE INTO sensor_record_receipts
         SELECT device_id, seq, fingerprint FROM sensor_records
         WHERE COALESCE(measured_at, received_at) < ?1",
        params![cutoff_secs],
    )?;
    tx.execute(
        "DELETE FROM sensor_records WHERE COALESCE(measured_at, received_at) < ?1",
        params![cutoff_secs],
    )?;
    prune_max_delivery(&tx, retention_days.min(30))?;
    tx.commit()?;

    Ok(axum::Json(json!({
        "deleted": deleted_readings,
        "backup": snapshot_name
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_name_patterns() {
        assert!(is_valid_backup_name("termokontur-manual-20261215T120000Z-123456abcdef.sqlite3"));
        assert!(is_valid_backup_name("termokontur-auto-20261215T120000Z-123456abcdef.sqlite3"));
        assert!(is_valid_backup_name("termokontur-import-20261215T120000Z-123456abcdef.sqlite3"));
        assert!(is_valid_backup_name("termokontur-pre-restore-20261215T120000Z-123456abcdef.sqlite3"));
        assert!(is_valid_backup_name("pre-update-20261215T120000Z-0123456789abcdef0123456789abcdef01234567.sqlite3"));
        assert!(!is_valid_backup_name("pre-update-bad.sqlite3"));
        assert!(!is_valid_backup_name("termokontur-bad-20261215T120000Z-123456abcdef.sqlite3"));
    }

    #[test]
    fn restore_validates_migrates_and_replaces_live_db_and_prune_keeps_receipts() {
        let dir = std::env::temp_dir().join(format!(
            "tk_backups_restore_prune_{}_{}",
            std::process::id(),
            crate::auth::random_hex(4).unwrap()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("termokontur.sqlite3");
        crate::db_init::initialize(&db_path).unwrap();

        let (salt, hash) = crate::auth::hash_password("TestPassword123").unwrap();
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO admin_account(id,salt,password_hash,session_epoch) VALUES(1,?1,?2,5)
                 ON CONFLICT(id) DO UPDATE SET salt=excluded.salt,password_hash=excluded.password_hash,session_epoch=excluded.session_epoch",
                params![salt, hash],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO rooms(id,building,name,created_at) VALUES(1,'Корпус','101','2026-01-01T00:00:00+00:00')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sensor_devices(id,name,room_id,hardware_id,config,enrollment_until,created_at)
                 VALUES('dev-r','Датчик',1,'hw-1','{}',0,'2026-01-01T00:00:00+00:00')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO settings(key,value) VALUES('retention_days','30')
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO readings(room_id,value,source,observed_at) VALUES(1,21.0,'manual','2020-01-01T00:00:00+00:00')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sensor_records(device_id,seq,room_id,measured_at,received_at,boot_id,uptime_s,time_quality,temperature,humidity,battery_mv,interval_s,error,fingerprint)
                 VALUES('dev-r',1,1,1577836800,1577836800,'0123456789abcdef',10,'sntp',21.0,45.0,3900,1800,'','fp-old')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO max_inbox(event_id,state,updated_at,bot_scope) VALUES('old-evt','complete','2020-01-01T00:00:00+00:00','bot:1')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO max_outbox(event_id,user_id,text,attempts,next_retry_at,delivered_at) VALUES('old-evt','42','ok',0,'2020-01-01T00:00:00+00:00','2020-01-01T00:00:00+00:00')",
                [],
            )
            .unwrap();
        }

        // Create backup while state has reading 1 and no reading 2.
        let bdir = backup_dir(&db_path).unwrap();
        let backup_name = "termokontur-manual-20261215T120000Z-abcdef012345.sqlite3";
        let backup_path = bdir.join(backup_name);
        publish_backup(&db_path, &backup_path, true).unwrap();

        // Corrupt/non-SQLite backup must be rejected before overwriting live DB.
        let bad_name = "termokontur-manual-20261215T120001Z-abcdef012345.sqlite3";
        fs::write(bdir.join(bad_name), b"not sqlite").unwrap();
        let bad_resp = restore(&db_path, &json!({"name": bad_name, "password": "TestPassword123"})).unwrap();
        assert_eq!(bad_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // Add another reading to live DB, then restore -> live DB returns to backup state + config_restore_pending=1 + epoch bumped.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO readings(room_id,value,source,observed_at) VALUES(1,22.5,'manual','2026-12-15T00:00:00+00:00')",
                [],
            )
            .unwrap();
        }
        let ok_resp = restore(&db_path, &json!({"name": backup_name, "password": "TestPassword123"})).unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        {
            let conn = Connection::open(&db_path).unwrap();
            let count: i64 = conn.query_row("SELECT COUNT(*) FROM readings", [], |r| r.get(0)).unwrap();
            assert_eq!(count, 1);
            let epoch: i64 = conn.query_row("SELECT session_epoch FROM admin_account WHERE id=1", [], |r| r.get(0)).unwrap();
            assert_eq!(epoch, 6);
            let pending: i64 = conn.query_row("SELECT config_restore_pending FROM sensor_devices WHERE id='dev-r'", [], |r| r.get(0)).unwrap();
            assert_eq!(pending, 1);
        }

        // Prune removes old readings & sensor_records, keeps receipts, and prunes max_outbox/max_inbox.
        let prune_resp = prune(&db_path, &json!({"password": "TestPassword123"})).unwrap();
        assert_eq!(prune_resp.status(), StatusCode::OK);
        {
            let conn = Connection::open(&db_path).unwrap();
            let readings_left: i64 = conn.query_row("SELECT COUNT(*) FROM readings", [], |r| r.get(0)).unwrap();
            let records_left: i64 = conn.query_row("SELECT COUNT(*) FROM sensor_records", [], |r| r.get(0)).unwrap();
            let receipts_cnt: i64 = conn.query_row("SELECT COUNT(*) FROM sensor_record_receipts WHERE device_id='dev-r' AND seq=1", [], |r| r.get(0)).unwrap();
            let outbox_left: i64 = conn.query_row("SELECT COUNT(*) FROM max_outbox WHERE event_id='old-evt'", [], |r| r.get(0)).unwrap();
            let inbox_left: i64 = conn.query_row("SELECT COUNT(*) FROM max_inbox WHERE event_id='old-evt'", [], |r| r.get(0)).unwrap();
            assert_eq!(readings_left, 0);
            assert_eq!(records_left, 0);
            assert_eq!(receipts_cnt, 1);
            assert_eq!(outbox_left, 0);
            assert_eq!(inbox_left, 0);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_update_backup_requires_paused_gate_and_sets_mode_and_delete_journal() {
        let dir = std::env::temp_dir().join(format!(
            "tk_update_backup_test_{}_{}",
            std::process::id(),
            crate::auth::random_hex(4).unwrap()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("termokontur.sqlite3");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.pragma_update(None, "journal_mode", "WAL").unwrap();
            conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)", []).unwrap();
            conn.execute("INSERT INTO t(v) VALUES('ok')", []).unwrap();
        }

        let target = dir.join("nested_backups").join("pre-update-test.sqlite3");
        // Must fail when update is NOT paused
        assert!(create_update_backup(&db_path, &target).is_err());

        crate::write_gate::pause_for_update(&db_path).unwrap();
        create_update_backup(&db_path, &target).unwrap();
        assert!(target.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let bconn = Connection::open(&target).unwrap();
        let val: String = bconn.query_row("SELECT v FROM t WHERE id=1", [], |r| r.get(0)).unwrap();
        assert_eq!(val, "ok");
        let jmode: String = bconn.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(jmode.to_lowercase(), "delete");
        drop(bconn);

        let _ = fs::remove_dir_all(&dir);
    }
}
