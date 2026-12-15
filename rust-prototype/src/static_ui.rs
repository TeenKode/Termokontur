use axum::{
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use std::{
    env,
    fs,
    path::{Path, PathBuf},
};

fn static_dir() -> PathBuf {
    if let Ok(dir) = env::var("TERMOKONTUR_STATIC_DIR") {
        let p = PathBuf::from(dir);
        if p.exists() {
            return p;
        }
    }
    let local = Path::new("termokontur/static");
    if local.exists() {
        return local.to_path_buf();
    }
    let parent = Path::new("../termokontur/static");
    if parent.exists() {
        return parent.to_path_buf();
    }
    let cargo_parent = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().join("termokontur/static");
    if cargo_parent.exists() {
        return cargo_parent;
    }
    cargo_parent
}

fn firmware_debug_path() -> PathBuf {
    let s_dir = static_dir();
    let parent_dir = s_dir.parent().unwrap_or(&s_dir);
    let candidate1 = parent_dir.join("firmware-debug.html");
    if candidate1.exists() {
        return candidate1;
    }
    let candidate2 = Path::new("termokontur/firmware-debug.html");
    if candidate2.exists() {
        return candidate2.to_path_buf();
    }
    let candidate3 = Path::new("../termokontur/firmware-debug.html");
    if candidate3.exists() {
        return candidate3.to_path_buf();
    }
    let candidate4 = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().join("termokontur/firmware-debug.html");
    if candidate4.exists() {
        return candidate4;
    }
    parent_dir.join("firmware-debug.html")
}

const ASSET_NAMES: &[&str] = &[
    "app.js", "workspace.js", "charts.js", "reports.js", "notifications.js", "updates.js", "settings.js", "max-admin.js", "school-calendar.js", "building-accounts.js", "sensors.js", "sensor-onboarding.js",
    "sensor-usb.mjs", "firmware-debug.mjs", "firmware-test.mjs", "firmware-delivery.mjs", "sensor-log.mjs",
    "vendor/esptool.bundle.js", "style.css", "max-pairing.css", "maintenance.css", "feedback.css", "overview.css", "theme.css", "overview-history.css", "notifications.css", "reading-history.css", "sensors.css", "max-staff.css", "reports.css", "charts.css", "thermal-design.css", "thermal-brand.svg", "fonts/Manrope.ttf", "fonts/JetBrainsMono.ttf", "theme.js", "icon-32.png", "icon-192.png",
];

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

fn asset_fingerprint() -> &'static str {
    static FINGERPRINT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    FINGERPRINT.get_or_init(|| {
        let s_dir = static_dir();
        let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
        for name in ASSET_NAMES {
            let p = s_dir.join(name);
            if let Ok(bytes) = fs::read(&p) {
                hasher.update(&bytes);
            }
        }
        let digest = hasher.finish();
        hex_encode(digest.as_ref())[..16].to_string()
    })
}

fn html_page(path: &Path) -> Response {
    let html = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let version = env!("CARGO_PKG_VERSION");
    let firmware_url = format!(
        "https://github.com/TeenKode/Termokontur/releases/download/firmware-v{}/termokontur-firmware.zip",
        version
    );

    let html = html
        .replace("\r\n", "\n")
        .replace("__ASSET_FINGERPRINT__", asset_fingerprint())
        .replace("__APP_VERSION__", version)
        .replace("__FIRMWARE_RELEASE_URL__", &firmware_url);

    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, "text/html; charset=utf-8".parse().unwrap());
    headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    (headers, html).into_response()
}

pub(super) fn index_html() -> Response {
    let p = static_dir().join("index.html");
    html_page(&p)
}

pub(super) fn firmware_debug_html() -> Response {
    let p = firmware_debug_path();
    html_page(&p)
}

pub(super) fn static_asset(rel_path: &str) -> Response {
    if rel_path.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    if rel_path.contains('\\') || rel_path.contains("..") || rel_path.starts_with('/') {
        return StatusCode::NOT_FOUND.into_response();
    }
    for b in rel_path.bytes() {
        if b < 32 || b == 127 {
            return StatusCode::NOT_FOUND.into_response();
        }
    }

    let s_dir = match fs::canonicalize(static_dir()) {
        Ok(p) => p,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };

    let target = s_dir.join(rel_path);
    let canonical_target = match fs::canonicalize(&target) {
        Ok(p) => p,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };

    if !canonical_target.starts_with(&s_dir) {
        return StatusCode::NOT_FOUND.into_response();
    }

    if !canonical_target.is_file() {
        return StatusCode::NOT_FOUND.into_response();
    }

    let bytes = match fs::read(&canonical_target) {
        Ok(b) => b,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };

    let ext = canonical_target
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    let content_type = match ext.as_str() {
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "ttf" => "font/ttf",
        "html" => "text/html; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    };

    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, content_type.parse().unwrap());
    headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    (headers, bytes).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_path_validation() {
        let res = static_asset("..");
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        let res = static_asset("../secret");
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        let res = static_asset("/etc/passwd");
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        let res = static_asset("foo\\bar");
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }
}
