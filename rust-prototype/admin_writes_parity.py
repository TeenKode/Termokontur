"""Parity checks for the small administrative MAX write surface."""
import csv
import io
import re
import sqlite3


def _settings_token(path, value):
    conn = sqlite3.connect(path)
    try:
        row = conn.execute("SELECT value FROM settings WHERE key='max_token'").fetchone()
        conn.execute(
            "INSERT INTO settings(key,value) VALUES('max_token',?) "
            "ON CONFLICT(key) DO UPDATE SET value=excluded.value", (value,))
        conn.commit()
        return row[0] if row else None
    finally:
        conn.close()


def _restore_token(path, value):
    conn = sqlite3.connect(path)
    try:
        if value is None:
            conn.execute("DELETE FROM settings WHERE key='max_token'")
        else:
            conn.execute(
                "INSERT INTO settings(key,value) VALUES('max_token',?) "
                "ON CONFLICT(key) DO UPDATE SET value=excluded.value", (value,))
        conn.commit()
    finally:
        conn.close()


def _without(value, *keys):
    return {key: item for key, item in value.items() if key not in keys}


def _assert_response(actual, expected, *, generated=()):
    assert actual.status_code == expected.status_code, (actual.status_code, expected.status_code, actual.text)
    assert actual.headers.get("cache-control") == expected.headers.get("cache-control")
    if expected.status_code >= 400:
        assert "detail" in actual.json() and "detail" in expected.json()
        return
    a, e = actual.json(), expected.json()
    if isinstance(a, dict):
        assert _without(a, *generated) == _without(e, *generated), (a, e)
    else:
        assert a == e


def _assert_bulk_codes(actual, expected):
    _assert_response(actual, expected, generated=("codes",))
    if expected.status_code != 200:
        return
    a, e = actual.json()["codes"], expected.json()["codes"]
    assert len(a) == len(e) == 1
    for got, want in zip(a, e):
        assert _without(got, "code", "expires_at") == _without(want, "code", "expires_at")
        assert re.fullmatch(r"[0-9A-F]{16}", got["code"])
        assert got["expires_at"]


def _assert_csv(actual, expected):
    assert actual.status_code == expected.status_code
    assert actual.headers.get("cache-control") == expected.headers.get("cache-control")
    if expected.status_code != 200:
        assert "detail" in actual.json() and "detail" in expected.json()
        return
    def rows(response):
        return list(csv.reader(io.StringIO(response.content.decode("utf-8-sig"), newline=""),delimiter=";"))
    got, want = rows(actual), rows(expected)
    assert len(got) == len(want) == 2
    assert got[0] == want[0]
    # Code, bot command, and expiry are intentionally generated independently.
    assert got[1][:4] == want[1][:4]
    assert got[1][7:] == want[1][7:]
    assert re.fullmatch(r"[0-9A-F]{16}", got[1][4])
    assert got[1][5].startswith("/bind ") and got[1][5].endswith(got[1][4])
    assert got[1][6]


def compare(python, rust, admin, viewer, revoked, source, destination):
    """Compare report and pairing writes, restoring shared fixtures afterwards."""
    token = "synthetic-max-token-for-parity-123456"
    old_tokens = (_settings_token(source, token), _settings_token(destination, token))
    snapshots = []
    for path in (source, destination):
        with sqlite3.connect(path) as conn:
            snapshots.append(conn.execute(
                "SELECT user_id,room_id FROM max_bindings ORDER BY user_id,room_id").fetchall())
    try:
        subscription = {
            "user_id": "10", "building": "Школа", "frequency": "weekly",
            "send_time": "08:30", "weekday": 1, "enabled": True,
        }
        expected = python.post("/api/reports/subscriptions", headers={"Cookie": "tk_session=" + admin}, json=subscription)
        actual = rust.post("/api/reports/subscriptions", headers={"Cookie": "tk_session=" + admin}, json=subscription)
        _assert_response(actual, expected, generated=("created_at",))
        sid = expected.json()["id"]
        assert actual.json()["id"] == sid
        for payload in ({"enabled": False}, {"enabled": True}):
            expected = python.patch(f"/api/reports/subscriptions/{sid}", headers={"Cookie": "tk_session=" + admin}, json=payload)
            actual = rust.patch(f"/api/reports/subscriptions/{sid}", headers={"Cookie": "tk_session=" + admin}, json=payload)
            _assert_response(actual, expected)
        expected = python.delete(f"/api/reports/subscriptions/{sid}", headers={"Cookie": "tk_session=" + admin})
        actual = rust.delete(f"/api/reports/subscriptions/{sid}", headers={"Cookie": "tk_session=" + admin})
        _assert_response(actual, expected)

        bulk = {"room_ids": [1], "validity_minutes": 30}
        expected = python.post("/api/max/pairing-codes", headers={"Cookie": "tk_session=" + admin}, json=bulk)
        actual = rust.post("/api/max/pairing-codes", headers={"Cookie": "tk_session=" + admin}, json=bulk)
        _assert_bulk_codes(actual, expected)
        expected = python.post("/api/max/pairing-codes.csv", headers={"Cookie": "tk_session=" + admin}, json=bulk)
        actual = rust.post("/api/max/pairing-codes.csv", headers={"Cookie": "tk_session=" + admin}, json=bulk)
        _assert_csv(actual, expected)
        expected = python.post("/api/rooms/1/pairing", headers={"Cookie": "tk_session=" + admin})
        actual = rust.post("/api/rooms/1/pairing", headers={"Cookie": "tk_session=" + admin})
        _assert_response(actual, expected, generated=("code",))
        assert re.fullmatch(r"[0-9A-F]{16}", actual.json()["code"])
        for path in ("/api/rooms/1/pairing", "/api/rooms/1/max-bindings/10"):
            expected = python.delete(path, headers={"Cookie": "tk_session=" + admin})
            actual = rust.delete(path, headers={"Cookie": "tk_session=" + admin})
            _assert_response(actual, expected)
        for token_value in (None, viewer, revoked):
            headers = {} if token_value is None else {"Cookie": "tk_session=" + token_value}
            expected = python.post("/api/max/pairing-codes", headers=headers, json=bulk)
            actual = rust.post("/api/max/pairing-codes", headers=headers, json=bulk)
            _assert_response(actual, expected)
        print("Administrative MAX write parity passed")
    finally:
        for path, old in zip((source, destination), snapshots):
            with sqlite3.connect(path) as conn:
                conn.execute("DELETE FROM max_bindings")
                conn.executemany("INSERT INTO max_bindings(user_id,room_id) VALUES(?,?)", old)
        _restore_token(source, old_tokens[0])
        _restore_token(destination, old_tokens[1])

    with sqlite3.connect(source) as py, sqlite3.connect(destination) as rs:
        query = "SELECT method,route,target,status FROM admin_audit ORDER BY id"
        assert rs.execute(query).fetchall() == py.execute(query).fetchall()
