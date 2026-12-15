"""Compare Rust credential/session decisions with Python on a synthetic database."""
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import time

from starlette.requests import Request
from termokontur import auth, db
from termokontur.web import access


def main():
    binary = Path(os.environ.get("TERMOKONTUR_RUST_BINARY") or ("target/release/termokontur-prototype" + (".exe" if os.name == "nt" else ""))).resolve()
    with tempfile.TemporaryDirectory(prefix="tk-auth-parity-") as tmp:
        source = Path(tmp) / "source.sqlite3"
        backup = Path(tmp) / "backup.sqlite3"
        os.environ.update(TERMOKONTUR_DB=str(source),
                          TERMOKONTUR_ADMIN_PASSWORD="synthetic-admin-123",
                          TERMOKONTUR_SECRET="test-only-signing-secret-" + "a" * 40)
        db.initialize()
        auth.bootstrap()
        with db.connect() as conn:
            conn.execute("INSERT INTO rooms(id,building,floor,name,kind,min_temp,max_temp,active,created_at) VALUES(1,'Школа','','101','Кабинет',18,24,1,'2026-01-01')")
        auth.save_building_account("viewer", "Школа", "пароль-123456", None)

        def refresh():
            with closing(sqlite3.connect(source)) as src, closing(sqlite3.connect(backup)) as dst:
                src.backup(dst)

        def rust(payload):
            before = hashlib.sha256(backup.read_bytes()).digest()
            result = subprocess.run([str(binary), "--check-auth", str(backup)],
                                    input=json.dumps(payload), text=True,
                                    capture_output=True, check=True)
            assert hashlib.sha256(backup.read_bytes()).digest() == before
            return json.loads(result.stdout)

        refresh()
        for username, password in [("", "synthetic-admin-123"), ("", "wrong"),
                                   ("viewer", "пароль-123456"), ("viewer", "wrong"),
                                   ("unknown", "пароль-123456"), ("' OR 1=1 --", "wrong")]:
            expected = bool(auth.check_building_password(username, password)) if username else auth.check_password(password)
            assert rust({"mode": "password", "username": username, "password": password}) == {"valid": expected}
        assert rust({"mode": "password", "username": "", "password": "a" * 4097}) == {"valid": False}

        def viewer_cookie():
            data = f"v:viewer:{int(time.time())+3600}:abcdefghijklmnop"
            return f"{data}:{access._building_signature(data, auth.building_account('viewer'))}"

        def compare(cookie):
            request = Request({"type": "http", "headers": [(b"cookie", ("tk_session=" + cookie).encode())]})
            if access.authenticated(request):
                expected = {"authenticated": True}
            elif account := access._building_session(request):
                expected = {"authenticated": True, "building": account["building"]}
            else:
                expected = {"authenticated": False}
            assert rust({"mode": "session", "cookie": cookie}) == expected

        admin_cookie = access.session_cookie()
        viewer = viewer_cookie()
        expired = f"{int(time.time())-60}:abcdefghijklmnop"
        expired += ":" + access.signature(expired + ":" + str(auth.session_epoch()))
        for cookie in (admin_cookie, viewer, "", "garbage", expired, admin_cookie[:-1] + ("0" if admin_cookie[-1] != "0" else "1"), "x"*257):
            compare(cookie)
        access._revoke(admin_cookie)
        refresh()
        compare(admin_cookie)
        compare(viewer)
        auth.save_building_account("viewer", "Школа", None, None)
        refresh()
        compare(viewer)
        new_viewer = viewer_cookie()
        new_admin = access.session_cookie()
        compare(new_viewer)
        compare(new_admin)
        assert auth.change_password("synthetic-admin-123", "new-admin-12345")
        refresh()
        compare(new_admin)
        compare(new_viewer)
        compare(access.session_cookie())
        print("Offline password and session parity passed")


if __name__ == "__main__":
    main()
