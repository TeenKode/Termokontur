"""Parity checks for uploaded sensor firmware and bundled-image downloads."""
import hashlib
import io
import json
import struct
import zipfile

from termokontur import __version__


def _binary(version):
    image = bytearray(1024)
    image[0] = 0xE9
    struct.pack_into("<H", image, 12, 5)
    struct.pack_into("<I", image, 32, 0xABCD5432)
    image[48:80] = version.encode().ljust(32, b"\0")
    image[80:112] = b"termokontur-sensor".ljust(32, b"\0")
    return bytes(image)


def _kit(version, fill=0xFF, variant=False):
    image = bytearray([fill]) * 0x20400
    image[0] = 0xE9
    struct.pack_into("<H", image, 12, 5)
    app = 0x20000
    image[app] = 0xE9
    struct.pack_into("<H", image, app + 12, 5)
    struct.pack_into("<I", image, app + 32, 0xABCD5432)
    image[app + 48:app + 80] = version.encode().ljust(32, b"\0")
    image[app + 80:app + 112] = b"termokontur-sensor".ljust(32, b"\0")
    partitions = (("nvs", 1, 2, 0x9000, 0x6000), ("otadata", 1, 0, 0xF000, 0x2000),
                  ("phy_init", 1, 1, 0x11000, 0x1000), ("factory_setup", 1, 65, 0x12000, 0x4000),
                  ("ota_0", 0, 16, 0x20000, 0x1C0000), ("ota_1", 0, 17, 0x1E0000, 0x1C0000),
                  ("datalog", 1, 64, 0x3A0000, 0x60000))
    for index, (name, kind, subtype, offset, size) in enumerate(partitions):
        struct.pack_into("<HBBII16sI", image, 0x8000 + 32 * index, 0x50AA, kind, subtype,
                         offset, size, name.encode().ljust(16, b"\0"), 0)
    if variant:
        image[0x16000] = 0xFE
    manifest = {"version": version, "source_commit": "a" * 40,
                "files": {"factory.bin": {"sha256": hashlib.sha256(image).hexdigest(),
                                            "size": len(image)}}}
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as archive:
        archive.writestr("factory.bin", image)
        archive.writestr("manifest.json", json.dumps(manifest))
    return out.getvalue()


def _post_file(python, rust, path, data, name, admin):
    headers = {"Cookie": "tk_session=" + admin}
    files = {"file": (name, data)}
    expected = python.post(path, headers=headers, files=files)
    actual = rust.post(path, headers=headers, files=files)
    assert (actual.status_code, actual.json()) == (expected.status_code, expected.json()), (
        path, actual.status_code, actual.text, expected.status_code, expected.text)
    return expected


def _get_binary(python, rust, path, token):
    headers = {} if token is None else {"Cookie": "tk_session=" + token}
    expected = python.get(path, headers=headers)
    actual = rust.get(path, headers=headers)
    assert actual.status_code == expected.status_code, (path, actual.status_code, expected.status_code)
    if expected.status_code == 200:
        assert actual.content == expected.content
        for key in ("content-type", "content-disposition", "cache-control"):
            assert actual.headers.get(key) == expected.headers.get(key), (path, key)
    else:
        assert "detail" in actual.json() and "detail" in expected.json()


def compare(python, rust, admin, viewer, revoked, source, destination):
    """Compare installer/firmware uploads and bundled binary retrieval."""
    bad_kit = b"not a firmware zip"
    old_kit = _kit("1.40.0")
    current_kit = _kit(__version__)
    files = {"Cookie": "tk_session=" + admin}
    for token in (None, viewer, revoked):
        headers = {} if token is None else {"Cookie": "tk_session=" + token}
        for path, data, name in (("/api/sensors/installer", old_kit, "kit.zip"),
                                 ("/api/sensors/firmware", _binary("0.2.0"), "sensor.bin")):
            expected = python.post(path, headers=headers, files={"file": (name, data)})
            actual = rust.post(path, headers=headers, files={"file": (name, data)})
            assert actual.status_code == expected.status_code == 401
    _get_binary(python, rust, "/api/sensors/firmware/bundled/1.40.0/esp32-c3.bin", admin)
    initial = python.get("/api/sensors/firmware/bundled", headers=files)
    initial_rust = rust.get("/api/sensors/firmware/bundled", headers=files)
    assert (initial.status_code, initial.json()) == (initial_rust.status_code, initial_rust.json()) == (200, None)
    expected = python.post("/api/sensors/installer", headers=files, files={"file": ("bad.zip", bad_kit)})
    actual = rust.post("/api/sensors/installer", headers=files, files={"file": ("bad.zip", bad_kit)})
    assert actual.status_code == expected.status_code == 422
    import warnings
    duplicate = io.BytesIO(old_kit)
    with warnings.catch_warnings(), zipfile.ZipFile(duplicate,"a") as archive:
        warnings.simplefilter("ignore",UserWarning)
        archive.writestr("manifest.json",archive.read("manifest.json"))
    assert _post_file(python,rust,"/api/sensors/installer",duplicate.getvalue(),"duplicate.zip",admin).status_code == 422
    assert _post_file(python, rust, "/api/sensors/installer", old_kit, "kit.zip", admin).status_code == 200
    _post_file(python, rust, "/api/sensors/installer", old_kit, "kit.zip", admin)
    expected = python.post("/api/sensors/installer", headers=files, files={"file": ("kit.zip", _kit("1.40.0", variant=True))})
    actual = rust.post("/api/sensors/installer", headers=files, files={"file": ("kit.zip", _kit("1.40.0", variant=True))})
    assert actual.status_code == expected.status_code == 409
    _post_file(python, rust, "/api/sensors/installer", current_kit, "current.zip", admin)
    for path in ("/api/sensors/firmware/bundled", f"/api/sensors/firmware/bundled/{__version__}"):
        expected = python.get(path, headers=files)
        actual = rust.get(path, headers=files)
        assert actual.status_code == expected.status_code
        if path.endswith("bundled"):
            assert actual.json() == expected.json()
    for target in ("esp32-c3", "esp32-c3-factory"):
        _get_binary(python, rust, f"/api/sensors/firmware/bundled/{__version__}/{target}.bin", admin)
    _get_binary(python, rust, f"/api/sensors/firmware/bundled/0.0.0/esp32-c3.bin", admin)
    for token in (None, viewer, revoked):
        headers = {} if token is None else {"Cookie": "tk_session=" + token}
        for path in ("/api/sensors/firmware/bundled", f"/api/sensors/firmware/bundled/{__version__}/esp32-c3.bin"):
            expected = python.get(path, headers=headers)
            actual = rust.get(path, headers=headers)
            assert actual.status_code == expected.status_code == 401
    for status in (200,409):
        assert _post_file(python, rust, "/api/sensors/firmware", _binary("0.2.0"), "sensor.bin", admin).status_code == status
    assert _post_file(python,rust,"/api/sensors/firmware",bytes(0x1c0001),"large.bin",admin).status_code == 422
    current_binary = _binary(__version__)
    expected = python.post("/api/sensors/firmware", headers=files, files={"file": ("sensor.bin", current_binary)})
    actual = rust.post("/api/sensors/firmware", headers=files, files={"file": ("sensor.bin", current_binary)})
    assert actual.status_code == expected.status_code == 409

    # Bundled OTA assignment parity on a deterministic device fixture so admin_audit matches.
    import sqlite3
    did = "bundled-ota-probe"
    for dbpath in (source, destination):
        with sqlite3.connect(dbpath) as conn:
            conn.execute(
                "INSERT INTO sensor_devices(id,name,room_id,model,firmware,config,enrollment_until,created_at) "
                "VALUES(?,?,?,?,?,?,?,?)",
                (did, "Bundled OTA probe", 1, "c3-sht40-v1", "0.1.0",
                 '{"version":1,"enabled":true,"measure_s":1800,"send_s":3600}', 0, "2026-01-01T00:00:00+00:00"),
            )
            conn.commit()
    try:
        for query, want_status in ((f"?bundled_version=0.0.0", 404), (f"?bundled_version={__version__}", 200), ("", 200)):
            expected = python.put(f"/api/sensors/devices/{did}/ota{query}", headers=files)
            actual = rust.put(f"/api/sensors/devices/{did}/ota{query}", headers=files)
            assert (actual.status_code, actual.json()) == (expected.status_code, expected.json()), (
                query, actual.status_code, actual.text, expected.status_code, expected.text)
            assert actual.status_code == want_status
    finally:
        for dbpath in (source, destination):
            with sqlite3.connect(dbpath) as conn:
                conn.execute("DELETE FROM sensor_events WHERE device_id=?", (did,))
                conn.execute("DELETE FROM sensor_devices WHERE id=?", (did,))
                conn.execute("DELETE FROM sensor_firmware WHERE version=?", (__version__,))
                conn.commit()
    print("Firmware upload and bundled-image parity passed")
