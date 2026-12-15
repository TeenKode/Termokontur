"""Parity checks for wave 144: TLS status/CA/apply and sensor bootstrap."""


def _headers(token=None):
    return {} if token is None else {"Cookie": "tk_session=" + token}


def _assert_json_parity(actual, expected):
    assert actual.status_code == expected.status_code, (
        actual.status_code, expected.status_code, actual.text, expected.text)
    assert actual.json() == expected.json(), (actual.json(), expected.json())


def compare(python, rust, admin, viewer, revoked, source, destination):
    """Compare TLS status, sensor-CA, apply, and sensor bootstrap in exact mirrored order."""
    # 1. GET /api/tls/status
    for token in (None, viewer, revoked, admin):
        expected = python.get("/api/tls/status", headers=_headers(token))
        actual = rust.get("/api/tls/status", headers=_headers(token))
        _assert_json_parity(actual, expected)
        assert expected.status_code == (200 if token is admin else 401)

    # 2. GET /api/tls/sensor-ca
    for token in (None, viewer, revoked, admin):
        expected = python.get("/api/tls/sensor-ca", headers=_headers(token))
        actual = rust.get("/api/tls/sensor-ca", headers=_headers(token))
        _assert_json_parity(actual, expected)
        assert expected.status_code == (200 if token is admin else 401)

    # 3. DELETE /api/tls/sensor-ca
    for token in (None, viewer, revoked, admin):
        expected = python.delete("/api/tls/sensor-ca", headers=_headers(token))
        actual = rust.delete("/api/tls/sensor-ca", headers=_headers(token))
        _assert_json_parity(actual, expected)
        assert expected.status_code == (200 if token is admin else 401)

    # 4. POST /api/tls/apply
    for token in (None, viewer, revoked, admin):
        expected = python.post("/api/tls/apply", headers=_headers(token))
        actual = rust.post("/api/tls/apply", headers=_headers(token))
        _assert_json_parity(actual, expected)
        assert expected.status_code == (409 if token is admin else 401)

    # 5. GET & POST /api/sensors/bootstrap (public)
    for method in ("GET", "POST"):
        expected = python.request(method, "/api/sensors/bootstrap")
        actual = rust.request(method, "/api/sensors/bootstrap")
        assert actual.status_code == expected.status_code == 200
        a, e = actual.json(), expected.json()
        assert abs(a.pop("time") - e.pop("time")) <= 5
        assert a == e, (method, a, e)

    print("Wave 144 parity passed")
