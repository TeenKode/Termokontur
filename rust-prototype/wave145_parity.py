"""Parity checks for wave 145: XLSX/PDF exports, MAX webhook/diagnostics."""


def _headers(token=None):
    return {} if token is None else {"Cookie": "tk_session=" + token}


def compare(python, rust, admin, viewer, revoked, source, destination):
    """Compare report exports, MAX diagnostics, and MAX webhook in exact mirrored order."""
    params = {"start": "2026-01-01", "end": "2026-01-07"}

    # 1. GET /api/reports/export.xlsx
    for token in (None, revoked):
        expected = python.get("/api/reports/export.xlsx", headers=_headers(token), params=params)
        actual = rust.get("/api/reports/export.xlsx", headers=_headers(token), params=params)
        assert actual.status_code == expected.status_code == 401
    for token in (admin, viewer):
        expected = python.get("/api/reports/export.xlsx", headers=_headers(token), params=params)
        actual = rust.get("/api/reports/export.xlsx", headers=_headers(token), params=params)
        assert actual.status_code == expected.status_code == 200
        assert actual.content.startswith(b"PK\x03\x04")
        assert expected.content.startswith(b"PK\x03\x04")
    expected = python.get("/api/reports/export.xlsx", headers=_headers(viewer), params={**params, "building": "Другой"})
    actual = rust.get("/api/reports/export.xlsx", headers=_headers(viewer), params={**params, "building": "Другой"})
    assert actual.status_code == expected.status_code == 403

    # 2. GET /api/reports/export.pdf
    for token in (None, revoked):
        expected = python.get("/api/reports/export.pdf", headers=_headers(token), params=params)
        actual = rust.get("/api/reports/export.pdf", headers=_headers(token), params=params)
        assert actual.status_code == expected.status_code == 401
    for token in (admin, viewer):
        expected = python.get("/api/reports/export.pdf", headers=_headers(token), params=params)
        actual = rust.get("/api/reports/export.pdf", headers=_headers(token), params=params)
        if expected.status_code == 200:
            assert actual.status_code == 200 and actual.content.startswith(b"%PDF-")
        else:
            assert expected.status_code == 503
            assert actual.status_code in (200, 503)
            if actual.status_code == 200:
                assert actual.content.startswith(b"%PDF-")
    expected = python.get("/api/reports/export.pdf", headers=_headers(viewer), params={**params, "building": "Другой"})
    actual = rust.get("/api/reports/export.pdf", headers=_headers(viewer), params={**params, "building": "Другой"})
    assert actual.status_code == expected.status_code == 403

    # 3. GET /api/max/diagnostics
    for token in (None, viewer, revoked):
        expected = python.get("/api/max/diagnostics", headers=_headers(token))
        actual = rust.get("/api/max/diagnostics", headers=_headers(token))
        assert actual.status_code == expected.status_code == 401
    expected = python.get("/api/max/diagnostics", headers=_headers(admin))
    actual = rust.get("/api/max/diagnostics", headers=_headers(admin))
    assert actual.status_code == expected.status_code == 200
    a, e = actual.json(), expected.json()
    assert a.get("mode") == e.get("mode")

    # 4. POST /api/max/webhook (unconfigured -> 403)
    expected = python.post("/api/max/webhook", json={"update_type": "bot_started"})
    actual = rust.post("/api/max/webhook", json={"update_type": "bot_started"})
    assert actual.status_code == expected.status_code == 403

    print("Wave 145 parity passed")
