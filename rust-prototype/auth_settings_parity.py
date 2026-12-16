"""Parity checks for authentication, sessions, building accounts, and settings."""
from contextlib import closing
import os
import sqlite3


def _headers(token=None, extra=None):
    headers = {} if token is None else {"Cookie": "tk_session=" + token}
    if extra:
        headers.update(extra)
    return headers


def _assert_response(actual, expected):
    assert actual.status_code == expected.status_code, (
        actual.status_code, expected.status_code, actual.text, expected.text)
    assert actual.headers.get("cache-control") == expected.headers.get("cache-control")
    if expected.status_code >= 400:
        assert "detail" in actual.json() and "detail" in expected.json()
        return
    assert actual.json() == expected.json(), (actual.json(), expected.json())


def _extract_session_cookie(client, response):
    cookie = response.cookies.get("tk_session")
    assert cookie, response.headers.get("set-cookie")
    client.cookies.clear()
    return cookie


def compare(python, rust, admin, viewer, revoked, source, destination):
    """Compare settings, building accounts, ingest key rotation, login, logout, and password rotation."""
    admin_password = os.environ.get("TERMOKONTUR_ADMIN_PASSWORD", "synthetic-admin-123")
    new_admin_password = "rotated-admin-password-456"

    # 1. GET /api/settings
    for token in (admin, viewer, revoked, None):
        headers = _headers(token)
        expected = python.get("/api/settings", headers=headers)
        actual = rust.get("/api/settings", headers=headers)
        _assert_response(actual, expected)
        if token is admin:
            assert expected.status_code == 200
        else:
            assert expected.status_code == 401

    # 2. PUT /api/settings
    valid_settings = {
        "organization_name": "Лицей №1",
        "timezone": "Asia/Vladivostok",
        "stale_hours": 24,
        "reminders_enabled": True,
        "reminder_time": "08:45",
        "reminder_days": [0, 1, 2, 3, 4],
        "reminder_window_minutes": 90,
        "backup_interval_days": 2,
        "backup_keep": 14,
        "retention_days": 0,  # Keep 0 so background maintenance does not prune fixture readings.
        "alerts_enabled": True,
        "alert_cooldown_minutes": 30,
    }
    expected = python.put("/api/settings", headers=_headers(admin), json=valid_settings)
    actual = rust.put("/api/settings", headers=_headers(admin), json=valid_settings)
    _assert_response(actual, expected)
    assert expected.status_code == 200

    for invalid_settings in (
        {**valid_settings, "timezone": "Mars/Olympus"},
        {**valid_settings, "stale_hours": 0},
        {**valid_settings, "stale_hours": 169},
        {**valid_settings, "retention_days": 15},
        {**valid_settings, "reminder_time": "25:00"},
        {**valid_settings, "organization_name": "   "},
    ):
        expected = python.put("/api/settings", headers=_headers(admin), json=invalid_settings)
        actual = rust.put("/api/settings", headers=_headers(admin), json=invalid_settings)
        _assert_response(actual, expected)
        assert expected.status_code == 422

    # 3. PATCH /api/settings
    patch_ok = {
        "changes": {"stale_hours": 36, "alerts_enabled": False},
        "expected": {"stale_hours": 24, "alerts_enabled": True},
    }
    expected = python.patch("/api/settings", headers=_headers(admin), json=patch_ok)
    actual = rust.patch("/api/settings", headers=_headers(admin), json=patch_ok)
    _assert_response(actual, expected)
    assert expected.status_code == 200

    patch_stale = {
        "changes": {"stale_hours": 48},
        "expected": {"stale_hours": 24},
    }
    expected = python.patch("/api/settings", headers=_headers(admin), json=patch_stale)
    actual = rust.patch("/api/settings", headers=_headers(admin), json=patch_stale)
    _assert_response(actual, expected)
    assert expected.status_code == 409

    for bad_patch in (
        {"changes": {"unknown_key": 1}, "expected": {"unknown_key": 1}},
        {"changes": {"timezone": "Invalid/Zone"}, "expected": {"timezone": "Asia/Vladivostok"}},
        {"changes": {"stale_hours": 0}, "expected": {"stale_hours": 36}},
    ):
        expected = python.patch("/api/settings", headers=_headers(admin), json=bad_patch)
        actual = rust.patch("/api/settings", headers=_headers(admin), json=bad_patch)
        _assert_response(actual, expected)
        assert expected.status_code == 422

    # 4. PUT /api/building-accounts/{username} and DELETE /api/building-accounts/{username}
    expected = python.put(
        "/api/building-accounts/parity_user",
        headers=_headers(admin),
        json={"building": "Школа", "password": "parity-pass-123"},
    )
    actual = rust.put(
        "/api/building-accounts/parity_user",
        headers=_headers(admin),
        json={"building": "Школа", "password": "parity-pass-123"},
    )
    _assert_response(actual, expected)
    assert expected.status_code == 200

    def _account_hash(db_path, username):
        with closing(sqlite3.connect(db_path)) as conn:
            return conn.execute(
                "SELECT salt, password_hash FROM building_accounts WHERE username=?",
                (username,),
            ).fetchone()

    py_hash_before = _account_hash(source, "parity_user")
    rs_hash_before = _account_hash(destination, "parity_user")
    assert py_hash_before is not None and rs_hash_before is not None

    expected = python.put(
        "/api/building-accounts/parity_user",
        headers=_headers(admin),
        json={"building": "Школа"},
    )
    actual = rust.put(
        "/api/building-accounts/parity_user",
        headers=_headers(admin),
        json={"building": "Школа"},
    )
    _assert_response(actual, expected)
    assert expected.status_code == 200
    assert _account_hash(source, "parity_user") == py_hash_before
    assert _account_hash(destination, "parity_user") == rs_hash_before

    for bad_username, bad_body in (
        ("ab", {"building": "Школа", "password": "parity-pass-123"}),
        ("1bad", {"building": "Школа", "password": "parity-pass-123"}),
        ("parity_bad", {"building": "Несуществующий", "password": "parity-pass-123"}),
        ("parity_bad", {"building": "Школа", "password": "short"}),
        ("parity_new_nopass", {"building": "Школа"}),
    ):
        expected = python.put(
            f"/api/building-accounts/{bad_username}",
            headers=_headers(admin),
            json=bad_body,
        )
        actual = rust.put(
            f"/api/building-accounts/{bad_username}",
            headers=_headers(admin),
            json=bad_body,
        )
        _assert_response(actual, expected)
        assert expected.status_code == 422

    expected = python.delete("/api/building-accounts/parity_user", headers=_headers(admin))
    actual = rust.delete("/api/building-accounts/parity_user", headers=_headers(admin))
    _assert_response(actual, expected)
    assert expected.status_code == 200

    expected = python.delete("/api/building-accounts/parity_user", headers=_headers(admin))
    actual = rust.delete("/api/building-accounts/parity_user", headers=_headers(admin))
    _assert_response(actual, expected)
    assert expected.status_code == 404

    # 5. POST /api/settings/ingest-key
    expected = python.post("/api/settings/ingest-key", headers=_headers(admin))
    actual = rust.post("/api/settings/ingest-key", headers=_headers(admin))
    assert actual.status_code == expected.status_code == 200
    assert actual.headers.get("cache-control") == expected.headers.get("cache-control")
    expected_key_data = expected.json()
    actual_key_data = actual.json()
    expected_warning = "Старый ключ недействителен. Обновите настройки Home Assistant."
    assert isinstance(expected_key_data.get("key"), str) and expected_key_data["key"]
    assert isinstance(actual_key_data.get("key"), str) and actual_key_data["key"]
    assert expected_key_data.get("warning") == expected_warning
    assert actual_key_data.get("warning") == expected_warning

    expected = python.get("/api/settings", headers=_headers(admin))
    actual = rust.get("/api/settings", headers=_headers(admin))
    _assert_response(actual, expected)
    assert expected.status_code == 200
    assert expected.json()["ingest_key_configured"] is True

    # 6. POST /api/login
    expected = python.post(
        "/api/login",
        headers={"Origin": "http://evil.example"},
        json={"username": "", "password": admin_password},
    )
    actual = rust.post(
        "/api/login",
        headers={"Origin": "http://evil.example"},
        json={"username": "", "password": admin_password},
    )
    _assert_response(actual, expected)
    assert expected.status_code == 403

    expected = python.post("/api/login", json={"username": "", "password": "wrong-password"})
    actual = rust.post("/api/login", json={"username": "", "password": "wrong-password"})
    _assert_response(actual, expected)
    assert expected.status_code == 401

    expected = python.post("/api/login", json={"username": "viewer", "password": "viewer-test-123"})
    actual = rust.post("/api/login", json={"username": "viewer", "password": "viewer-test-123"})
    _assert_response(actual, expected)
    assert expected.status_code == 200
    py_viewer_cookie = _extract_session_cookie(python, expected)
    rs_viewer_cookie = _extract_session_cookie(rust, actual)

    expected = python.get("/api/session", headers=_headers(py_viewer_cookie))
    actual = rust.get("/api/session", headers=_headers(rs_viewer_cookie))
    _assert_response(actual, expected)
    assert expected.status_code == 200 and expected.json()["authenticated"] is True

    expected = python.post("/api/login", json={"username": "", "password": admin_password})
    actual = rust.post("/api/login", json={"username": "", "password": admin_password})
    _assert_response(actual, expected)
    assert expected.status_code == 200
    py_admin_cookie = _extract_session_cookie(python, expected)
    rs_admin_cookie = _extract_session_cookie(rust, actual)

    expected = python.get("/api/session", headers=_headers(py_admin_cookie))
    actual = rust.get("/api/session", headers=_headers(rs_admin_cookie))
    _assert_response(actual, expected)
    assert expected.status_code == 200 and expected.json()["authenticated"] is True

    # 7. POST /api/logout
    expected = python.post("/api/logout")
    actual = rust.post("/api/logout")
    _assert_response(actual, expected)
    assert expected.status_code == 401

    expected = python.post("/api/logout", headers=_headers(py_admin_cookie))
    actual = rust.post("/api/logout", headers=_headers(rs_admin_cookie))
    _assert_response(actual, expected)
    assert expected.status_code == 200
    python.cookies.clear()
    rust.cookies.clear()

    expected = python.get("/api/session", headers=_headers(py_admin_cookie))
    actual = rust.get("/api/session", headers=_headers(rs_admin_cookie))
    _assert_response(actual, expected)
    assert expected.status_code == 200 and expected.json() == {"authenticated": False}

    expected = python.get("/api/session", headers=_headers(admin))
    actual = rust.get("/api/session", headers=_headers(admin))
    _assert_response(actual, expected)
    assert expected.status_code == 200 and expected.json()["authenticated"] is True

    # 8. POST /api/settings/password (MUST BE LAST!)
    expected = python.post(
        "/api/settings/password",
        headers=_headers(admin),
        json={"current_password": "wrong-password", "new_password": new_admin_password},
    )
    actual = rust.post(
        "/api/settings/password",
        headers=_headers(admin),
        json={"current_password": "wrong-password", "new_password": new_admin_password},
    )
    _assert_response(actual, expected)
    assert expected.status_code == 403

    expected = python.post(
        "/api/settings/password",
        headers=_headers(admin),
        json={"current_password": admin_password, "new_password": admin_password},
    )
    actual = rust.post(
        "/api/settings/password",
        headers=_headers(admin),
        json={"current_password": admin_password, "new_password": admin_password},
    )
    _assert_response(actual, expected)
    assert expected.status_code == 422

    expected = python.post(
        "/api/settings/password",
        headers=_headers(admin),
        json={"current_password": admin_password, "new_password": new_admin_password},
    )
    actual = rust.post(
        "/api/settings/password",
        headers=_headers(admin),
        json={"current_password": admin_password, "new_password": new_admin_password},
    )
    _assert_response(actual, expected)
    assert expected.status_code == 200
    assert expected.json() == {"ok": True, "relogin_required": True}
    python.cookies.clear()
    rust.cookies.clear()

    expected = python.get("/api/session", headers=_headers(admin))
    actual = rust.get("/api/session", headers=_headers(admin))
    _assert_response(actual, expected)
    assert expected.status_code == 200 and expected.json() == {"authenticated": False}

    expected = python.post("/api/login", json={"username": "", "password": new_admin_password})
    actual = rust.post("/api/login", json={"username": "", "password": new_admin_password})
    _assert_response(actual, expected)
    assert expected.status_code == 200
    python.cookies.clear()
    rust.cookies.clear()

    with closing(sqlite3.connect(source)) as py, closing(sqlite3.connect(destination)) as rs:
        query = "SELECT method,route,target,status FROM admin_audit ORDER BY id"
        assert rs.execute(query).fetchall() == py.execute(query).fetchall()

    print("Auth and settings parity passed")
