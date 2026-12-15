//! Login, logout, password change, and building account HTTP handlers.
use super::*;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::time::Instant;

fn cookie_secure(is_https: bool) -> bool {
    is_https || std::env::var("TERMOKONTUR_SECURE_COOKIE").ok().as_deref() == Some("1")
}

fn clear_session_cookie(is_https: bool) -> &'static str {
    if cookie_secure(is_https) {
        "tk_session=; HttpOnly; Max-Age=0; Path=/; SameSite=Strict; Secure"
    } else {
        "tk_session=; HttpOnly; Max-Age=0; Path=/; SameSite=Strict"
    }
}

pub(super) async fn login(
    state: Snapshot,
    headers: HeaderMap,
    ip: String,
    is_https: bool,
    body: Bytes,
) -> Response {
    if !verify_origin(&headers) {
        return error(StatusCode::FORBIDDEN, "Недопустимый источник запроса");
    }
    if body.len() > 65536 {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large");
    }
    let Ok(input) = serde_json::from_slice::<Value>(&body) else {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid JSON");
    };
    let Some(obj) = input.as_object() else {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid JSON object");
    };
    let Some(password) = obj.get("password").and_then(Value::as_str) else {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid password");
    };
    if password.chars().count() > 4096 {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "Password too long");
    }
    let username_raw = match obj.get("username") {
        None => "",
        Some(v) => match v.as_str() {
            Some(s) if s.chars().count() <= 32 => s,
            _ => return error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid username"),
        },
    };
    let username = username_raw.trim().to_lowercase();
    let password = password.to_owned();

    // Reserve a slot before PBKDF2 verification so concurrent attempts cannot bypass the limit.
    let now_inst = Instant::now();
    {
        let mut map = state.failed_logins.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, times| {
            times.retain(|t| now_inst.saturating_duration_since(*t) < Duration::from_secs(300));
            !times.is_empty()
        });
        let throttled = map.get(&ip).is_some_and(|v| v.len() >= 5)
            || (!map.contains_key(&ip) && map.len() >= 4096);
        if throttled {
            return error(
                StatusCode::TOO_MANY_REQUESTS,
                "Слишком много попыток входа. Повторите позже.",
            );
        }
        map.entry(ip.clone()).or_default().push(now_inst);
    }

    let state_bg = state.clone();
    let ip_bg = ip.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Response, Box<dyn Error + Send + Sync>> {
        let conn = Connection::open_with_flags(&state_bg.path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::from_secs(15))?;
        conn.pragma_update(None, "query_only", true)?;
        conn.execute_batch("BEGIN")?;

        if !crate::auth::verify_password(&conn, &username, &password)? {
            return Ok(error(StatusCode::UNAUTHORIZED, "Неверный пароль"));
        }

        let building_info: Option<(String, String)> = if username.is_empty() {
            None
        } else {
            let row = conn
                .query_row(
                    "SELECT building, session_key FROM building_accounts WHERE username=?",
                    [&username],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some(info) = row else {
                return Ok(error(StatusCode::UNAUTHORIZED, "Неверный пароль"));
            };
            Some(info)
        };

        let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
        let cookie_val = match &building_info {
            None => crate::auth::sign_admin_cookie(&conn, &state_bg.secret, now)?,
            Some((_, session_key)) => {
                crate::auth::sign_building_cookie(&conn, &state_bg.secret, &username, session_key, now)?
            }
        };
        let tz = local_zone(&conn)?;

        state_bg
            .failed_logins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&ip_bg);

        let secure = cookie_secure(is_https);
        let set_cookie = if secure {
            format!("tk_session={cookie_val}; HttpOnly; Max-Age=28800; Path=/; SameSite=Strict; Secure")
        } else {
            format!("tk_session={cookie_val}; HttpOnly; Max-Age=28800; Path=/; SameSite=Strict")
        };
        let header_val = header::HeaderValue::from_str(&set_cookie)?;
        let mut payload = json!({"ok": true, "timezone": tz});
        if let Some((building, _)) = building_info {
            payload["building"] = json!(building);
        }
        Ok(([(header::SET_COOKIE, header_val)], Json(payload)).into_response())
    })
    .await;

    match result {
        Ok(Ok(response)) => response,
        _ => error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

pub(super) async fn logout(state: Snapshot, headers: HeaderMap, is_https: bool) -> Response {
    let Some(token) = cookie(&headers) else {
        return error(StatusCode::UNAUTHORIZED, "Войдите в панель");
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Response, Box<dyn Error + Send + Sync>> {
        let mut conn = Connection::open_with_flags(&state.path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.busy_timeout(Duration::from_secs(15))?;
        conn.pragma_update(None, "foreign_keys", true)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
        let session = crate::auth::session(&tx, &state.secret, &token, now)?;
        if session.get("authenticated").and_then(Value::as_bool) != Some(true) {
            return Ok(error(StatusCode::UNAUTHORIZED, "Войдите в панель"));
        }
        if !verify_origin(&headers) {
            return Ok(error(StatusCode::FORBIDDEN, "Недопустимый источник запроса"));
        }
        crate::auth::revoke_cookie(&tx, &token, now)?;
        tx.commit()?;
        Ok((
            [(header::SET_COOKIE, clear_session_cookie(is_https))],
            Json(json!({"ok": true})),
        )
            .into_response())
    })
    .await;

    match result {
        Ok(Ok(response)) => response,
        _ => error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

pub(super) fn change_password(
    conn: &Connection,
    input: &Value,
    is_https: bool,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let Some(current_password) = input.get("current_password").and_then(Value::as_str) else {
        return Ok(error(StatusCode::UNPROCESSABLE_ENTITY, "Укажите текущий пароль"));
    };
    if current_password.chars().count() > 4096 {
        return Ok(error(StatusCode::UNPROCESSABLE_ENTITY, "Пароль слишком длинный"));
    }
    let Some(new_password) = input.get("new_password").and_then(Value::as_str) else {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Новый пароль: от 8 до 256 символов",
        ));
    };
    let new_len = new_password.chars().count();
    if !(8..=256).contains(&new_len) {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Новый пароль: от 8 до 256 символов",
        ));
    }
    if new_password == current_password {
        return Ok(error(StatusCode::UNPROCESSABLE_ENTITY, "Укажите другой пароль"));
    }
    if !crate::auth::verify_password(conn, "", current_password)? {
        return Ok(error(StatusCode::FORBIDDEN, "Неверный текущий пароль"));
    }
    let (salt, password_hash) = crate::auth::hash_password(new_password)?;
    conn.execute(
        "UPDATE admin_account SET salt=?, password_hash=?, session_epoch=session_epoch+1 WHERE id=1",
        params![salt, password_hash],
    )?;
    Ok((
        [(header::SET_COOKIE, clear_session_cookie(is_https))],
        Json(json!({"ok": true, "relogin_required": true})),
    )
        .into_response())
}

pub(super) fn save_building_account(
    conn: &Connection,
    raw_username: &str,
    input: &Value,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let username = raw_username.to_lowercase();
    if !crate::auth::username_valid(&username) {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Логин должен содержать от 3 до 32 латинских букв, цифр, точек, дефисов или подчёркиваний",
        ));
    }
    let Some(building) = input.get("building").and_then(Value::as_str) else {
        return Ok(error(StatusCode::UNPROCESSABLE_ENTITY, "Укажите корпус"));
    };
    let building_len = building.chars().count();
    if !(1..=100).contains(&building_len) {
        return Ok(error(StatusCode::UNPROCESSABLE_ENTITY, "Некорректное название корпуса"));
    }
    let password = match input.get("password") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let len = s.chars().count();
            if !(8..=256).contains(&len) {
                return Ok(error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Пароль должен содержать от 8 до 256 символов",
                ));
            }
            Some(s.as_str())
        }
        Some(_) => {
            return Ok(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Пароль должен содержать от 8 до 256 символов",
            ));
        }
    };
    let max_user_id = match input.get("max_user_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            if s.is_empty() || s.len() > 20 || !s.bytes().all(|b| b.is_ascii_digit()) {
                return Ok(error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Некорректный идентификатор MAX",
                ));
            }
            Some(s.as_str())
        }
        Some(_) => {
            return Ok(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Некорректный идентификатор MAX",
            ));
        }
    };

    let building_exists: bool = conn
        .query_row("SELECT 1 FROM rooms WHERE building=?", [building], |_| Ok(true))
        .optional()?
        .unwrap_or(false);
    if !building_exists {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Выберите существующий корпус",
        ));
    }
    if let Some(id) = max_user_id {
        let user_exists: bool = conn
            .query_row("SELECT 1 FROM max_users WHERE user_id=?", [id], |_| Ok(true))
            .optional()?
            .unwrap_or(false);
        if !user_exists {
            return Ok(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Пользователь должен сначала открыть бота MAX",
            ));
        }
    }

    let (salt, password_hash) = match password {
        None => {
            let existing: Option<(String, String)> = conn
                .query_row(
                    "SELECT salt, password_hash FROM building_accounts WHERE username=?",
                    [&username],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some(pair) = existing else {
                return Ok(error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Укажите пароль новой учётной записи",
                ));
            };
            pair
        }
        Some(pw) => crate::auth::hash_password(pw)?,
    };

    let session_key = crate::auth::random_hex(16)?;
    conn.execute(
        "INSERT INTO building_accounts(username,building,salt,password_hash,session_key,max_user_id)
         VALUES(?,?,?,?,?,?)
         ON CONFLICT(username) DO UPDATE SET
             building=excluded.building,
             salt=excluded.salt,
             password_hash=excluded.password_hash,
             session_key=excluded.session_key,
             max_user_id=excluded.max_user_id",
        params![username, building, salt, password_hash, session_key, max_user_id],
    )?;

    Ok(Json(json!({
        "username": username,
        "building": building,
        "max_user_id": max_user_id,
    }))
    .into_response())
}

pub(super) fn delete_building_account(
    conn: &Connection,
    username: &str,
) -> Result<Response, Box<dyn Error + Send + Sync>> {
    let deleted = conn.execute("DELETE FROM building_accounts WHERE username=?", [username])?;
    if deleted == 0 {
        return Ok(error(StatusCode::NOT_FOUND, "Учётная запись не найдена"));
    }
    Ok(Json(json!({"ok": true})).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const TEST_SECRET: &str = "test-secret-key-with-at-least-32-characters";
    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDb {
        path: PathBuf,
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn setup_db() -> (TempDb, Connection) {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "tk_auth_http_test_{}_{}.sqlite3",
            std::process::id(),
            id
        ));
        let _ = std::fs::remove_file(&path);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE admin_account (
                id INTEGER PRIMARY KEY,
                salt TEXT NOT NULL,
                password_hash TEXT NOT NULL,
                session_epoch INTEGER NOT NULL DEFAULT 1
            );
            CREATE TABLE building_accounts (
                username TEXT PRIMARY KEY,
                building TEXT NOT NULL,
                salt TEXT NOT NULL,
                password_hash TEXT NOT NULL,
                session_key TEXT NOT NULL,
                max_user_id TEXT
            );
            CREATE TABLE session_revocations (
                digest TEXT PRIMARY KEY,
                expires_at INTEGER NOT NULL
            );
            CREATE TABLE rooms (
                id INTEGER PRIMARY KEY,
                building TEXT NOT NULL
            );
            CREATE TABLE max_users (
                user_id TEXT PRIMARY KEY
            );
            CREATE TABLE settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );",
        )
        .unwrap();
        let (salt, hash) = crate::auth::hash_password("admin-pass-123").unwrap();
        conn.execute(
            "INSERT INTO admin_account(id, salt, password_hash, session_epoch) VALUES(1, ?, ?, 1)",
            params![salt, hash],
        )
        .unwrap();
        conn.execute("INSERT INTO rooms(id, building) VALUES(1, 'Корпус А')", [])
            .unwrap();
        conn.execute("INSERT INTO rooms(id, building) VALUES(2, 'Корпус Б')", [])
            .unwrap();
        conn.execute("INSERT INTO max_users(user_id) VALUES('123456')", [])
            .unwrap();
        (TempDb { path }, conn)
    }

    fn make_snapshot(path: &Path) -> Snapshot {
        Snapshot {
            path: path.to_path_buf(),
            secret: Arc::from(TEST_SECRET),
            writable: true,
            failed_logins: Arc::new(std::sync::Mutex::new(HashMap::new())),
            tls_runtime: None,
        }
    }

    async fn body_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn extract_cookie(headers: &HeaderMap) -> String {
        let raw = headers
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        raw.split(';')
            .next()
            .unwrap()
            .strip_prefix("tk_session=")
            .unwrap()
            .to_owned()
    }

    #[tokio::test]
    async fn login_admin_and_building_and_logout() {
        let (tmp, conn) = setup_db();
        let (bsalt, bhash) = crate::auth::hash_password("viewer-pass-123").unwrap();
        conn.execute(
            "INSERT INTO building_accounts(username, building, salt, password_hash, session_key, max_user_id)
             VALUES('viewer1', 'Корпус А', ?, ?, '00112233445566778899aabbccddeeff', NULL)",
            params![bsalt, bhash],
        )
        .unwrap();
        drop(conn);

        let state = make_snapshot(&tmp.path);

        // Origin mismatch -> 403
        let mut bad_origin = HeaderMap::new();
        bad_origin.insert(header::HOST, "localhost".parse().unwrap());
        bad_origin.insert(header::ORIGIN, "http://evil.example".parse().unwrap());
        let resp = login(
            state.clone(),
            bad_origin,
            "127.0.0.1".into(),
            false,
            Bytes::from_static(br#"{"password":"admin-pass-123"}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Oversized body -> 413
        let resp = login(
            state.clone(),
            HeaderMap::new(),
            "127.0.0.1".into(),
            false,
            Bytes::from(vec![b'a'; 65537]),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // Admin login success
        let resp = login(
            state.clone(),
            HeaderMap::new(),
            "127.0.0.1".into(),
            false,
            Bytes::from_static(br#"{"password":"admin-pass-123"}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let admin_cookie = extract_cookie(resp.headers());
        let data = body_json(resp).await;
        assert_eq!(data["ok"], true);
        assert!(data.get("building").is_none());

        // Building login success (with whitespace & uppercase)
        let resp = login(
            state.clone(),
            HeaderMap::new(),
            "127.0.0.2".into(),
            false,
            Bytes::from_static(br#"{"username":" VIEWER1 ","password":"viewer-pass-123"}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let building_cookie = extract_cookie(resp.headers());
        let data = body_json(resp).await;
        assert_eq!(data["ok"], true);
        assert_eq!(data["building"], "Корпус А");

        // Logout without cookie -> 401
        let resp = logout(state.clone(), HeaderMap::new(), false).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Logout with bad origin -> 403
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            format!("tk_session={admin_cookie}").parse().unwrap(),
        );
        headers.insert(header::HOST, "localhost".parse().unwrap());
        headers.insert(header::ORIGIN, "http://evil.example".parse().unwrap());
        let resp = logout(state.clone(), headers, false).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Logout valid building session -> 200 and revokes cookie
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            format!("tk_session={building_cookie}").parse().unwrap(),
        );
        let resp = logout(state.clone(), headers, false).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("Max-Age=0"));

        let conn = Connection::open(&tmp.path).unwrap();
        let now = i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
        assert_eq!(
            crate::auth::session(&conn, TEST_SECRET, &building_cookie, now).unwrap()["authenticated"],
            false
        );
        assert_eq!(
            crate::auth::session(&conn, TEST_SECRET, &admin_cookie, now).unwrap()["authenticated"],
            true
        );
    }

    #[tokio::test]
    async fn login_throttle_blocks_after_five_failures() {
        let (tmp, _conn) = setup_db();
        let state = make_snapshot(&tmp.path);

        for _ in 0..5 {
            let resp = login(
                state.clone(),
                HeaderMap::new(),
                "10.0.0.1".into(),
                false,
                Bytes::from_static(br#"{"password":"wrong-password"}"#),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }

        let resp = login(
            state.clone(),
            HeaderMap::new(),
            "10.0.0.1".into(),
            false,
            Bytes::from_static(br#"{"password":"admin-pass-123"}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);

        // Different IP succeeds
        let resp = login(
            state.clone(),
            HeaderMap::new(),
            "10.0.0.2".into(),
            false,
            Bytes::from_static(br#"{"password":"admin-pass-123"}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[test]
    fn change_password_validation_and_epoch_bump() {
        let (_tmp, conn) = setup_db();
        let now = i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
        let old_cookie = crate::auth::sign_admin_cookie(&conn, TEST_SECRET, now).unwrap();

        let resp = change_password(
            &conn,
            &json!({"current_password": "admin-pass-123", "new_password": "short"}),
            false,
        )
        .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

        let resp = change_password(
            &conn,
            &json!({"current_password": "admin-pass-123", "new_password": "admin-pass-123"}),
            false,
        )
        .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

        let resp = change_password(
            &conn,
            &json!({"current_password": "wrong-password", "new_password": "new-pass-456"}),
            false,
        )
        .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        let resp = change_password(
            &conn,
            &json!({"current_password": "admin-pass-123", "new_password": "new-pass-456"}),
            false,
        )
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("Max-Age=0"));

        assert!(crate::auth::verify_password(&conn, "", "new-pass-456").unwrap());
        assert!(!crate::auth::verify_password(&conn, "", "admin-pass-123").unwrap());
        assert_eq!(
            crate::auth::session(&conn, TEST_SECRET, &old_cookie, now).unwrap()["authenticated"],
            false
        );
    }

    #[test]
    fn building_accounts_crud() {
        let (_tmp, conn) = setup_db();

        // Invalid username
        let resp = save_building_account(
            &conn,
            "1bad",
            &json!({"building": "Корпус А", "password": "password123"}),
        )
        .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // Missing building
        let resp = save_building_account(
            &conn,
            "viewer1",
            &json!({"building": "Нет такого", "password": "password123"}),
        )
        .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // Missing MAX user
        let resp = save_building_account(
            &conn,
            "viewer1",
            &json!({"building": "Корпус А", "password": "password123", "max_user_id": "999"}),
        )
        .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // New account without password
        let resp = save_building_account(&conn, "viewer1", &json!({"building": "Корпус А"})).unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // Create account (uppercase username normalized to lowercase)
        let resp = save_building_account(
            &conn,
            "Viewer_1",
            &json!({"building": "Корпус А", "password": "password123", "max_user_id": "123456"}),
        )
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(crate::auth::verify_password(&conn, "viewer_1", "password123").unwrap());

        // Update without password keeps existing password and updates building
        let resp = save_building_account(
            &conn,
            "viewer_1",
            &json!({"building": "Корпус Б", "password": null, "max_user_id": null}),
        )
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(crate::auth::verify_password(&conn, "viewer_1", "password123").unwrap());

        // Delete existing and missing
        let resp = delete_building_account(&conn, "viewer_1").unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = delete_building_account(&conn, "viewer_1").unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn https_sets_and_clears_secure_httponly_cookie() {
        let (tmp, _conn) = setup_db();
        let state = make_snapshot(&tmp.path);

        let resp = login(
            state.clone(),
            HeaderMap::new(),
            "127.0.0.1".into(),
            true,
            Bytes::from_static(br#"{"password":"admin-pass-123"}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let raw_cookie = resp.headers()[header::SET_COOKIE].to_str().unwrap().to_owned();
        assert!(raw_cookie.contains("HttpOnly"));
        assert!(raw_cookie.contains("SameSite=Strict"));
        assert!(raw_cookie.contains("; Secure"));
        let token = extract_cookie(resp.headers());

        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            format!("tk_session={token}").parse().unwrap(),
        );
        let logout_resp = logout(state.clone(), headers, true).await;
        assert_eq!(logout_resp.status(), StatusCode::OK);
        assert_eq!(
            logout_resp.headers()[header::SET_COOKIE].to_str().unwrap(),
            "tk_session=; HttpOnly; Max-Age=0; Path=/; SameSite=Strict; Secure"
        );

        let conn = Connection::open(&tmp.path).unwrap();
        let pw_resp = change_password(
            &conn,
            &json!({"current_password": "admin-pass-123", "new_password": "new-secure-pass-456"}),
            true,
        )
        .unwrap();
        assert_eq!(pw_resp.status(), StatusCode::OK);
        assert_eq!(
            pw_resp.headers()[header::SET_COOKIE].to_str().unwrap(),
            "tk_session=; HttpOnly; Max-Age=0; Path=/; SameSite=Strict; Secure"
        );
    }
}
