"""Parity checks for wave 143: reports, backups, static UI, and system updates."""
from pathlib import Path
import shutil


def _headers(token=None, extra=None):
    headers = {} if token is None else {"Cookie": "tk_session=" + token}
    if extra:
        headers.update(extra)
    return headers


def _assert_response(actual, expected):
    assert actual.status_code == expected.status_code, (
        actual.status_code, expected.status_code, actual.text, expected.text)
    if expected.headers.get("cache-control"):
        assert actual.headers.get("cache-control") == expected.headers.get("cache-control")
    if expected.status_code >= 400:
        if "detail" in expected.json():
            assert "detail" in actual.json()
        return
    if expected.headers.get("content-type", "").startswith("application/json"):
        a, e = actual.json(), expected.json()
        if isinstance(a, dict) and isinstance(e, dict) and "generated_at" in a and "generated_at" in e:
            a = {**a}
            e = {**e}
            assert a.pop("generated_at")[:10] == e.pop("generated_at")[:10]
        assert a == e, (a, e)
    else:
        assert actual.content == expected.content


def compare(python, rust, admin, viewer, revoked, source, destination):
    """Compare static UI, firmware debug, reports, backups, and update status in exact mirrored order."""
    # 1. GET /
    for token in (admin, viewer, revoked, None):
        headers = _headers(token)
        expected = python.get("/", headers=headers)
        actual = rust.get("/", headers=headers)
        _assert_response(actual, expected)
        assert expected.status_code == 200

    assert rust.get("/openapi.json").json() == python.get("/openapi.json").json()

    # 2. GET /sensors/firmware-debug
    for token in (admin, viewer, revoked, None):
        headers = _headers(token)
        expected = python.get("/sensors/firmware-debug", headers=headers)
        actual = rust.get("/sensors/firmware-debug", headers=headers)
        _assert_response(actual, expected)
        if token is admin:
            assert expected.status_code == 200
        else:
            assert expected.status_code == 401

    # 3. GET /api/reports
    params = {"start": "2026-01-01", "end": "2026-01-07"}
    for token in (admin, viewer, revoked, None):
        headers = _headers(token)
        expected = python.get("/api/reports", headers=headers, params=params)
        actual = rust.get("/api/reports", headers=headers, params=params)
        _assert_response(actual, expected)
        if token in (admin, viewer):
            assert expected.status_code == 200
        else:
            assert expected.status_code == 401

    # 4. GET /api/backups (list)
    for token in (admin, viewer, revoked, None):
        headers = _headers(token)
        expected = python.get("/api/backups", headers=headers)
        actual = rust.get("/api/backups", headers=headers)
        _assert_response(actual, expected)
        if token is admin:
            assert expected.status_code == 200
        else:
            assert expected.status_code == 401

    # 5. POST /api/backups (create)
    for token in (None, viewer, revoked):
        headers = _headers(token)
        expected = python.post("/api/backups", headers=headers)
        actual = rust.post("/api/backups", headers=headers)
        assert actual.status_code == expected.status_code == 401

    py_create = python.post("/api/backups", headers=_headers(admin))
    rs_create = rust.post("/api/backups", headers=_headers(admin), timeout=30)
    assert py_create.status_code == 200
    assert rs_create.status_code == 200
    py_name = py_create.json().get("name")
    rs_name = rs_create.json().get("name")

    # 6. GET /api/backups/{name} (download)
    if py_name and rs_name:
        for token in (None, viewer, revoked):
            headers = _headers(token)
            expected = python.get(f"/api/backups/{py_name}", headers=headers)
            actual = rust.get(f"/api/backups/{rs_name}", headers=headers)
            assert actual.status_code == expected.status_code == 401

        expected = python.get(f"/api/backups/{py_name}", headers=_headers(admin))
        actual = rust.get(f"/api/backups/{rs_name}", headers=_headers(admin))
        assert actual.status_code == expected.status_code == 200
        assert actual.headers.get("cache-control") == expected.headers.get("cache-control")
        assert actual.content.startswith(b"SQLite format 3\x00") and len(actual.content) >= 4096
        assert expected.content.startswith(b"SQLite format 3\x00") and len(expected.content) >= 4096

    # 7. GET /api/update/status
    for token in (admin, viewer, revoked, None):
        headers = _headers(token)
        expected = python.get("/api/update/status", headers=headers)
        actual = rust.get("/api/update/status", headers=headers)
        if token is admin:
            assert actual.status_code == expected.status_code == 200
            legacy, current = expected.json(), actual.json()
            # Read-only checking is now independent of native install readiness.
            # Assert the intentional extension; legacy state and progress stay identical.
            assert current.pop("can_check") is True
            codes = current.pop("install_blockers")
            hint = current.pop("install_hint")
            assert current["supported"] == (not codes)
            if codes:
                assert hint and hint == current["message"]
                assert "Стабильную версию можно проверить" in hint
                assert set(codes) <= {"path_unit_unavailable", "revision_missing", "revision_unreadable", "revision_invalid"}
                assert legacy.pop("message") and current.pop("message")
            assert current == legacy
        else:
            _assert_response(actual, expected)
            assert expected.status_code == 401

    # 8. DELETE /api/backups/{name} (remove) using an identical filename so admin_audit matches
    # Note: source and destination share the same parent/backups dir in http_rooms_parity.
    if py_name and rs_name:
        shared_name = "termokontur-manual-20260101T000000Z-abcdef012345.sqlite3"
        backups_dir = Path(destination).parent / "backups"
        for token in (None, viewer, revoked):
            headers = _headers(token)
            expected = python.delete(f"/api/backups/{shared_name}", headers=headers)
            actual = rust.delete(f"/api/backups/{shared_name}", headers=headers)
            assert actual.status_code == expected.status_code == 401

        shutil.copy2(backups_dir / py_name, backups_dir / shared_name)
        expected = python.delete(f"/api/backups/{shared_name}", headers=_headers(admin))
        shutil.copy2(backups_dir / rs_name, backups_dir / shared_name)
        actual = rust.delete(f"/api/backups/{shared_name}", headers=_headers(admin))
        _assert_response(actual, expected)

        (backups_dir / py_name).unlink(missing_ok=True)
        (backups_dir / rs_name).unlink(missing_ok=True)
        assert expected.status_code == 200

    print("Wave 143 parity passed")
