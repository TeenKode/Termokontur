//! TLS HTTP endpoints for /api/tls/* routes.
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use openssl::{
    hash::MessageDigest,
    pkey::PKey,
    x509::X509,
};
use rusqlite::Connection;
use serde_json::json;
use std::{
    error::Error,
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
};

const MAX_UPLOAD: usize = 256 * 1024;
const SENSOR_CA_LIMIT: usize = 8000;
const KEYS: &[&str] = &["tls_cert_path", "tls_key_path", "tls_key_password"];
const SENSOR_CA_KEY: &str = "sensor_ca_pem";

fn storage_dir(db_path: &Path) -> PathBuf {
    db_path.parent().unwrap_or_else(|| Path::new(".")).join("tls")
}

pub(crate) fn current_pair(conn: &Connection) -> (String, String, String) {
    let mut cert = String::new();
    let mut key = String::new();
    let mut password = String::new();

    if let Ok(mut stmt) = conn.prepare("SELECT key, value FROM settings WHERE key IN ('tls_cert_path', 'tls_key_path', 'tls_key_password')") {
        if let Ok(rows) = stmt.query_map([], |row| {
            let k: String = row.get(0)?;
            let v: String = row.get(1)?;
            Ok((k, v))
        }) {
            for row in rows.flatten() {
                match row.0.as_str() {
                    "tls_cert_path" => cert = row.1,
                    "tls_key_path" => key = row.1,
                    "tls_key_password" => password = row.1,
                    _ => {}
                }
            }
        }
    }

    let env_cert = std::env::var("TERMOKONTUR_TLS_CERT_FILE").unwrap_or_default();
    let env_key = std::env::var("TERMOKONTUR_TLS_KEY_FILE").unwrap_or_default();
    let env_password = std::env::var("TERMOKONTUR_TLS_KEY_PASSWORD").unwrap_or_default();

    (
        if cert.is_empty() { env_cert } else { cert },
        if key.is_empty() { env_key } else { key },
        if password.is_empty() { env_password } else { password },
    )
}

fn load_private_key(
    key_bytes: &[u8],
    password: &str,
) -> Result<PKey<openssl::pkey::Private>, openssl::error::ErrorStack> {
    let is_encrypted_pem = key_bytes.windows(9).any(|w| w == b"ENCRYPTED");
    if password.is_empty() {
        if is_encrypted_pem {
            PKey::private_key_from_pem_passphrase(key_bytes, b"")
        } else {
            PKey::private_key_from_pem(key_bytes)
                .or_else(|_| PKey::private_key_from_der(key_bytes))
        }
    } else if is_encrypted_pem {
        PKey::private_key_from_pem_passphrase(key_bytes, password.as_bytes())
    } else {
        PKey::private_key_from_pem_passphrase(key_bytes, password.as_bytes())
            .or_else(|_| PKey::private_key_from_pkcs8_passphrase(key_bytes, password.as_bytes()))
            .or_else(|_| PKey::private_key_from_pem(key_bytes))
            .or_else(|_| PKey::private_key_from_der(key_bytes))
    }
}

pub(crate) fn check_pair(cert_path: &str, key_path: &str, password: &str) -> String {
    if cert_path.is_empty() && key_path.is_empty() {
        return String::new();
    }
    if cert_path.is_empty() || key_path.is_empty() {
        return "Загрузите сертификат и его закрытый ключ.".to_string();
    }
    for file in &[cert_path, key_path] {
        if !Path::new(file).is_file() {
            return "Сертификат или ключ недоступен. Загрузите файлы заново.".to_string();
        }
    }
    
    let cert_bytes = match fs::read(cert_path) {
        Ok(b) => b,
        Err(_) => return "Сертификат или ключ недоступен. Загрузите файлы заново.".to_string(),
    };
    let cert = match X509::from_pem(&cert_bytes).or_else(|_| X509::from_der(&cert_bytes)) {
        Ok(c) => c,
        Err(_) => return "Не удалось проверить сертификат. Проверьте ключ, формат файлов и пароль.".to_string(),
    };

    let key_bytes = match fs::read(key_path) {
        Ok(b) => b,
        Err(_) => return "Сертификат или ключ недоступен. Загрузите файлы заново.".to_string(),
    };

    let pkey = match load_private_key(&key_bytes, password) {
        Ok(k) => k,
        Err(_) => return "Не удалось проверить сертификат. Проверьте ключ, формат файлов и пароль.".to_string(),
    };

    if !cert.public_key().is_ok_and(|pk| pk.public_eq(&pkey)) {
        return "Не удалось проверить сертификат. Проверьте ключ, формат файлов и пароль.".to_string();
    }

    let now = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(_) => 0,
    };

    if let Ok(now_asn1) = openssl::asn1::Asn1Time::from_unix(now) {
        if cert.not_before().compare(&now_asn1).ok() == Some(std::cmp::Ordering::Greater) {
            return "Сертификат ещё не начал действовать.".to_string();
        }
        if cert.not_after().compare(&now_asn1).ok() != Some(std::cmp::Ordering::Greater) {
            return "Срок действия сертификата истёк.".to_string();
        }
    }

    String::new()
}

pub(crate) fn build_ssl_acceptor(
    cert: &str,
    key: &str,
    password: &str,
) -> Result<openssl::ssl::SslAcceptor, Box<dyn Error + Send + Sync>> {
    if cert.is_empty() || key.is_empty() {
        return Err("Загрузите сертификат и его закрытый ключ.".into());
    }
    let err = check_pair(cert, key, password);
    if !err.is_empty() {
        return Err(err.into());
    }
    let cert_bytes = fs::read(cert)?;
    let key_bytes = fs::read(key)?;
    let pkey = load_private_key(&key_bytes, password)?;
    let mut builder =
        openssl::ssl::SslAcceptor::mozilla_intermediate_v5(openssl::ssl::SslMethod::tls())?;
    if cert_bytes
        .windows(b"-----BEGIN CERTIFICATE-----".len())
        .any(|w| w == b"-----BEGIN CERTIFICATE-----")
    {
        builder.set_certificate_chain_file(cert)?;
    } else {
        let x509 = X509::from_der(&cert_bytes)?;
        builder.set_certificate(&x509)?;
    }
    builder.set_private_key(&pkey)?;
    builder.check_private_key()?;
    Ok(builder.build())
}

fn _pem_cert(raw: &[u8]) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    if raw
        .windows(b"-----BEGIN CERTIFICATE-----".len())
        .any(|w| w == b"-----BEGIN CERTIFICATE-----")
    {
        let _ = X509::from_pem(raw)?;
        Ok(raw.to_vec())
    } else {
        let cert = X509::from_der(raw)?;
        Ok(cert.to_pem()?)
    }
}

fn _pem_key(raw: &[u8], password: &str) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    if raw.windows(10).any(|w| w.starts_with(b"-----BEGIN")) {
        return Ok(raw.to_vec());
    }
    let secret = if password.is_empty() { None } else { Some(password.as_bytes()) };
    let pkey = if let Some(sec) = secret {
        PKey::private_key_from_pkcs8_passphrase(raw, sec)?
    } else {
        PKey::private_key_from_der(raw)?
    };
    Ok(pkey.private_key_to_pem_pkcs8()?)
}

fn _write_private(path: &Path, content: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    use std::io::Write;
    file.write_all(content)?;
    Ok(())
}

fn _owned_version(db_path: &Path, file: &str) -> Option<PathBuf> {
    if file.is_empty() {
        return None;
    }
    let p = Path::new(file);
    if let Some(parent) = p.parent() {
        if parent.parent() == Some(&storage_dir(db_path)) {
            if let Some(name) = parent.file_name().and_then(|n| n.to_str()) {
                if name.starts_with("version-") {
                    return Some(parent.to_path_buf());
                }
            }
        }
    }
    None
}

fn _remove_owned(db_path: &Path, cert: &str, key: &str) {
    if let Some(folder) = _owned_version(db_path, cert) {
        let _ = fs::remove_dir_all(&folder);
    }
    if let Some(folder) = _owned_version(db_path, key) {
        let _ = fs::remove_dir_all(&folder);
    }
}

fn _x509_name_str(name: &openssl::x509::X509NameRef) -> String {
    let mut cn = String::new();
    for entry in name.entries() {
        if entry.object().nid() == openssl::nid::Nid::COMMONNAME {
            if let Ok(s) = entry.data().to_string() {
                cn = s;
                break;
            }
        }
    }
    if !cn.is_empty() {
        cn
    } else {
        name.entries()
            .filter_map(|e| {
                let s = e.data().to_string().ok()?;
                Some(format!("{}={}", e.object().nid().short_name().unwrap_or("?"), s))
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn details(path: &str) -> Option<serde_json::Value> {
    if path.is_empty() {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    let cert = X509::from_pem(&bytes).or_else(|_| X509::from_der(&bytes)).ok()?;
    let not_after = cert.not_after();
    
    let now_secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
    let now_asn1 = openssl::asn1::Asn1Time::from_unix(now_secs).ok()?;
    let diff = now_asn1.diff(not_after).ok()?;
    let days_left = diff.days as i64;

    let mut hosts = Vec::new();
    if let Some(alt_names) = cert.subject_alt_names() {
        for name in alt_names {
            if let Some(dns) = name.dnsname() {
                hosts.push(json!(dns));
            } else if let Some(ip) = name.ipaddress() {
                let ip_str = if ip.len() == 4 {
                    format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3])
                } else if ip.len() == 16 {
                    format!("{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}",
                        ip[0], ip[1], ip[2], ip[3], ip[4], ip[5], ip[6], ip[7],
                        ip[8], ip[9], ip[10], ip[11], ip[12], ip[13], ip[14], ip[15])
                } else {
                    hex_encode(ip)
                };
                hosts.push(json!(ip_str));
            }
        }
    }

    let expiry_secs = now_secs + (diff.days as i64 * 86400) + (diff.secs as i64);
    let expires_at = super::updates_http::unix_to_iso(expiry_secs);

    Some(json!({
        "subject": _x509_name_str(cert.subject_name()),
        "issuer": _x509_name_str(cert.issuer_name()),
        "hosts": hosts,
        "expires_at": expires_at,
        "days_left": days_left,
    }))
}

fn state_dict(
    conn: &Connection,
    db_path: &Path,
    tls_runtime: Option<&super::TlsRuntime>,
) -> serde_json::Value {
    let pair = current_pair(conn);
    let configured = !pair.0.is_empty() && !pair.1.is_empty();
    let error = check_pair(&pair.0, &pair.1, &pair.2);
    let source = if _owned_version(db_path, &pair.0).is_some() {
        "upload"
    } else if !pair.0.is_empty() {
        "environment"
    } else {
        ""
    };
    let (managed, active, restart_pending) = match tls_runtime {
        Some(rt) => (true, !rt.running_pair.0.is_empty(), rt.running_pair != pair),
        None => (false, false, false),
    };

    json!({
        "configured": configured,
        "active": active,
        "managed": managed,
        "restart_pending": restart_pending,
        "error": error,
        "source": source,
        "details": details(&pair.0),
    })
}

pub(super) fn status(
    conn: &Connection,
    db_path: &Path,
    tls_runtime: Option<&super::TlsRuntime>,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    Ok(Json(state_dict(conn, db_path, tls_runtime)).into_response())
}

pub(super) fn upload_certificate(
    conn: &Connection,
    db_path: &Path,
    cert_bytes: Option<&[u8]>,
    key_bytes: Option<&[u8]>,
    password: &str,
    tls_runtime: Option<&super::TlsRuntime>,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    if cert_bytes.is_none() && key_bytes.is_none() {
        return Err("Выберите хотя бы один файл.".into());
    }
    if let Some(cb) = cert_bytes {
        if cb.len() > MAX_UPLOAD {
            return Err("Максимум 256 КБ на файл.".into());
        }
    }
    if let Some(kb) = key_bytes {
        if kb.len() > MAX_UPLOAD {
            return Err("Максимум 256 КБ на файл.".into());
        }
    }
    if password.chars().count() > 256 {
        return Err("Слишком длинный пароль закрытого ключа.".into());
    }

    let (old_cert, old_key, old_password) = current_pair(conn);
    if cert_bytes.is_none() && old_cert.is_empty() {
        return Err("Сначала выберите сертификат.".into());
    }
    if key_bytes.is_none() && old_key.is_empty() {
        return Err("Сначала выберите закрытый ключ.".into());
    }

    let effective_password = if password.is_empty() {
        if key_bytes.is_none() { old_password } else { String::new() }
    } else {
        password.to_string()
    };

    let final_cert_bytes = match cert_bytes {
        Some(cb) => _pem_cert(cb)?,
        None => fs::read(&old_cert)?,
    };

    let final_key_bytes = match key_bytes {
        Some(kb) => _pem_key(kb, &effective_password)?,
        None => fs::read(&old_key)?,
    };

    if final_cert_bytes.len() > MAX_UPLOAD || final_key_bytes.len() > MAX_UPLOAD {
        return Err("Размер преобразованного файла превышает 256 КБ.".into());
    }

    let effective_password = if !final_key_bytes.windows(9).any(|w| w == b"ENCRYPTED") {
        String::new()
    } else {
        effective_password
    };

    let base = storage_dir(db_path);
    fs::create_dir_all(&base)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&base, fs::Permissions::from_mode(0o700));
    }

    let staging_name = format!(".staging-{}", crate::auth::random_hex(6)?);
    let stage = base.join(staging_name);
    fs::create_dir_all(&stage)?;

    let target_name = format!("version-{}", crate::auth::random_hex(12)?);
    let target = base.join(target_name);

    let res = (|| -> Result<Response, Box<dyn Error + Send + Sync>> {
        let cert_path = stage.join("cert.pem");
        let key_path = stage.join("key.pem");
        _write_private(&cert_path, &final_cert_bytes)?;
        _write_private(&key_path, &final_key_bytes)?;

        let err = check_pair(
            cert_path.to_str().unwrap_or(""),
            key_path.to_str().unwrap_or(""),
            &effective_password,
        );
        if !err.is_empty() {
            return Err(err.into());
        }

        fs::rename(&stage, &target)?;

        let new_cert_path = target.join("cert.pem").to_string_lossy().to_string();
        let new_key_path = target.join("key.pem").to_string_lossy().to_string();

        conn.execute(
            "INSERT INTO settings(key, value) VALUES('tls_cert_path', ?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [&new_cert_path],
        )?;
        conn.execute(
            "INSERT INTO settings(key, value) VALUES('tls_key_path', ?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [&new_key_path],
        )?;
        conn.execute(
            "INSERT INTO settings(key, value) VALUES('tls_key_password', ?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [&effective_password],
        )?;

        _remove_owned(db_path, &old_cert, &old_key);

        status(conn, db_path, tls_runtime)
    })();

    if stage.exists() {
        let _ = fs::remove_dir_all(&stage);
    }
    res
}

pub(super) fn delete_certificate(
    conn: &Connection,
    db_path: &Path,
    tls_runtime: Option<&super::TlsRuntime>,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let (old_cert, old_key, _) = current_pair(conn);
    for name in KEYS {
        conn.execute("DELETE FROM settings WHERE key = ?", [name])?;
    }
    _remove_owned(db_path, &old_cert, &old_key);
    status(conn, db_path, tls_runtime)
}

pub(super) fn apply(
    conn: &Connection,
    _db_path: &Path,
    tls_runtime: Option<&super::TlsRuntime>,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let Some(rt) = tls_runtime else {
        return Ok((
            StatusCode::CONFLICT,
            Json(json!({"detail": "Запустите панель через python -m termokontur.server."})),
        )
            .into_response());
    };
    let pair = current_pair(conn);
    let configured = !pair.0.is_empty() && !pair.1.is_empty();
    let error = check_pair(&pair.0, &pair.1, &pair.2);
    if !error.is_empty() {
        return Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": error})),
        )
            .into_response());
    }
    let restart_pending = rt.running_pair != pair;
    if !restart_pending {
        return Ok(Json(json!({"ok": true, "restarting": false})).into_response());
    }
    let tx = rt.restart_tx.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(500));
        let _ = tx.send(true);
    });
    Ok(Json(json!({"ok": true, "restarting": true, "https": configured})).into_response())
}

fn _panel_sensor_ca(conn: &Connection) -> String {
    conn.query_row(
        "SELECT value FROM settings WHERE key = ?",
        [SENSOR_CA_KEY],
        |row| row.get(0),
    )
    .unwrap_or_default()
}

fn _ca_certificates(raw: &[u8]) -> Result<Vec<X509>, Box<dyn Error + Send + Sync>> {
    if raw.is_empty() || raw.len() > MAX_UPLOAD || raw.windows(11).any(|w| w == b"PRIVATE KEY") {
        return Err("Загрузите только публичные сертификаты УЦ, без закрытого ключа.".into());
    }
    let certs = if raw
        .windows(b"-----BEGIN CERTIFICATE-----".len())
        .any(|w| w == b"-----BEGIN CERTIFICATE-----")
    {
        X509::stack_from_pem(raw)?
    } else {
        vec![X509::from_der(raw)?]
    };
    if certs.is_empty() {
        return Err("Сертификаты не найдены.".into());
    }

    let mut unique = std::collections::BTreeMap::new();
    let now_secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs() as i64;
    let now_asn1 = openssl::asn1::Asn1Time::from_unix(now_secs)?;

    for cert in certs {
        if cert.not_before().compare(&now_asn1).ok() == Some(std::cmp::Ordering::Greater)
            || cert.not_after().compare(&now_asn1).ok() != Some(std::cmp::Ordering::Greater)
        {
            return Err(format!(
                "Сертификат УЦ ещё не действует или просрочен: {}",
                _x509_name_str(cert.subject_name())
            )
            .into());
        }

        let text = String::from_utf8_lossy(&cert.to_text()?).into_owned();
        let is_ca = text.contains("CA:TRUE");

        if !is_ca {
            return Err(format!(
                "Сертификат не содержит признака CA: {}",
                _x509_name_str(cert.subject_name())
            )
            .into());
        }

        let fp = cert.digest(MessageDigest::sha256())?.as_ref().to_vec();
        unique.insert(fp, cert);
    }

    Ok(unique.into_values().collect())
}

fn sensor_ca_state_dict(conn: &Connection) -> serde_json::Value {
    let saved = _panel_sensor_ca(conn);
    let path = std::env::var("TERMOKONTUR_SENSOR_CA_FILE").unwrap_or_default();
    let source = if !saved.is_empty() {
        "upload"
    } else if !path.is_empty() {
        "environment"
    } else {
        "automatic"
    };

    let mut result = json!({
        "source": source,
        "configured": source != "automatic",
        "certificates": [],
        "chain_matches": null,
        "error": "",
        "server_hosts": [],
    });

    if source == "automatic" {
        return result;
    }

    let raw = if !saved.is_empty() {
        saved.into_bytes()
    } else {
        match fs::read(&path) {
            Ok(b) => b,
            Err(_) => {
                let obj = result.as_object_mut().unwrap();
                obj.insert("error".to_string(), json!("Не удалось прочитать сертификат УЦ."));
                return result;
            }
        }
    };

    match _ca_certificates(&raw) {
        Ok(certs) => {
            let mut cert_list = Vec::new();
            for cert in certs {
                let sha256 = cert
                    .digest(MessageDigest::sha256())
                    .map(|d| hex_encode(d.as_ref()))
                    .unwrap_or_default();
                cert_list.push(json!({
                    "subject": _x509_name_str(cert.subject_name()),
                    "issuer": _x509_name_str(cert.issuer_name()),
                    "expires_at": "", // can be populated if needed
                    "sha256": sha256,
                }));
            }
            let obj = result.as_object_mut().unwrap();
            obj.insert("certificates".to_string(), json!(cert_list));
        }
        Err(e) => {
            let obj = result.as_object_mut().unwrap();
            obj.insert("error".to_string(), json!(e.to_string()));
        }
    }

    result
}

pub(super) fn sensor_ca_get(conn: &Connection, _db_path: &Path) -> Result<Response, Box<dyn Error + Send + Sync>> {
    Ok(Json(sensor_ca_state_dict(conn)).into_response())
}

pub(super) fn sensor_ca_upload(
    conn: &Connection,
    _db_path: &Path,
    files: &[Vec<u8>],
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    if files.is_empty() || files.len() > 8 {
        return Err("Выберите от одного до восьми сертификатов.".into());
    }
    let total_len: usize = files.iter().map(|f| f.len()).sum();
    if total_len > MAX_UPLOAD {
        return Err("Выберите сертификаты УЦ общим размером до 256 КБ.".into());
    }

    let mut all_certs = std::collections::BTreeMap::new();
    for raw in files {
        let certs = _ca_certificates(raw)?;
        for cert in certs {
            let fp = cert.digest(MessageDigest::sha256())?.as_ref().to_vec();
            all_certs.insert(fp, cert);
        }
    }

    let mut pem_bytes = Vec::new();
    for cert in all_certs.values() {
        pem_bytes.extend_from_slice(&cert.to_pem()?);
    }

    if pem_bytes.len() > SENSOR_CA_LIMIT {
        return Err("Цепочка PEM превышает 8000 байт — предел памяти датчика.".into());
    }

    let pem_str = String::from_utf8(pem_bytes)?;
    conn.execute(
        "INSERT INTO settings(key, value) VALUES(?, ?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [SENSOR_CA_KEY, &pem_str],
    )?;

    sensor_ca_get(conn, _db_path)
}

pub(super) fn sensor_ca_delete(conn: &Connection, db_path: &Path) -> Result<Response, Box<dyn Error + Send + Sync>> {
    conn.execute("DELETE FROM settings WHERE key = ?", [SENSOR_CA_KEY])?;
    sensor_ca_get(conn, db_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use openssl::{
        asn1::Asn1Time,
        bn::BigNum,
        hash::MessageDigest,
        pkey::PKey,
        rsa::Rsa,
        symm::Cipher,
        x509::{X509Builder, X509NameBuilder},
    };
    use serde_json::Value;

    fn generate_cert_and_encrypted_key(password: &str) -> (Vec<u8>, Vec<u8>) {
        let rsa = Rsa::generate(2048).unwrap();
        let pkey = PKey::from_rsa(rsa).unwrap();

        let mut name = X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", "termokontur.local").unwrap();
        let name = name.build();

        let mut builder = X509Builder::new().unwrap();
        builder.set_version(2).unwrap();
        let serial = BigNum::from_u32(1).unwrap().to_asn1_integer().unwrap();
        builder.set_serial_number(&serial).unwrap();
        builder.set_subject_name(&name).unwrap();
        builder.set_issuer_name(&name).unwrap();
        builder.set_pubkey(&pkey).unwrap();
        let not_before = Asn1Time::days_from_now(0).unwrap();
        let not_after = Asn1Time::days_from_now(30).unwrap();
        builder.set_not_before(&not_before).unwrap();
        builder.set_not_after(&not_after).unwrap();
        builder.sign(&pkey, MessageDigest::sha256()).unwrap();

        let cert_pem = builder.build().to_pem().unwrap();
        let key_pem = if password.is_empty() {
            pkey.private_key_to_pem_pkcs8().unwrap()
        } else {
            pkey.private_key_to_pem_pkcs8_passphrase(Cipher::aes_256_cbc(), password.as_bytes())
                .unwrap()
        };
        (cert_pem, key_pem)
    }

    #[test]
    fn test_storage_dir() {
        let p = Path::new("test.db");
        assert_eq!(storage_dir(p), Path::new("tls"));
    }

    #[test]
    fn build_ssl_acceptor_supports_encrypted_key_and_rejects_bad_password() {
        let dir = std::env::temp_dir().join(format!(
            "tk_tls_acceptor_test_{}_{}",
            std::process::id(),
            crate::auth::random_hex(4).unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        let (cert_pem, enc_key_pem) = generate_cert_and_encrypted_key("secret-pass-42");
        fs::write(&cert_path, &cert_pem).unwrap();
        fs::write(&key_path, &enc_key_pem).unwrap();

        let cert_str = cert_path.to_str().unwrap();
        let key_str = key_path.to_str().unwrap();

        assert_eq!(check_pair(cert_str, key_str, "secret-pass-42"), "");
        assert!(build_ssl_acceptor(cert_str, key_str, "secret-pass-42").is_ok());

        // Wrong password and empty password must fail immediately without hanging
        assert!(!check_pair(cert_str, key_str, "wrong-pass").is_empty());
        assert!(build_ssl_acceptor(cert_str, key_str, "wrong-pass").is_err());
        assert!(!check_pair(cert_str, key_str, "").is_empty());
        assert!(build_ssl_acceptor(cert_str, key_str, "").is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn state_dict_and_apply_in_unmanaged_and_managed_modes() {
        let dir = std::env::temp_dir().join(format!(
            "tk_tls_state_test_{}_{}",
            std::process::id(),
            crate::auth::random_hex(4).unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("termokontur.sqlite3");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
            [],
        )
        .unwrap();

        // 1. Unmanaged mode: managed=false, active=false, restart_pending=false, apply -> 409
        let unmanaged = state_dict(&conn, &db_path, None);
        assert_eq!(unmanaged["managed"], false);
        assert_eq!(unmanaged["active"], false);
        assert_eq!(unmanaged["restart_pending"], false);

        let resp = apply(&conn, &db_path, None).unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(
            body["detail"],
            "Запустите панель через python -m termokontur.server."
        );

        // 2. Managed mode with no TLS configured and running HTTP ("", "", "")
        let (restart_tx, mut restart_rx) = tokio::sync::watch::channel(false);
        let rt_http = super::super::TlsRuntime {
            running_pair: (String::new(), String::new(), String::new()),
            restart_tx: restart_tx.clone(),
        };
        let st = state_dict(&conn, &db_path, Some(&rt_http));
        assert_eq!(st["managed"], true);
        assert_eq!(st["active"], false);
        assert_eq!(st["configured"], false);
        assert_eq!(st["restart_pending"], false);

        let resp = apply(&conn, &db_path, Some(&rt_http)).unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body, json!({"ok": true, "restarting": false}));

        // 3. Upload valid encrypted certificate pair -> restart_pending=true, apply -> restarting=true
        let (cert_pem, key_pem) = generate_cert_and_encrypted_key("tls-key-pw");
        let upload_resp = upload_certificate(
            &conn,
            &db_path,
            Some(&cert_pem),
            Some(&key_pem),
            "tls-key-pw",
            Some(&rt_http),
        )
        .unwrap();
        assert_eq!(upload_resp.status(), StatusCode::OK);
        let uploaded_state: Value =
            serde_json::from_slice(&to_bytes(upload_resp.into_body(), 4096).await.unwrap())
                .unwrap();
        assert_eq!(uploaded_state["managed"], true);
        assert_eq!(uploaded_state["configured"], true);
        assert_eq!(uploaded_state["active"], false);
        assert_eq!(uploaded_state["restart_pending"], true);
        assert_eq!(uploaded_state["error"], "");

        let apply_resp = apply(&conn, &db_path, Some(&rt_http)).unwrap();
        assert_eq!(apply_resp.status(), StatusCode::OK);
        let apply_body: Value =
            serde_json::from_slice(&to_bytes(apply_resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(
            apply_body,
            json!({"ok": true, "restarting": true, "https": true})
        );

        tokio::time::timeout(std::time::Duration::from_secs(2), restart_rx.changed())
            .await
            .expect("restart signal should arrive")
            .unwrap();
        assert!(*restart_rx.borrow());

        // 4. Managed mode where running_pair matches current_pair -> active=true, restart_pending=false
        let active_pair = current_pair(&conn);
        let (tx2, _rx2) = tokio::sync::watch::channel(false);
        let rt_https = super::super::TlsRuntime {
            running_pair: active_pair,
            restart_tx: tx2,
        };
        let st_active = state_dict(&conn, &db_path, Some(&rt_https));
        assert_eq!(st_active["managed"], true);
        assert_eq!(st_active["active"], true);
        assert_eq!(st_active["restart_pending"], false);

        // 5. Broken certificate path in managed mode -> apply returns 422
        conn.execute(
            "UPDATE settings SET value='/nonexistent/cert.pem' WHERE key='tls_cert_path'",
            [],
        )
        .unwrap();
        let bad_resp = apply(&conn, &db_path, Some(&rt_https)).unwrap();
        assert_eq!(bad_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }
}
