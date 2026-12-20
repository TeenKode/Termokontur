//! Debian LXC update status and request endpoints.
use super::*;
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const STALLED_SECONDS: u64 = 2100;
const QUEUED_STALLED_SECONDS: u64 = 180;
const UPDATE_PHASES: &[&str] = &[
    "preparing",
    "downloading",
    "dependencies",
    "firmware",
    "backup",
    "switching",
    "verifying",
    "finishing",
    "success",
    "failed",
];

pub(crate) fn truncate_utf8(content: &str, max_bytes: usize) -> &str {
    if content.len() <= max_bytes {
        return content;
    }
    let mut end = max_bytes;
    while end > 0 && !content.is_char_boundary(end) {
        end -= 1;
    }
    &content[..end]
}

pub(crate) fn read_status_prefix(path: &Path, max_bytes: usize) -> Option<String> {
    let content = fs::read_to_string(path).ok()?;
    Some(truncate_utf8(&content, max_bytes).to_owned())
}

fn installed_revision(db_path: &Path) -> Result<String, &'static str> {
    let parent = db_path.parent().unwrap_or_else(|| Path::new("."));
    let content = fs::read_to_string(parent.join("installed-revision")).map_err(|e|
        if e.kind() == std::io::ErrorKind::NotFound { "revision_missing" } else { "revision_unreadable" })?;
    let revision = content.trim();
    if super::net_ops::sha_valid(revision) { Ok(revision.to_owned()) } else { Err("revision_invalid") }
}

fn update_path_unit() -> PathBuf {
    std::env::var_os("TERMOKONTUR_SYSTEMD_UPDATE_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/systemd/system/termokontur-update.path"))
}

pub(crate) fn unix_to_iso(secs: i64) -> String {
    let secs = secs.max(0);
    let days = secs / 86400;
    let rem = secs % 86400;
    let hour = rem / 3600;
    let rem = rem % 3600;
    let minute = rem / 60;
    let second = rem % 60;

    let z = days + 719468;
    let era = (if z >= 0 { z } else { z - 146096 }) / 146097;
    let doe = (z - era * 146097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as i64;
    let m = mp as i64 + if mp < 10 { 3 } else { -9 };
    let y = y + if m <= 2 { 1 } else { 0 };

    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}+00:00", y, m, d, hour, minute, second)
}

fn parse_iso_to_unix(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.len() < 19 {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    if s.as_bytes()[4] != b'-' {
        return None;
    }
    let month: i64 = s.get(5..7)?.parse().ok()?;
    if s.as_bytes()[7] != b'-' {
        return None;
    }
    let day: i64 = s.get(8..10)?.parse().ok()?;
    if s.as_bytes()[10] != b'T' && s.as_bytes()[10] != b' ' {
        return None;
    }
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    if s.as_bytes()[13] != b':' {
        return None;
    }
    let minute: i64 = s.get(14..16)?.parse().ok()?;
    if s.as_bytes()[16] != b':' {
        return None;
    }
    let second: i64 = s.get(17..19)?.parse().ok()?;

    let y = year - if month <= 2 { 1 } else { 0 };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = (y - era * 400) as u32;
    let mp = month + if month <= 2 { 9 } else { -3 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = (yoe as i64) * 365 + (yoe as i64) / 4 - (yoe as i64) / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + hour * 3600 + minute * 60 + second)
}

pub(super) fn status(db_path: &Path) -> Result<Response, Box<dyn Error + Send + Sync>> {
    Ok(Json(status_value(db_path)).into_response())
}

pub(super) fn status_value(db_path: &Path) -> Value {
    status_for(db_path, update_path_unit().is_file())
}

fn status_for(db_path: &Path, unit_file_present: bool) -> Value {
    let revision = installed_revision(db_path);
    let mut reasons = Vec::new();
    let mut messages = Vec::new();
    // File presence is not evidence that the unit is enabled or running.
    if !unit_file_present {
        reasons.push("path_unit_unavailable");
        messages.push("Файл termokontur-update.path не найден или недоступен. В Docker обновите контейнеры вручную.");
    }
    if let Err(reason) = &revision {
        reasons.push(reason);
        messages.push(match *reason {
            "revision_missing" => "Файл installed-revision не найден.",
            "revision_invalid" => "В installed-revision нет корректного номера сборки.",
            _ => "Не удалось прочитать installed-revision.",
        });
    }
    let is_supported = reasons.is_empty();
    if !is_supported {
        messages.push("Установка из панели недоступна. Стабильную версию можно проверить отдельно.");
    }
    let version = env!("CARGO_PKG_VERSION");

    let mut result = json!({
        "supported": is_supported,
        "can_check": true,
        "install_blockers": reasons,
        "install_hint": messages.join(" "),
        "version": version,
        "installed_version": version,
        "installed_revision": revision.ok(),
        "state": "idle",
        "phase": null,
        "message": messages.join(" "),
        "updated_at": null,
        "started_at": null,
        "duration_seconds": null,
        "history": [],
        "target_revision": null,
    });

    if !is_supported {
        return result;
    }

    let parent = db_path.parent().unwrap_or_else(|| Path::new("."));
    let status_path = parent.join("update-status.json");

    if let Some(slice) = read_status_prefix(&status_path, 12000) {
        if let Ok(event) = serde_json::from_str::<Value>(&slice) {
            if let Some(obj) = event.as_object() {
                if let Some(state_val) = obj.get("state").and_then(Value::as_str) {
                    if matches!(state_val, "success" | "failed" | "installing" | "queued") {
                        result["state"] = json!(state_val);
                    }
                }
                if let Some(msg_val) = obj.get("message").and_then(Value::as_str) {
                    let truncated: String = msg_val.chars().take(300).collect();
                    result["message"] = json!(truncated);
                }
                if let Some(phase_val) = obj.get("phase").and_then(Value::as_str) {
                    if UPDATE_PHASES.contains(&phase_val) {
                        result["phase"] = json!(phase_val);
                    }
                }
                if let Ok(meta) = fs::metadata(&status_path) {
                    if let Ok(mtime) = meta.modified() {
                        if let Ok(dur) = mtime.duration_since(UNIX_EPOCH) {
                            let mtime_secs = dur.as_secs() as i64;
                            result["updated_at"] = json!(unix_to_iso(mtime_secs));

                            if let Some(started_str) = obj.get("started_at").and_then(Value::as_str) {
                                if let Some(start_secs) = parse_iso_to_unix(started_str) {
                                    result["started_at"] = json!(started_str);
                                    let current_state = result.get("state").and_then(Value::as_str).unwrap_or("idle");
                                    let now_secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
                                    let end_secs = if current_state == "installing" || current_state == "queued" {
                                        now_secs
                                    } else {
                                        mtime_secs
                                    };
                                    let duration = (end_secs - start_secs).max(0);
                                    result["duration_seconds"] = json!(duration);
                                }
                            }

                            if result.get("state").and_then(Value::as_str) == Some("installing")
                                && (SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64 - mtime_secs) > STALLED_SECONDS as i64 {
                                result["state"] = json!("failed");
                                result["phase"] = json!("failed");
                                result["message"] = json!("Обновление давно не сообщает о ходе работы. Проверьте журнал termokontur-update.service перед повторной попыткой.");
                            }
                        }
                    }
                }

                if let Some(history_val) = obj.get("history").and_then(Value::as_array) {
                    let mut hist_vec = Vec::new();
                    let items: Vec<_> = history_val.iter().rev().take(12).collect();
                    for item in items.into_iter().rev() {
                        if let Some(h_obj) = item.as_object() {
                            if let Some(h_phase) = h_obj.get("phase").and_then(Value::as_str) {
                                if UPDATE_PHASES.contains(&h_phase) {
                                    let h_msg = h_obj.get("message").and_then(Value::as_str).unwrap_or("");
                                    let h_msg_trunc: String = h_msg.chars().take(200).collect();
                                    let h_at = h_obj.get("at").and_then(Value::as_str).unwrap_or("");
                                    let h_at_trunc: String = h_at.chars().take(40).collect();
                                    hist_vec.push(json!({
                                        "phase": h_phase,
                                        "message": h_msg_trunc,
                                        "at": h_at_trunc,
                                    }));
                                }
                            }
                        }
                    }
                    result["history"] = json!(hist_vec);
                }

                if let Some(target_val) = obj.get("target_revision").and_then(Value::as_str) {
                    if super::net_ops::sha_valid(target_val) {
                        result["target_revision"] = json!(target_val);
                    }
                }
            }
        }
    }

    let marker_path = parent.join("update-request");
    if let Ok(marker_meta) = fs::metadata(&marker_path) {
        if let Ok(mtime) = marker_meta.modified() {
            if let Ok(dur) = mtime.duration_since(UNIX_EPOCH) {
                let mtime_secs = dur.as_secs() as i64;
                let now_secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
                let age = (now_secs - mtime_secs).max(0);
                let created_secs = now_secs - age;
                let created_iso = unix_to_iso(created_secs);

                result["history"] = json!([]);
                result["target_revision"] = json!(null);
                result["started_at"] = json!(created_iso);
                result["updated_at"] = json!(created_iso);
                result["duration_seconds"] = json!(age);

                if age > QUEUED_STALLED_SECONDS as i64 {
                    result["state"] = json!("failed");
                    result["phase"] = json!("failed");
                    result["message"] = json!("Системная служба не забрала запрос за 3 минуты. Проверьте termokontur-update.path и termokontur-update.service. Файл запроса можно удалить только после проверки, что обновление не выполняется.");
                } else {
                    result["state"] = json!("queued");
                    result["phase"] = json!("preparing");
                    result["message"] = json!("Обновление в очереди. Ожидаем запуска.");
                }
            }
        }
    }

    let msg_str = result.get("message").and_then(Value::as_str).unwrap_or("");
    if msg_str.is_empty() {
        result["message"] = json!("Можно проверить наличие новой версии.");
    }

    result
}

pub(super) fn request_update(db_path: &Path) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let status = status_value(db_path);
    if status["supported"] != true {
        return Ok(error(StatusCode::CONFLICT, status["install_hint"].as_str().unwrap_or("Автообновление на сервере не настроено")));
    }
    if matches!(status["state"].as_str(), Some("installing" | "queued")) {
        return Ok(error(StatusCode::CONFLICT, "Обновление уже запущено"));
    }

    let parent = db_path.parent().unwrap_or_else(|| Path::new("."));
    let marker_path = parent.join("update-request");
    if marker_path.is_file() {
        return Ok(error(StatusCode::CONFLICT, "Обновление уже ожидает выполнения"));
    }

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    match opts.open(&marker_path) {
        Ok(mut file) => {
            if file.write_all(b"stable\n").is_err() {
                return Ok(error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"));
            }
        }
        Err(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Ok(error(StatusCode::CONFLICT, "Обновление уже ожидает выполнения"));
        }
        Err(_) => {
            return Ok(error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"));
        }
    }

    Ok(Json(json!({
        "ok": true,
        "state": "queued",
        "message": "Обновление в очереди. Ожидаем запуска."
    })).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn numeric_sha_and_target_history_survive_a_stalled_install() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("fixture.db");
        let sha = "a87c33168d56f42afd6022297c85601e0ea54fee";
        let revision = tmp.path().join("installed-revision");
        fs::write(&revision, format!("{sha}\n")).unwrap();
        assert_eq!(installed_revision(&db).as_deref(), Ok(sha));
        let path = tmp.path().join("update-status.json");
        fs::write(&path, json!({"state":"installing","target_revision":sha,
            "history":[{"phase":"downloading","message":"test"}]}).to_string()).unwrap();
        let value = status_for(&db,true);
        assert_eq!(value["state"], "installing");
        assert_eq!(value["target_revision"], sha);
        assert_eq!(value["history"][0]["phase"], "downloading");
        let past = SystemTime::now() - std::time::Duration::from_secs(STALLED_SECONDS+10);
        fs::File::open(&path).unwrap().set_modified(past).unwrap();
        assert_eq!(status_for(&db,true)["state"], "failed");
        fs::write(&revision,sha.to_uppercase()).unwrap();
        assert!(installed_revision(&db).is_err());
    }

    #[test]
    fn test_not_supported() {
        let tmp = std::env::temp_dir().join(format!("termokontur_test_{}", crate::auth::random_hex(4).unwrap()));
        let _ = fs::create_dir_all(&tmp);
        let db_path = tmp.join("termokontur.sqlite3");
        let state = status_for(&db_path, false);
        assert_eq!(state["install_blockers"],json!(["path_unit_unavailable","revision_missing"]));
        assert_eq!(state["can_check"], true);
        assert_eq!(state["supported"], false);
        fs::write(tmp.join("installed-revision"), "not-a-sha").unwrap();
        assert_eq!(status_for(&db_path,true)["install_blockers"],json!(["revision_invalid"]));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn truncate_and_read_cyrillic_update_status_over_12kb_without_panic() {
        let tmp = std::env::temp_dir().join(format!(
            "termokontur_utf8_status_{}",
            crate::auth::random_hex(4).unwrap()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let status_path = tmp.join("update-status.json");

        // Construct >12 KB Cyrillic JSON so byte index 12000 falls inside a 2-byte UTF-8 char
        let prefix = r#"{"state":"installing","phase":"downloading","message":""#;
        assert_eq!(prefix.len() % 2, 1); // odd ASCII length -> index 12000 lands mid-char in 2-byte Cyrillic!
        let cyrillic = "Ж".repeat(7000); // 14000 bytes
        let payload = format!("{prefix}{cyrillic}\"}}");
        assert!(payload.len() > 14000);
        assert!(!payload.is_char_boundary(12000));

        fs::write(&status_path, &payload).unwrap();

        let truncated = read_status_prefix(&status_path, 12000).unwrap();
        assert!(truncated.len() <= 12000);
        assert_eq!(truncated.len(), 11999);

        let _ = fs::remove_dir_all(&tmp);
    }
}
