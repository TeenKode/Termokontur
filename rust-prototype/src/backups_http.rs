#[path = "backup_schema.rs"]
mod backup_schema;

use axum::{
    body::Body,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
};
use rusqlite::{backup::Backup, Connection, OpenFlags, OptionalExtension};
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

fn is_valid_backup_name(name: &str) -> bool {
    if !name.ends_with(".sqlite3") {
        return false;
    }
    let valid_prefixes = [
        "termokontur-manual-",
        "termokontur-auto-",
        "termokontur-import-",
        "termokontur-pre-restore-",
        "pre-update-",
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

fn inspect_source(path: &Path) -> Result<(Connection, i64), String> {
    let metadata = fs::metadata(path).map_err(|_| "Невозможно прочитать SQLite-файл")?;
    if metadata.len() < 4096 {
        return Err("Файл слишком мал для резервной копии SQLite".into());
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| "Невозможно прочитать SQLite-файл")?;
    conn.busy_timeout(Duration::from_secs(5)).map_err(|_| "Невозможно прочитать SQLite-файл")?;
    conn.execute_batch("PRAGMA trusted_schema=OFF").map_err(|_| "Невозможно прочитать SQLite-файл")?;

    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|_| "Невозможно прочитать версию базы")?;
    if !(0..=crate::db_init::SCHEMA_VERSION).contains(&version) {
        return Err("Неподдерживаемая версия базы".into());
    }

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

    drop(stmt);
    Ok((conn, version))
}

// Migrate only a private copy; never alter an imported or pre-update image.
fn stage(source: &Connection, workspace: &Path) -> Result<Connection, String> {
    let staged = workspace.join("staged.sqlite3");
    copy_conn_to_file(source, &staged).map_err(|e| e.to_string())?;
    let mut conn = Connection::open_with_flags(&staged, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| e.to_string())?;
    conn.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON")
        .map_err(|e| e.to_string())?;
    crate::db_init::migrate(&mut conn).map_err(|e| e.to_string())?;
    backup_schema::validate(&conn).map_err(|e| e.to_string())?;
    Ok(conn)
}

pub(super) fn inspect(path: &Path) -> Result<(), String> {
    let (source, version) = inspect_source(path)?;
    if version == crate::db_init::SCHEMA_VERSION {
        backup_schema::validate(&source).map_err(|e| e.to_string())?;
    } else {
        let temp = tempfile::tempdir_in(path.parent().unwrap_or(Path::new(".")))
            .map_err(|e| e.to_string())?;
        stage(&source, temp.path())?;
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

pub(super) fn restore(db_path: &Path, conn: &Connection, input: &serde_json::Value) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let name = match input.get("name").and_then(Value::as_str) {
        Some(n) => n,
        None => return Ok((StatusCode::UNPROCESSABLE_ENTITY, "Отсутствует имя резервной копии").into_response()),
    };
    let password = match input.get("password").and_then(Value::as_str) {
        Some(p) => p,
        None => return Ok((StatusCode::UNPROCESSABLE_ENTITY, "Отсутствует пароль").into_response()),
    };

    let valid_password = crate::auth::verify_password(conn, "", password).unwrap_or(false);
    if !valid_password {
        return Ok((StatusCode::FORBIDDEN, "Неверный пароль администратора").into_response());
    }

    let backup_path_resolved = match validate_backup_path(db_path, name) {
        Ok(p) => p,
        Err((_code, _msg)) => {
            return Ok((StatusCode::UNPROCESSABLE_ENTITY, "Резервная копия не найдена").into_response());
        }
    };

    let folder = backup_dir(db_path)?;
    let temp = tempfile::tempdir_in(&folder)?;
    let mut staged = match inspect_source(&backup_path_resolved)
        .and_then(|(source, _)| stage(&source, temp.path())) {
        Ok(staged) => staged,
        Err(_) => return Ok(super::error(StatusCode::UNPROCESSABLE_ENTITY, "Не удалось проверить резервную копию")),
    };
    let epoch = |db: &Connection| db.query_row(
        "SELECT session_epoch FROM admin_account WHERE id=1", [], |r| r.get::<_, i64>(0),
    );
    let Some(new_epoch) = epoch(&staged)?.max(epoch(conn)?).checked_add(1) else {
        return Ok(super::error(StatusCode::UNPROCESSABLE_ENTITY, "Недопустимая версия сеанса"));
    };
    let tx = staged.transaction()?;
    tx.execute("UPDATE admin_account SET session_epoch=? WHERE id=1", [new_epoch])?;
    tx.execute("UPDATE sensor_devices SET restore_pending=1 WHERE token_hash IS NOT NULL", [])?;
    tx.execute("UPDATE sensor_devices SET config_restore_pending=1 WHERE hardware_id IS NOT NULL", [])?;
    tx.execute("DELETE FROM sensor_boot_debug", [])?;
    tx.commit()?;

    // Keep the validated safety copy even if SQLite cannot finish the final write.
    let safety_name = generate_filename("pre-restore")?;
    publish_backup(db_path, &folder.join(&safety_name), true)?;
    let mut live = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    live.busy_timeout(Duration::from_secs(15))?;
    if !matches!(Backup::new(&staged, &mut live)?.step(-1)?, rusqlite::backup::StepResult::Done) {
        return Ok(super::error(StatusCode::SERVICE_UNAVAILABLE, "База данных занята"));
    }

    let mut response = axum::Json(json!({
        "restored": name,
        "safety_backup": safety_name,
        "relogin_required": true
    })).into_response();

    let cookie_val = "tk_session=; HttpOnly; Max-Age=0; Path=/; SameSite=Strict";
    if let Ok(val) = header::HeaderValue::from_str(cookie_val) {
        response.headers_mut().insert(header::SET_COOKIE, val);
    }
    Ok(response)
}

pub(super) fn prune(db_path: &Path, conn: &Connection, input: &serde_json::Value) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let password = match input.get("password").and_then(Value::as_str) {
        Some(p) => p,
        None => return Ok((StatusCode::UNPROCESSABLE_ENTITY, "Отсутствует пароль").into_response()),
    };

    let valid_password = crate::auth::verify_password(conn, "", password).unwrap_or(false);
    if !valid_password {
        return Ok((StatusCode::FORBIDDEN, "Неверный пароль администратора").into_response());
    }

    let retention_str: String = conn.query_row(
        "SELECT value FROM settings WHERE key='retention_days'",
        [],
        |r| r.get(0),
    ).unwrap_or_else(|_| "0".to_string());
    let retention_days: i64 = retention_str.parse().unwrap_or(0);
    if !(30..=3650).contains(&retention_days) {
        return Ok((StatusCode::UNPROCESSABLE_ENTITY, "В настройках отключено удаление старых измерений").into_response());
    }

    // Create manual backup first
    let folder = backup_dir(db_path)?;
    let snapshot_name = generate_filename("manual")?;
    let snapshot_path = folder.join(&snapshot_name);
    if let Err(e) = publish_backup(db_path, &snapshot_path, true) {
        return Ok((StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response());
    }

    // admin_on_copy owns the IMMEDIATE transaction. Use that same connection.
    let (readings, records) = prune_rows(conn, retention_days)?;
    Ok(axum::Json(json!({
        "deleted": readings,
        "sensor_records": records,
        "backup": snapshot_name
    })).into_response())
}

pub(crate) fn prune_rows(conn: &Connection, days: i64) -> rusqlite::Result<(usize, usize)> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default().as_secs() as i64;
    let cutoff = now - days * 86400;
    let readings = conn.execute("DELETE FROM readings WHERE observed_at < ?",
        [super::updates_http::unix_to_iso(cutoff)])?;
    conn.execute(
        "INSERT OR IGNORE INTO sensor_record_receipts(device_id,seq,fingerprint)
         SELECT device_id,seq,fingerprint FROM sensor_records WHERE COALESCE(measured_at,received_at) < ?",
        [cutoff],
    )?;
    let records = conn.execute(
        "DELETE FROM sensor_records WHERE COALESCE(measured_at,received_at) < ?", [cutoff],
    )?;
    Ok((readings, records))
}

// Keep each category independently. Do not rotate arbitrary files or links.
fn rotating_kind(name: &str) -> Option<bool> {
    let base = name.strip_suffix(".sqlite3")?;
    let (auto, rest) = if let Some(rest) = base.strip_prefix("termokontur-auto-") {
        (true, rest)
    } else {
        (false, base.strip_prefix("pre-update-")?)
    };
    let (stamp, suffix) = rest.split_once('-')?;
    let stamp = if auto { stamp.strip_suffix('Z').unwrap_or(stamp) } else { stamp.strip_suffix('Z')? };
    if stamp.len() != 15 || !stamp.bytes().enumerate().all(|(i,b)|
        if i == 8 { b == b'T' } else { b.is_ascii_digit() })
        || suffix.len() != if auto { 12 } else { 40 }
        || !suffix.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
        return None;
    }
    Some(auto)
}

pub(crate) fn rotate(db: &Path, interval: i64, keep: usize) -> Result<(), Box<dyn Error + Send + Sync>> {
    let dir = backup_dir(db)?;
    let (mut auto, mut updates) = (Vec::new(), Vec::new());
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() { continue; }
        let Some(is_auto) = entry.file_name().to_str().and_then(rotating_kind) else { continue; };
        let list = if is_auto { &mut auto } else { &mut updates };
        list.push((entry.metadata()?.modified()?, entry.path()));
    }
    auto.sort_unstable_by(|a,b| b.cmp(a));
    updates.sort_unstable_by(|a,b| b.cmp(a));
    if interval > 0 && auto.first().is_none_or(|(t,_)| t.elapsed().unwrap_or_default()
        >= Duration::from_secs(interval as u64 * 86400)) {
        let target = dir.join(generate_filename("auto")?);
        publish_backup(db, &target, true)?;
        auto.insert(0, (fs::metadata(&target)?.modified()?, target));
    }
    for (_, path) in auto.into_iter().skip(keep).chain(updates.into_iter().skip(keep)) {
        fs::remove_file(path)?;
    }
    Ok(())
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
        assert!(!is_valid_backup_name("termokontur-bad-20261215T120000Z-123456abcdef.sqlite3"));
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

#[cfg(test)]
#[path = "backup_tests.rs"]
mod route_tests;
