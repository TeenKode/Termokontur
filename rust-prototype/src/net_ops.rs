//! Network operations for updates and firmware retry.
use super::*;
use reqwest::Client;
use serde_json::Value;
use std::error::Error;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

const GITHUB_HEAD: &str = "https://api.github.com/repos/TeenKode/Termokontur/commits/stable";
const GITHUB_VERSION: &str = "https://raw.githubusercontent.com/TeenKode/Termokontur/{sha}/termokontur/__init__.py";
const REPOSITORY: &str = "https://github.com/TeenKode/Termokontur";
const RELEASE_FILE: &str = "termokontur-firmware.zip";

static FIRMWARE_DOWNLOAD_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> =
    std::sync::OnceLock::new();

fn firmware_lock() -> &'static tokio::sync::Mutex<()> {
    FIRMWARE_DOWNLOAD_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn sha_valid(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn version_order(v: &str) -> Result<[i32; 3], ()> {
    let parts: Vec<&str> = v.split('.').collect();
    if parts.len() != 3 {
        return Err(());
    }
    let mut res = [0i32; 3];
    for (i, p) in parts.iter().enumerate() {
        if p.is_empty() || p.len() > 3 || !p.bytes().all(|b| b.is_ascii_digit()) {
            return Err(());
        }
        res[i] = p.parse().map_err(|_| ())?;
    }
    Ok(res)
}

fn read_source_version(text: &str) -> Result<String, ()> {
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("__version__") {
            if let Some((_, val)) = line.split_once('=') {
                let val = val.trim().trim_matches('"').trim_matches('\'');
                if !val.is_empty() && val.len() <= 20 {
                    return Ok(val.to_owned());
                }
            }
        }
    }
    Err(())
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

pub(super) async fn update_check(db_path: PathBuf) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let db_path_clone = db_path.clone();
    let base_json = tokio::task::spawn_blocking(move || {
        let revision = updates_http::installed_revision(&db_path_clone);
        let is_supported = updates_http::supported(&db_path_clone);
        let version = env!("CARGO_PKG_VERSION");

        let mut result = json!({
            "supported": is_supported,
            "version": version,
            "installed_version": version,
            "installed_revision": revision,
            "state": "idle",
            "phase": null,
            "message": if is_supported { "" } else { "Автообновление доступно после установки Debian LXC со службой обновления. Для Docker обновляйте контейнеры вручную." },
            "updated_at": null,
            "started_at": null,
            "duration_seconds": null,
            "history": [],
            "target_revision": null,
        });

        if is_supported {
            let parent = db_path_clone.parent().unwrap_or_else(|| Path::new("."));
            let status_path = parent.join("update-status.json");
            if let Some(slice) = updates_http::read_status_prefix(&status_path, 12000) {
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
                            let phases = [
                                "preparing", "downloading", "dependencies", "firmware", "backup",
                                "switching", "verifying", "finishing", "success", "failed",
                            ];
                            if phases.contains(&phase_val) {
                                result["phase"] = json!(phase_val);
                            }
                        }
                        if let Ok(meta) = fs::metadata(&status_path) {
                            if let Ok(mtime) = meta.modified() {
                                if let Ok(dur) = mtime.duration_since(std::time::UNIX_EPOCH) {
                                    let mtime_secs = dur.as_secs() as i64;
                                    result["updated_at"] = json!(updates_http::unix_to_iso(mtime_secs));

                                    if let Some(started_str) = obj.get("started_at").and_then(Value::as_str) {
                                        if let Some(start_secs) = parse_iso_to_unix(started_str) {
                                            result["started_at"] = json!(started_str);
                                            let current_state = result.get("state").and_then(Value::as_str).unwrap_or("idle");
                                            let now_secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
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
                                        && (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64 - mtime_secs) > 2100 {
                                        result["state"] = json!("failed");
                                        result["phase"] = json!("failed");
                                        result["message"] = json!("Обновление давно не сообщает о ходе работы. Проверьте журнал termokontur-update.service перед повторной попыткой.");
                                    }
                                }
                            }
                        }
                    }
                }
            }

            let marker = parent.join("update-request");
            let age = fs::metadata(&marker).and_then(|m| m.modified()).ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64 - d.as_secs() as i64);

            if let Some(age) = age {
                let created = updates_http::unix_to_iso(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64 - age);
                result["history"] = json!([]);
                result["target_revision"] = json!(null);
                result["started_at"] = json!(created);
                result["updated_at"] = json!(created);
                result["duration_seconds"] = json!(age.max(0));
                if age > 180 {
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
        result
    }).await.map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync>)?;

    let mut result_obj = match base_json {
        Value::Object(map) => map,
        _ => return Ok(Json(base_json).into_response()),
    };

    let supported_val = result_obj.get("supported").and_then(Value::as_bool).unwrap_or(false);
    if !supported_val {
        result_obj.insert("available".into(), json!(false));
        return Ok(Json(Value::Object(result_obj)).into_response());
    }

    let client = Client::builder()
        .timeout(Duration::from_secs(8))
        .build()?;

    let sha_result = async {
        let resp = client.get(GITHUB_HEAD)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "termokontur")
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err("GitHub status error".into());
        }
        let json_val: Value = resp.json().await?;
        let sha = json_val.get("sha").and_then(Value::as_str).ok_or("No sha")?.to_owned();
        if !sha_valid(&sha) {
            return Err("Invalid sha".into());
        }
        Ok::<String, Box<dyn Error + Send + Sync>>(sha)
    }.await;

    let sha = match sha_result {
        Ok(sha) => sha,
        Err(_) => {
            result_obj.insert("available".into(), json!(null));
            let state_val = result_obj.get("state").and_then(Value::as_str).unwrap_or("idle");
            if state_val != "queued" && state_val != "installing" {
                result_obj.insert("message".into(), json!("Не удалось проверить GitHub. Проверьте интернет-соединение сервера."));
            }
            return Ok(Json(Value::Object(result_obj)).into_response());
        }
    };

    result_obj.insert("latest_revision".into(), json!(sha.clone()));
    let installed_rev = result_obj.get("installed_revision").and_then(Value::as_str);

    if Some(sha.as_str()) == installed_rev {
        result_obj.insert("available".into(), json!(false));
        result_obj.insert("latest_version".into(), json!(env!("CARGO_PKG_VERSION")));
        let state_val = result_obj.get("state").and_then(Value::as_str).unwrap_or("idle");
        if state_val != "queued" && state_val != "installing" {
            result_obj.insert("message".into(), json!("Установлена последняя сборка."));
        }
    } else {
        result_obj.insert("available".into(), json!(null));
        result_obj.insert("latest_version".into(), json!(null));

        let version_client = Client::builder()
            .timeout(Duration::from_secs(6))
            .build()?;
        let version_url = GITHUB_VERSION.replace("{sha}", &sha);

        let version_result = async {
            let resp = version_client.get(&version_url)
                .header("User-Agent", "termokontur")
                .send()
                .await?;
            if !resp.status().is_success() {
                return Err("Version fetch error".into());
            }
            let text = resp.text().await?;
            let source_ver = read_source_version(&text).map_err(|_| "Invalid source version")?;
            let current_ver = env!("CARGO_PKG_VERSION");
            let v_src = version_order(&source_ver).map_err(|_| "Invalid source version order")?;
            let v_cur = version_order(current_ver).map_err(|_| "Invalid current version order")?;
            let older = v_src < v_cur;
            Ok::<(bool, String), Box<dyn Error + Send + Sync>>((older, source_ver))
        }.await;

        let message = match version_result {
            Ok((older, version)) => {
                result_obj.insert("available".into(), json!(!older));
                result_obj.insert("latest_version".into(), json!(version.clone()));
                if older {
                    format!("Установленная версия {} новее стабильной {}.", env!("CARGO_PKG_VERSION"), version)
                } else {
                    "Доступно обновление.".to_owned()
                }
            }
            Err(_) => {
                "Не удалось определить версию в стабильном канале. Повторите проверку.".to_owned()
            }
        };

        let state_val = result_obj.get("state").and_then(Value::as_str).unwrap_or("idle");
        if state_val != "queued" && state_val != "installing" {
            result_obj.insert("message".into(), json!(message));
        }
    }

    Ok(Json(Value::Object(result_obj)).into_response())
}

struct TempCheckout(PathBuf);

impl Drop for TempCheckout {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fetch_git_bundle(bundle_tag: &str) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    let hex = crate::auth::random_hex(6).map_err(|e| e.to_string())?;
    let checkout = std::env::temp_dir().join(format!(
        "termokontur-firmware-{}-{hex}",
        std::process::id()
    ));
    let _guard = TempCheckout(checkout.clone());
    let clone_out = std::process::Command::new("git")
        .args([
            "clone",
            "--quiet",
            "--no-checkout",
            "--depth=1",
            "--single-branch",
            "--no-tags",
            "--branch",
            bundle_tag,
            &format!("{REPOSITORY}.git"),
        ])
        .arg(&checkout)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()?;
    if !clone_out.status.success() {
        return Err("git clone firmware bundle failed".into());
    }
    let show_out = std::process::Command::new("git")
        .arg("-C")
        .arg(&checkout)
        .args(["show", &format!("HEAD:{RELEASE_FILE}")])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()?;
    if !show_out.status.success() {
        return Err("git show firmware bundle failed".into());
    }
    if show_out.stdout.len() > 16 * 1024 * 1024 + 65536 {
        return Err("Архив прошивок превышает допустимый размер".into());
    }
    Ok(show_out.stdout)
}

fn validate_release_candidate(
    bytes: &[u8],
    expected_version: &str,
    expected_commit: Option<&str>,
) -> Result<firmware_kit::FactoryImage, String> {
    if bytes.len() > 16 * 1024 * 1024 + 65536 {
        return Err("Архив прошивок превышает допустимый размер".into());
    }
    let bundle = firmware_kit::read_kit(bytes)?;
    if bundle.version != expected_version {
        return Err("Версия архива прошивок не совпадает с версией панели".into());
    }
    if let Some(rev) = expected_commit {
        if bundle.source_commit != rev {
            return Err("Комплект прошивки собран для другой ревизии панели".into());
        }
    }
    Ok(bundle)
}

fn firmware_http_urls(version: &str, base_override: Option<&str>) -> Vec<(&'static str, String)> {
    if let Some(base) = base_override
        .map(str::trim)
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty())
    {
        return vec![("Custom release base", format!("{base}/{RELEASE_FILE}"))];
    }
    vec![
        (
            "GitHub Release",
            format!("{REPOSITORY}/releases/download/firmware-v{version}/{RELEASE_FILE}"),
        ),
        (
            "GitHub raw tag",
            format!("https://raw.githubusercontent.com/TeenKode/Termokontur/refs/tags/firmware-bundle-v{version}/{RELEASE_FILE}"),
        ),
    ]
}

async fn download_firmware_release(
    expected_commit: Option<&str>,
) -> Result<(Vec<u8>, firmware_kit::FactoryImage), String> {
    if let Some(rev) = expected_commit {
        if !sha_valid(rev) {
            return Err("В запросе указана некорректная ревизия панели".into());
        }
    }
    let version = env!("CARGO_PKG_VERSION");
    let bundle_tag = format!("firmware-bundle-v{version}");
    let base_override = std::env::var("TERMOKONTUR_RELEASE_BASE_URL").ok();
    let http_sources = firmware_http_urls(version, base_override.as_deref());

    let client = Client::builder()
        .timeout(Duration::from_secs(18))
        .redirect(reqwest::redirect::Policy::default())
        .build()
        .map_err(|e| e.to_string())?;

    async fn download_url(client: &Client, url: &str) -> Result<Vec<u8>, String> {
        let resp = client.get(url).send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
        if bytes.len() > 16 * 1024 * 1024 + 65536 {
            return Err("Архив прошивок превышает допустимый размер".into());
        }
        Ok(bytes.to_vec())
    }

    for (_source_name, url) in &http_sources {
        if let Ok(raw) = download_url(&client, url).await {
            if let Ok(bundle) = validate_release_candidate(&raw, version, expected_commit) {
                return Ok((raw, bundle));
            }
        }
    }

    let tag_for_git = bundle_tag.clone();
    if let Ok(Ok(raw)) = tokio::task::spawn_blocking(move || fetch_git_bundle(&tag_for_git)).await {
        if let Ok(bundle) = validate_release_candidate(&raw, version, expected_commit) {
            return Ok((raw, bundle));
        }
    }

    Err("Готовый комплект прошивки не получен ни из одного источника.".into())
}

async fn store_firmware_release(
    db_path: PathBuf,
    bytes: Vec<u8>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let version = env!("CARGO_PKG_VERSION");
    tokio::task::spawn_blocking(move || -> Result<(), Box<dyn Error + Send + Sync>> {
        let parent = db_path.parent().unwrap_or_else(|| Path::new("."));
        let firmware_dir = parent.join("firmware");
        fs::create_dir_all(&firmware_dir)?;
        let target_path = firmware_dir.join(format!("{version}.zip"));
        let hex = crate::auth::random_hex(6).map_err(|e| e.to_string())?;
        let temp_path = firmware_dir.join(format!(".{version}.tmp.{}.{hex}", std::process::id()));
        let write_res = (|| -> Result<(), Box<dyn Error + Send + Sync>> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_path)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp_path, &target_path)?;
            Ok(())
        })();
        if write_res.is_err() {
            let _ = fs::remove_file(&temp_path);
        }
        write_res
    })
    .await?
}

pub(crate) async fn fetch_firmware_cli(
    db_path: PathBuf,
    revision: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let (bytes, _) = download_firmware_release(Some(revision))
        .await
        .map_err(|msg| -> Box<dyn Error + Send + Sync> { msg.into() })?;
    store_firmware_release(db_path, bytes).await
}

pub(crate) async fn firmware_retry(db_path: PathBuf) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let Ok(_guard) = firmware_lock().try_lock() else {
        return Ok(Json(json!({"status": "loading"})).into_response());
    };
    let (bytes, _bundle) = match download_firmware_release(None).await {
        Ok(res) => res,
        Err(_) => {
            return Ok((
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": "Сервер не получил комплект. Скачайте ZIP с GitHub и загрузите его в панель."})),
            )
                .into_response());
        }
    };

    if store_firmware_release(db_path, bytes).await.is_err() {
        return Ok((
            StatusCode::BAD_GATEWAY,
            Json(json!({"detail": "Сервер не получил комплект. Скачайте ZIP с GitHub и загрузите его в панель."})),
        )
            .into_response());
    }

    Ok(Json(json!({"status": "ready"})).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sha_valid() {
        assert!(sha_valid("a".repeat(40).as_str()));
        assert!(!sha_valid("a".repeat(39).as_str()));
        assert!(!sha_valid("A".repeat(40).as_str()));
    }

    #[test]
    fn test_version_order() {
        assert!(version_order("1.45.1").unwrap() > version_order("1.44.9").unwrap());
        assert!(version_order("0.1.4").is_ok());
        assert!(version_order("invalid").is_err());
    }

    #[test]
    fn test_read_source_version() {
        let text = "__version__ = \"1.45.1\"\n";
        assert_eq!(read_source_version(text).unwrap(), "1.45.1");
    }

    #[test]
    fn test_cyrillic_update_status_over_12kb_does_not_panic() {
        let dir = std::env::temp_dir().join(format!(
            "tk_net_ops_utf8_{}_{}",
            std::process::id(),
            crate::auth::random_hex(4).unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let status_path = dir.join("update-status.json");

        // Odd ASCII prefix + 2-byte Cyrillic 'Я' ensures byte offset 12000 is NOT a char boundary
        let prefix = r#"{"state":"failed","phase":"failed","message":""#;
        assert_eq!(prefix.len() % 2, 0);
        let prefix_odd = format!(" {prefix}");
        assert_eq!(prefix_odd.len() % 2, 1);
        let big = format!("{prefix_odd}{}\"}}", "Я".repeat(7500));
        assert!(big.len() > 15000);
        assert!(!big.is_char_boundary(12000));
        fs::write(&status_path, &big).unwrap();

        let slice = updates_http::read_status_prefix(&status_path, 12000).unwrap();
        assert_eq!(slice.len(), 11999);
        // Truncated JSON fails to parse cleanly instead of panicking on UTF-8 slice
        assert!(serde_json::from_str::<Value>(&slice).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_firmware_http_urls_supports_release_base_override() {
        let default_urls = firmware_http_urls("1.47.0", None);
        assert_eq!(default_urls.len(), 2);
        assert!(default_urls[0]
            .1
            .ends_with("/releases/download/firmware-v1.47.0/termokontur-firmware.zip"));
        assert!(default_urls[1]
            .1
            .ends_with("/refs/tags/firmware-bundle-v1.47.0/termokontur-firmware.zip"));

        let custom_urls = firmware_http_urls("1.47.0", Some("http://127.0.0.1:18999/"));
        assert_eq!(
            custom_urls,
            vec![(
                "Custom release base",
                "http://127.0.0.1:18999/termokontur-firmware.zip".to_owned()
            )]
        );
    }

    #[tokio::test]
    async fn test_firmware_retry_returns_loading_when_lock_held() {
        let _held = firmware_lock().lock().await;
        let resp = firmware_retry(PathBuf::from("/tmp/unused-retry.sqlite3"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        let val: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(val, json!({"status": "loading"}));
    }
}
