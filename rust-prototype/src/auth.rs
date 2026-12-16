//! Read-only compatibility checks for existing Python credentials and sessions.
//! This module does not issue sessions or expose a network login endpoint.
use ring::{digest, hmac, pbkdf2, rand::{SecureRandom, SystemRandom}};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use std::{error::Error, io::{self, Read}, num::NonZeroU32, path::Path, time::{Duration, SystemTime, UNIX_EPOCH}};

const BASE64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn decode_hex(value: &str) -> Option<Vec<u8>> {
    if !value.is_ascii() || !value.len().is_multiple_of(2) { return None; }
    value.as_bytes().as_chunks::<2>().0.iter().map(|pair| {
        let text = std::str::from_utf8(pair).ok()?;
        u8::from_str_radix(text, 16).ok()
    }).collect()
}

fn lower_hex(value: &[u8]) -> String {
    value.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn username_valid(value: &str) -> bool {
    let bytes = value.as_bytes();
    (3..=32).contains(&bytes.len()) && bytes[0].is_ascii_lowercase()
        && bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(b))
}

pub(crate) fn base64url_random(byte_len: usize) -> Result<String, Box<dyn Error + Send + Sync>> {
    let mut bytes = vec![0u8; byte_len];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "Random generation failed")?;
    let mut out = String::with_capacity((byte_len * 4).div_ceil(3));
    let (chunks, remainder) = bytes.as_chunks::<3>();
    for &[a, b, c] in chunks {
        let (a, b, c) = (a as usize, b as usize, c as usize);
        out.push(BASE64URL[a >> 2] as char);
        out.push(BASE64URL[((a & 0x03) << 4) | (b >> 4)] as char);
        out.push(BASE64URL[((b & 0x0f) << 2) | (c >> 6)] as char);
        out.push(BASE64URL[c & 0x3f] as char);
    }
    match remainder {
        [a] => {
            let a = *a as usize;
            out.push(BASE64URL[a >> 2] as char);
            out.push(BASE64URL[(a & 0x03) << 4] as char);
        }
        [a, b] => {
            let (a, b) = (*a as usize, *b as usize);
            out.push(BASE64URL[a >> 2] as char);
            out.push(BASE64URL[((a & 0x03) << 4) | (b >> 4)] as char);
            out.push(BASE64URL[(b & 0x0f) << 2] as char);
        }
        _ => {}
    }
    Ok(out)
}

pub(crate) fn random_hex(byte_len: usize) -> Result<String, Box<dyn Error + Send + Sync>> {
    let mut bytes = vec![0u8; byte_len];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "Random generation failed")?;
    Ok(lower_hex(&bytes))
}

pub(crate) fn hash_password(password: &str) -> Result<(String, String), Box<dyn Error + Send + Sync>> {
    let mut salt = [0u8; 24];
    SystemRandom::new()
        .fill(&mut salt)
        .map_err(|_| "Random generation failed")?;
    let mut hash = [0u8; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(310_000).unwrap(),
        &salt,
        password.as_bytes(),
        &mut hash,
    );
    Ok((lower_hex(&salt), lower_hex(&hash)))
}

fn hmac_sha256_hex(secret: &str, message: &str) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    lower_hex(hmac::sign(&key, message.as_bytes()).as_ref())
}

pub(crate) fn sign_admin_cookie(conn: &Connection, secret: &str, now: i64) -> Result<String, Box<dyn Error + Send + Sync>> {
    let expires = now + 8 * 3600;
    let nonce = base64url_random(18)?;
    let payload = format!("{expires}:{nonce}");
    let epoch: i64 = conn.query_row("SELECT session_epoch FROM admin_account WHERE id=1", [], |r| r.get(0))?;
    let mac = hmac_sha256_hex(secret, &format!("{payload}:{epoch}"));
    Ok(format!("{payload}:{mac}"))
}

pub(crate) fn sign_building_cookie(
    conn: &Connection,
    secret: &str,
    username: &str,
    session_key: &str,
    now: i64,
) -> Result<String, Box<dyn Error + Send + Sync>> {
    let expires = now + 8 * 3600;
    let nonce = base64url_random(18)?;
    let payload = format!("v:{username}:{expires}:{nonce}");
    let epoch: i64 = conn.query_row("SELECT session_epoch FROM admin_account WHERE id=1", [], |r| r.get(0))?;
    let mac = hmac_sha256_hex(secret, &format!("{payload}:{epoch}:{session_key}"));
    Ok(format!("{payload}:{mac}"))
}

pub(crate) fn revoke_cookie(conn: &Connection, cookie: &str, now: i64) -> rusqlite::Result<()> {
    let parts: Vec<&str> = cookie.split(':').collect();
    let expiry_str = if parts.first() == Some(&"v") {
        parts.get(2).copied()
    } else {
        parts.first().copied()
    };
    let Some(expires) = expiry_str.and_then(|s| s.parse::<i64>().ok()) else {
        return Ok(());
    };
    let digest = lower_hex(digest::digest(&digest::SHA256, cookie.as_bytes()).as_ref());
    conn.execute("DELETE FROM session_revocations WHERE expires_at<=?", [now])?;
    conn.execute(
        "INSERT OR IGNORE INTO session_revocations VALUES(?,?)",
        rusqlite::params![digest, expires],
    )?;
    Ok(())
}

pub(crate) fn verify_password(conn: &Connection, username: &str, password: &str) -> rusqlite::Result<bool> {
    if password.chars().count() > 4096 { return Ok(false); }
    let row: Option<(String, String)> = if username.is_empty() {
        conn.query_row("SELECT salt,password_hash FROM admin_account WHERE id=1", [], |r| Ok((r.get(0)?, r.get(1)?))).optional()?
    } else {
        conn.query_row("SELECT salt,password_hash FROM building_accounts WHERE username=?", [username], |r| Ok((r.get(0)?, r.get(1)?))).optional()?
    };
    let present = row.is_some();
    let (salt, hash) = row.unwrap_or_else(|| ("00".repeat(24), "00".repeat(32)));
    let Some(salt) = decode_hex(&salt) else { return Ok(false); };
    if salt.len() != 24 || hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) { return Ok(false); }
    let Some(hash) = decode_hex(&hash) else { return Ok(false); };
    let valid = pbkdf2::verify(pbkdf2::PBKDF2_HMAC_SHA256, NonZeroU32::new(310_000).unwrap(), &salt, password.as_bytes(), &hash).is_ok();
    Ok(present && valid)
}

pub(crate) fn session(conn: &Connection, secret: &str, cookie: &str, now: i64) -> rusqlite::Result<Value> {
    let denied = json!({"authenticated": false});
    if cookie.len() > 256 || !cookie.is_ascii() || secret.chars().count() < 32 || secret.starts_with("REPLACE_WITH_") { return Ok(denied); }
    let fields: Vec<&str> = cookie.split(':').collect();
    let (username, expiry, nonce, mac) = match fields.as_slice() {
        [expiry, nonce, mac] => (None, *expiry, *nonce, *mac),
        ["v", username, expiry, nonce, mac] if username_valid(username) => (Some(*username), *expiry, *nonce, *mac),
        _ => return Ok(denied),
    };
    let Ok(expires) = expiry.parse::<i64>() else { return Ok(denied); };
    if expires <= now || nonce.len() < 12 || mac.len() != 64 || !mac.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) { return Ok(denied); }
    let Some(mac) = decode_hex(mac) else { return Ok(denied); };
    let epoch: Option<i64> = conn.query_row("SELECT session_epoch FROM admin_account WHERE id=1", [], |r| r.get(0)).optional()?;
    let Some(epoch) = epoch else { return Ok(denied); };
    let payload = cookie.rsplit_once(':').unwrap().0;
    let (message, building) = match username {
        None => (format!("{payload}:{epoch}"), None),
        Some(username) => {
            let account: Option<(String, String)> = conn.query_row("SELECT building,session_key FROM building_accounts WHERE username=?", [username], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
            let Some((building, key)) = account else { return Ok(denied); };
            (format!("{payload}:{epoch}:{key}"), Some(building))
        }
    };
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    if hmac::verify(&key, message.as_bytes(), &mac).is_err() { return Ok(denied); }
    let digest = lower_hex(digest::digest(&digest::SHA256, cookie.as_bytes()).as_ref());
    let revoked = conn.query_row("SELECT 1 FROM session_revocations WHERE digest=? AND expires_at>?", rusqlite::params![digest, now], |r| r.get::<_, i64>(0)).optional()?.is_some();
    if revoked { return Ok(denied); }
    Ok(match building {
        Some(building) => json!({"authenticated": true, "building": building}),
        None => json!({"authenticated": true}),
    })
}

pub fn check(path: &Path) -> Result<(), Box<dyn Error>> {
    // Bounded stdin; no passwords, cookies or signing secret in arguments/output.
    let mut input = String::new();
    io::stdin().take(65537).read_to_string(&mut input)?;
    if input.len() > 65536 { return Err("Auth input exceeds limit".into()); }
    let value: Value = serde_json::from_str(&input).map_err(|_| "Invalid auth JSON")?;
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.pragma_update(None, "query_only", true)?;
    conn.execute_batch("BEGIN")?;
    let result = match value.get("mode").and_then(Value::as_str) {
        Some("password") => {
            let username = value.get("username").and_then(Value::as_str).ok_or("Missing username")?;
            let password = value.get("password").and_then(Value::as_str).ok_or("Missing password")?;
            json!({"valid": verify_password(&conn, username, password)?})
        }
        Some("session") => {
            let secret = std::env::var("TERMOKONTUR_SECRET").map_err(|_| "Missing session secret")?;
            let cookie = value.get("cookie").and_then(Value::as_str).ok_or("Missing cookie")?;
            let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
            session(&conn, &secret, cookie, now)?
        }
        _ => return Err("Unknown auth check mode".into()),
    };
    println!("{result}");
    Ok(())
}
