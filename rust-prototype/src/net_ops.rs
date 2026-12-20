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

pub(super) fn sha_valid(s: &str) -> bool {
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

// A revision file describes the installed sources, not necessarily the running executable.
// In particular, never use the local binary's version as the stable channel version.
fn compare_stable(installed: Option<&str>, stable_sha: &str, local: &str, remote: &str)
    -> Result<(Option<bool>, String), ()> {
    use std::cmp::Ordering;
    let order = version_order(remote)?.cmp(&version_order(local)?);
    if installed == Some(stable_sha) {
        return Ok(if order == Ordering::Equal {
            (Some(false), "Установлена последняя сборка.".into())
        } else {
            (None,format!("Номер установленной сборки совпадает со stable, но версия работающего сервера {local} отличается от версии stable {remote}. Проверьте установленный бинарник и installed-revision."))
        });
    }
    Ok(match order {
        Ordering::Less => (Some(false),format!("Установленная версия {local} новее стабильной {remote}.")),
        Ordering::Equal if installed.is_none() => (None, "Версии совпадают. Номер установленной сборки неизвестен; сравнить сборки нельзя.".into()),
        _ => (Some(true), "Доступно обновление.".into()),
    })
}

pub(super) async fn update_check(db_path: PathBuf) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let base_json = tokio::task::spawn_blocking(move || updates_http::status_value(&db_path)).await?;
    let mut result_obj = match base_json {
        Value::Object(map) => map,
        _ => return Ok(Json(base_json).into_response()),
    };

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
    let version_url = GITHUB_VERSION.replace("{sha}", &sha);
    let version_result = async {
        let response = client.get(version_url)
            .header("User-Agent", "termokontur").timeout(Duration::from_secs(6)).send().await?
            .error_for_status()?;
        let remote = read_source_version(&response.text().await?).map_err(|_| "Invalid version")?;
        let installed = result_obj.get("installed_revision").and_then(Value::as_str);
        let (available, message) = compare_stable(installed, &sha, env!("CARGO_PKG_VERSION"), &remote)
            .map_err(|_| "Invalid version order")?;
        Ok::<_, Box<dyn Error + Send + Sync>>((remote, available, message))
    }.await;
    let message = match version_result {
        Ok((remote, available, message)) => {
            result_obj.insert("latest_version".into(), json!(remote));
            result_obj.insert("available".into(), json!(available));
            message
        }
        Err(_) => {
            result_obj.insert("latest_version".into(), json!(null));
            result_obj.insert("available".into(), json!(null));
            "Не удалось определить версию в стабильном канале. Повторите проверку.".to_owned()
        }
    };
    if !matches!(result_obj.get("state").and_then(Value::as_str), Some("queued" | "installing")) {
        result_obj.insert("message".into(), json!(message));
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
    fn stable_version_is_observed_not_assumed_from_local_binary() {
        for (recorded, local, remote, expected) in [
            (Some("stable"),"1.47.3","1.47.2",None), (Some("stable"),"1.47.1","1.47.2",None),
            (Some("stable"),"1.47.2","1.47.2",Some(false)), (None,"1.47.2","1.47.2",None),
            (Some("older"),"1.47.1","1.47.2",Some(true)), (Some("newer"),"1.47.3","1.47.2",Some(false)),
            (Some("another"),"1.47.2","1.47.2",Some(true)),
        ] {
            assert_eq!(compare_stable(recorded,"stable",local,remote).unwrap().0,expected);
        }
        assert!(compare_stable(Some("stable"),"stable","1.47.3","not-a-version").is_err());
    }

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
