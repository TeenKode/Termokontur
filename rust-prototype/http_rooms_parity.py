"""HTTP parity for protected room catalog on a synthetic offline copy."""
from contextlib import closing
import csv
import io
import hashlib
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import time

import httpx
from fastapi.testclient import TestClient
from termokontur import auth, db
from termokontur.sensors import Config
from termokontur.app import create_app
from termokontur.web import access


def admin_read_parity(rust, python, admin, viewer, revoked):
    """Compare protected administrative GETs, including ignored query filters."""
    routes = {
        "/api/audit": ("?limit=1", "?limit=999"),
        "/api/building-accounts": ("?building=Школа", "?building=Другой"),
        "/api/reports/subscriptions": ("?limit=1",),
        "/api/school-calendar": ("?building=Школа",),
        "/api/max/users": ("?building=Школа", "?room_id=1"),
        "/api/max/pairing-codes": ("?room_id=1", "?room_id=999"),
        "/api/notifications/recipients": ("?building=Школа",),
        "/api/notifications/history": ("?limit=1", "?limit=999"),
    }
    for path, queries in routes.items():
        for query in ("", *queries):
            url = path + query
            expected = python.get(url, headers={"Cookie": "tk_session=" + admin})
            actual = rust.get(url, headers={"Cookie": "tk_session=" + admin})
            assert (actual.status_code, actual.json()) == (expected.status_code, expected.json()), (
                url, actual.status_code, actual.json(), expected.status_code, expected.json())
            assert actual.headers["cache-control"] == expected.headers["cache-control"], url
            assert actual.json(), (url, "fixture unexpectedly empty")
            for token in (None, viewer, revoked, "invalid"):
                headers = {} if token is None else {"Cookie": "tk_session=" + token}
                denied = rust.get(url, headers=headers)
                baseline = python.get(url, headers=headers)
                assert (denied.status_code, denied.json()) == (baseline.status_code, baseline.json()), (
                    url, token, denied.status_code, baseline.status_code)
                assert denied.status_code == 401, (url, token, denied.status_code)
    print("Protected administrative GET parity passed")


def main():
    binary = Path(os.environ.get("TERMOKONTUR_RUST_BINARY") or ("target/release/termokontur-prototype" + (".exe" if os.name == "nt" else ""))).resolve()
    with tempfile.TemporaryDirectory(prefix="tk-http-parity-") as tmp:
        source = Path(tmp) / "source.sqlite3"
        backup = Path(tmp) / "backup.sqlite3"
        os.environ.update(TERMOKONTUR_DB=str(source),
                          TERMOKONTUR_ADMIN_PASSWORD="synthetic-admin-123",
                          TERMOKONTUR_SECRET="test-only-signing-secret-" + "a" * 40)
        db.initialize()
        auth.bootstrap()
        with db.connect() as conn:
            conn.executemany(
                "INSERT INTO rooms(id,building,floor,name,kind,min_temp,max_temp,active,created_at) VALUES(?,?,?,?,?,?,?,?,?)",
                [(1,"Школа","","101","Кабинет",18,24,1,"2026-01-01"),
                 (2,"Школа","","102","Кабинет",18,24,0,"2026-01-01")])
        with db.connect() as conn:
            conn.execute("INSERT INTO max_users VALUES(?,?,?,?,?)", ("10", "Анна", "Иванова", "anna", "2026-01-01"))
            conn.execute("INSERT INTO max_bindings VALUES(?,?)",("10",1))
            conn.execute("UPDATE rooms SET name=? WHERE id=1",("=формула; \"кавычки\"",))
            conn.executemany("INSERT INTO readings(id,room_id,value,source,reporter,observed_at,external_id) VALUES(?,?,?,?,?,?,?)", [
                (1,1,20.5,"manual","@формула; текст","2026-02-01T01:00:00+00:00",None),
                (2,1,21,"max","MAX:10","2026-02-02T01:00:00+00:00","a"),
                (3,2,22,"ha","датчик","2026-02-03T01:00:00+00:00","b"),
            ])
            conn.execute("INSERT INTO max_reading_corrections VALUES(?,?,?,?,?,?,?)", ("event-a","10",2,20,21,"2026-02-02","2026-02-03"))
            conn.execute("INSERT INTO admin_audit(recorded_at,method,route,target,status) VALUES(?,?,?,?,?)",
                         ("2026-02-02T00:00:00+00:00", "POST", "/api/rooms", "room_id=1", 201))
            conn.execute("INSERT INTO report_subscriptions(user_id,building,frequency,send_time,weekday,enabled,created_at) VALUES(?,?,?,?,?,?,?)",
                         ("10", "Школа", "weekly", "08:30", 1, 1, "2026-02-02T00:00:00+00:00"))
            conn.execute("INSERT INTO pairing_codes(digest,room_id,expires_at) VALUES(?,?,?)",
                         ("f" * 64, 1, "2099-01-01T00:00:00+00:00"))
            conn.execute("INSERT INTO settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                         ("school_calendar", '{"weekly":{"Школа":[0,1,2,3,4]},"exceptions":[]}'))
            batch_stamp = time.strftime("%Y-%m-%dT%H:%M:%S+00:00", time.gmtime(time.time() - 86400))
            conn.execute("INSERT INTO notification_batches(id,created_at,text,recipients,silent,payload_hash) VALUES(?,?,?,?,?,?)",
                         ("parity-batch", batch_stamp, "Synthetic notification", 1, 0, "e" * 64))
            conn.execute("INSERT INTO notification_recipients(batch_id,user_id,event_id) VALUES(?,?,?)",
                         ("parity-batch", "10", "parity-event"))

            conn.execute("INSERT INTO sensor_devices(id,name,room_id,enrollment_until,config,created_at) VALUES(?,?,?,?,?,?)",
                         ("sensor-test","Тестовый датчик",1,0,"{}","2026-01-01"))
            conn.executemany("INSERT INTO sensor_records(device_id,seq,room_id,measured_at,received_at,boot_id,uptime_s,time_quality,temperature,humidity,battery_mv,interval_s,error,fingerprint) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",[
                ("sensor-test",1,1,1700000000,1700000001,"boot-1",100,"ntp",20.5,45.0,3900,1800,"","f1"),
                ("sensor-test",2,1,None,1700001801,"boot-1",1900,"unknown",None,None,3800,1800,"read_error","f2"),
                ("sensor-test",3,1,1700003600,1700003601,"boot-1",3700,"ntp",22.0,42.5,3700,1800,"","f3"),
            ])
            conn.executemany("INSERT INTO sensor_events(device_id,at,kind,detail) VALUES(?,?,?,?)",[
                ("sensor-test",1700000000,"enroll","synthetic"),
                ("sensor-test",1700003600,"sync","synthetic"),
            ])
            conn.execute("INSERT INTO sensor_firmware(version,model,sha256,image,created_at) VALUES(?,?,?,?,?)",
                         ("test-firmware","c3-sht40-v1","0"*64,b"synthetic","2026-01-01"))

            # Exercise binary responses and selection by latest installer ID.
            conn.executemany("INSERT INTO sensor_installers(id,version,sha256,source_commit,image,created_at) VALUES(?,?,?,?,?,?)", [
                (1,"9.0.0","a"*64,"older",b"old\x00image","2026-01-01"),
                (2,"1.0.0","b"*64,"latest-id",bytes(range(256)),"2026-01-02"),
            ])
            # Cross the CSV fetchmany(500) boundary and include CSV quoting,
            # Unicode, nulls, numeric formatting and records from an old room.
            conn.execute("INSERT INTO sensor_devices(id,name,room_id,enrollment_until,config,created_at) VALUES('csv-fixture','CSV',1,0,?,'2026-01-01')", (Config().model_dump_json(),))
            conn.executemany("INSERT INTO sensor_records(device_id,seq,room_id,measured_at,received_at,boot_id,uptime_s,time_quality,temperature,humidity,battery_mv,interval_s,error,fingerprint) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)", [
                ("csv-fixture",seq,2 if seq==502 else 1,None if seq==501 else 1700000000+seq,
                 1700001000+seq,"csv-boot",seq,"unknown" if seq==501 else "sntp",
                 None if seq==501 else -0.25, None if seq==501 else 45.0,0,1800,
                 'ошибка,"строка"\r\nещё' if seq==501 else "",f"csv-{seq}")
                for seq in range(1,503)
            ])

            config=Config().model_dump_json()
            previous=Config(version=2,send_s=3600,measure_s=60).model_dump_json()
            current=Config(version=3).model_dump_json()
            now=int(time.time())
            conn.execute("UPDATE sensor_devices SET config=?,token_hash=?,enrollment_hash=?,hardware_id=?,last_seen=?,config_version=1,battery_mv=4000,next_send_hint=? WHERE id='sensor-test'",
                         (config,"secret-token-hash","secret-enrollment-hash","hardware-test",now-100,now+10000))
            for ident,model,enabled,hw,seen,battery,version,cfg,hint,incomplete in [
                ("disabled","c3-sht40-v1",0,"hw-d",now,4000,1,config,None,0),
                ("waiting","c3-sht40-v1",1,"hw-w",None,None,0,config,now+10000,0),
                ("unregistered","c3-sht40-v1",1,None,None,None,0,config,None,0),
                ("retired","old-model",1,"hw-r",now,4000,1,config,None,0),
                ("stale","c3-sht40-v1",1,"hw-s",now-100000,4000,1,config,now-10000,0),
                ("low","c3-sht40-v1",1,"hw-l",now,3400,1,config,now+10000,0),
                ("incomplete","c3-sht40-v1",1,"hw-i",now,4000,1,config,now+10000,1),
                ("pending","c3-sht40-v1",1,"hw-p",now,4000,2,current,None,0),
                ("unknown-config","c3-sht40-v1",1,"hw-u",now,4000,2,current,None,0),
            ]:
                conn.execute("INSERT INTO sensor_devices(id,name,room_id,enrollment_until,config,created_at,model,enabled,hardware_id,last_seen,battery_mv,config_version,next_send_hint,sync_incomplete) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                             (ident,ident,1,0,cfg,"2026-01-01T00:00:00+00:00",model,enabled,hw,seen,battery,version,hint,incomplete))
            conn.execute("INSERT INTO sensor_config_history VALUES(?,?,?)",("pending",2,previous))
            conn.execute("INSERT INTO sensor_boot_debug VALUES(?,?,?,?,?,?,?)",("sensor-test","a"*32,300,1,0,now+10000,None))
            conn.execute("INSERT INTO sensor_boot_debug VALUES(?,?,?,?,?,?,?)",("disabled","b"*32,900,0,1,now-10000,None))
            conn.execute("INSERT INTO sensor_boot_debug VALUES(?,?,?,?,?,?,?)",("low","c"*32,1800,1,1,now-10000,now-20000))
        auth.save_building_account("viewer", "Школа", "viewer-test-123", None)
        admin = access.session_cookie()
        payload = f"v:viewer:{int(time.time())+3600}:abcdefghijklmnop"
        viewer = payload + ":" + access._building_signature(payload, auth.building_account("viewer"))
        revoked = access.session_cookie()
        access._revoke(revoked)
        with closing(sqlite3.connect(source)) as src, closing(sqlite3.connect(backup)) as dst:
            src.backup(dst)
        before = hashlib.sha256(backup.read_bytes()).digest()
        with subprocess.Popen([str(binary), "--serve-offline", str(backup)]) as server:
            try:
                with httpx.Client(base_url="http://127.0.0.1:18092", timeout=5, trust_env=False) as rust, TestClient(create_app()) as python:
                    deadline = time.monotonic()+15
                    while True:
                        try:
                            if rust.get("/health").status_code == 200:
                                break
                        except httpx.TransportError:
                            pass
                        if time.monotonic() >= deadline or server.poll() is not None:
                            raise RuntimeError("Offline Rust server did not start")
                        time.sleep(.1)
                    admin_read_parity(rust, python, admin, viewer, revoked)
                    for token in (None, admin, viewer, revoked, "invalid"):
                        headers = {"Cookie": "tk_session="+token} if token is not None else {}
                        for query in ("", "?include_inactive=true", "?include_inactive=false", "?include_inactive=yes", "?include_inactive=invalid"):
                            path = "/api/rooms"+query
                            expected = python.get(path, headers=headers)
                            actual = rust.get(path, headers=headers)
                            assert (actual.status_code, actual.json()) == (expected.status_code, expected.json()), (path, expected.status_code, actual.status_code, expected.json(), actual.json())
                            for name in ("cache-control", "x-content-type-options", "x-frame-options", "referrer-policy", "content-security-policy"):
                                assert actual.headers[name] == expected.headers[name], name
                    for token in (None, admin, viewer, revoked, "invalid"):
                        headers = {"Cookie": "tk_session="+token} if token is not None else {}
                        for path in ("/api/readings", "/api/readings?limit=1", "/api/readings?room_id=1&limit=2",
                                     "/api/readings?room_id=999", "/api/readings?room_id=bad",
                                     "/api/readings?limit=0", "/api/readings?limit=1001",
                                     "/api/readings?room_id=bad&limit=bad",
                                     "/api/readings/1/corrections", "/api/readings/2/corrections",
                                     "/api/readings/999/corrections", "/api/readings/bad/corrections"):
                            expected = python.get(path, headers=headers)
                            actual = rust.get(path, headers=headers)
                            assert (actual.status_code, actual.json()) == (expected.status_code, expected.json()), (path, expected.status_code, actual.status_code, expected.json(), actual.json())
                            assert actual.headers["cache-control"] == expected.headers["cache-control"]

                    for token in (None,admin,viewer,revoked,"invalid"):
                        headers = {} if token is None else {"Cookie":"tk_session="+token}
                        for path in ("/api/rooms/export.csv","/api/rooms/export.csv?include_inactive=false",
                                     "/api/rooms/export.csv?include_inactive=bad","/api/export.csv",
                                     "/api/export.csv?room_id=1","/api/export.csv?room_id=999",
                                     "/api/export.csv?room_id=bad"):
                            expected=python.get(path,headers=headers)
                            actual=rust.get(path,headers=headers)
                            assert actual.status_code==expected.status_code,(path,actual.status_code,expected.status_code)
                            if expected.status_code==200:
                                assert actual.content==expected.content,(path,actual.content,expected.content)
                                for name in ("content-type","content-disposition","cache-control"):
                                    assert actual.headers[name]==expected.headers[name],name
                            else:
                                assert actual.json()==expected.json(),(path,actual.json(),expected.json())

                    for token in (None,admin,viewer,revoked,"invalid"):
                        headers={} if token is None else {"Cookie":"tk_session="+token}
                        for path in (
                            "/api/sensors/devices/sensor-test/records",
                            "/api/sensors/devices/sensor-test/records?limit=1",
                            "/api/sensors/devices/sensor-test/records?before_seq=3&limit=2",
                            "/api/sensors/devices/sensor-test/records?before_seq=1",
                            "/api/sensors/devices/sensor-test/records?limit=0",
                            "/api/sensors/devices/sensor-test/records?limit=5001",
                            "/api/sensors/devices/sensor-test/records?before_seq=9007199254740992",
                            "/api/sensors/devices/sensor-test/records?before_seq=bad",
                            "/api/sensors/devices/unknown/records",
                            "/api/sensors/devices/sensor-test/events",
                            "/api/sensors/devices/unknown/events",
                            "/api/sensors/firmware",
                            "/api/sensors/devices",
                            "/api/sensors/devices/sensor-test/boot-debug",
                            "/api/sensors/devices/disabled/boot-debug",
                            "/api/sensors/devices/low/boot-debug",
                            "/api/sensors/devices/waiting/boot-debug",
                            "/api/sensors/devices/unknown/boot-debug",
                            "/api/sensors/devices/retired/boot-debug",
                        ):
                            expected=python.get(path,headers=headers)
                            actual=rust.get(path,headers=headers)
                            assert (actual.status_code,actual.json())==(expected.status_code,expected.json()),(path,actual.status_code,actual.json(),expected.status_code,expected.json())
                    for token in (None,admin,viewer,revoked,"invalid"):
                        headers={} if token is None else {"Cookie":"tk_session="+token}
                        for device,query in (
                            ("sensor-test",""),("csv-fixture",""),("waiting",""),
                            ("retired",""),("unknown",""),
                            # CSV has no query parameters: pagination and filters
                            # (including malformed values) must be ignored.
                            ("csv-fixture","?limit=1&before_seq=2&room_id=1"),
                            ("csv-fixture","?limit=bad&before_seq=bad"),
                        ):
                            path=f"/api/sensors/devices/{device}/records.csv"+query
                            actual,expected=rust.get(path,headers=headers),python.get(path,headers=headers)
                            assert actual.status_code==expected.status_code,(path,actual.status_code,expected.status_code)
                            for name in ("content-type","cache-control","x-content-type-options","x-frame-options","referrer-policy","content-security-policy"):
                                assert actual.headers.get(name)==expected.headers.get(name),(path,name)
                            if expected.status_code==200:
                                assert actual.content==expected.content,(path,actual.content[:200],expected.content[:200])
                                assert actual.headers["content-disposition"]==expected.headers["content-disposition"]==f'attachment; filename="{device}.csv"'
                                assert actual.headers["cache-control"]=="no-store"
                                assert actual.content.startswith(b"\xef\xbb\xbf")
                                rows=list(csv.reader(io.StringIO(actual.content.decode("utf-8-sig"),newline="")))
                                assert rows[0]==["seq","measured_at","received_at","time_quality","temperature","humidity","battery_mv","error"]
                                if device=="csv-fixture":
                                    assert len(rows)==503 and rows[1][0]=="502" and rows[-1][0]=="1"
                                    assert rows[2]==["501","","1700001501","unknown","","","0",'ошибка,"строка"\r\nещё']
                                elif device in ("waiting","retired"):
                                    assert len(rows)==1
                            else:
                                assert actual.json()==expected.json(),(path,actual.json(),expected.json())
                        for path in ("/api/sensors/installer","/api/sensors/installer/1/factory.bin",
                                     "/api/sensors/installer/2/factory.bin","/api/sensors/installer/999/factory.bin",
                                     "/api/sensors/installer/bad/factory.bin"):
                            actual,expected=rust.get(path,headers=headers),python.get(path,headers=headers)
                            assert actual.status_code==expected.status_code,(path,actual.status_code,expected.status_code)
                            for name in ("content-type","cache-control","x-content-type-options","x-frame-options","referrer-policy","content-security-policy"):
                                assert actual.headers.get(name)==expected.headers.get(name),(path,name)
                            if expected.status_code==200 and path.endswith("factory.bin"):
                                assert actual.content==expected.content==(b"old\x00image" if "/1/" in path else bytes(range(256)))
                                assert actual.headers["content-type"]=="application/octet-stream"
                                assert actual.headers["cache-control"]=="no-store"
                            else:
                                assert actual.json()==expected.json(),(path,actual.json(),expected.json())
                                if expected.status_code==200:
                                    assert actual.json()==dict(id=2,version="1.0.0",sha256="b"*64,source_commit="latest-id",size=256)
                    print("Protected sensor CSV and installer read parity passed")

                    for method in ("POST", "PATCH", "DELETE", "OPTIONS"):
                        # POST /api/rooms exists in Python but writes are deliberately
                        # absent from this experimental Rust server.
                        actual = rust.request(method, "/api/rooms", headers={"Cookie":"tk_session="+admin})
                        assert actual.status_code == 405
                    assert rust.get("/api/rooms", headers={"Cookie":f"tk_session={admin}; tk_session={viewer}"}).status_code == 401
            finally:
                server.terminate()
                server.wait(timeout=10)
        assert hashlib.sha256(backup.read_bytes()).digest() == before
        print("Offline authenticated HTTP catalog and readings parity passed")
        dashboard_parity(binary, source, Path(tmp) / "dashboard.sqlite3", admin, viewer, revoked)
        write_http_parity(binary, source, backup, Path(tmp) / "writable.sqlite3", admin, viewer, revoked)


def dashboard_parity(binary, source, snapshot, admin, viewer, revoked):
    from datetime import datetime, timedelta, timezone
    from zoneinfo import ZoneInfo

    with closing(sqlite3.connect(source)) as src, closing(sqlite3.connect(snapshot)) as dst:
        src.backup(dst)
    os.environ["TERMOKONTUR_DB"] = str(snapshot)
    zone = ZoneInfo("Asia/Vladivostok")
    today = datetime.now(zone).replace(hour=0, minute=0, second=0, microsecond=0)
    with db.connect() as conn:
        conn.execute("INSERT OR REPLACE INTO settings VALUES('timezone','Asia/Vladivostok')")
        conn.execute("INSERT INTO rooms(id,building,name,created_at) VALUES(101,'Детсад','Группа', '2025-01-01')")
        conn.execute("INSERT INTO rooms(id,building,name,created_at) VALUES(102,'Школа','Актовый зал', '2025-01-01')")
        for room, day, seconds, value in [
            (1,-89,0,21.5), (1,-90,86399,18), (1,-6,0,20), (1,-6,1,22),
            (1,-6,2,18), (102,-6,0,25), (101,-1,86399,21), (101,0,0,26),
        ]:
            observed = (today + timedelta(days=day, seconds=seconds)).astimezone(timezone.utc)
            conn.execute("INSERT INTO readings(room_id,value,source,reporter,observed_at) VALUES(?,?,'manual','test',?)",
                         (room,value,observed.isoformat(timespec="seconds")))
    try:
        with subprocess.Popen([str(binary), "--serve-offline", str(snapshot)]) as server:
            try:
                with httpx.Client(base_url="http://127.0.0.1:18092", timeout=5, trust_env=False) as rust, TestClient(create_app()) as python:
                    deadline = time.monotonic()+15
                    while True:
                        try:
                            if rust.get("/health").status_code == 200:
                                break
                        except httpx.TransportError:
                            pass
                        if time.monotonic() >= deadline or server.poll() is not None:
                            raise RuntimeError("Dashboard test server did not start")
                        time.sleep(.1)
                    for token in (None, admin, viewer, revoked, "invalid"):
                        headers = {"Cookie":"tk_session="+token} if token else {}
                        for path in ("/api/session", "/api/daily", "/api/dashboard",
                                     "/api/dashboard/history", "/api/dashboard/history?days=7",
                                     "/api/dashboard/history?days=30", "/api/dashboard/history?days=90",
                                     "/api/dashboard/history?building=Детсад", "/api/dashboard/history?building=нет",
                                     "/api/dashboard/history?days=5", "/api/dashboard/history?days=95",
                                     "/api/dashboard/history?days=10", "/api/dashboard/history?days=bad"):
                            expected, actual = python.get(path,headers=headers), rust.get(path,headers=headers)
                            assert expected.status_code == actual.status_code,(path,expected.status_code,actual.status_code,actual.text[:200])
                            left,right=expected.json(),actual.json()
                            if "generated_at" in left:
                                stamp=datetime.fromisoformat(right.pop("generated_at"))
                                assert abs((stamp-datetime.fromisoformat(left.pop("generated_at"))).total_seconds()) < 5
                            assert left == right,(path,[(key,str(left.get(key))[:300],str(right.get(key))[:300]) for key in left if left[key]!=right.get(key)])
                            if token==viewer and "rooms" in right:
                                assert all(r["building"]=="Школа" for r in right["rooms"])
                    print("Session, scoped dashboard, history and daily parity passed")
            finally:
                server.terminate()
                server.wait(timeout=10)
    finally:
        os.environ["TERMOKONTUR_DB"] = str(source)


def write_http_parity(binary, source, backup, destination, admin, viewer, revoked):
    """Only the explicitly created writable copy is affected by HTTP POST."""
    before = hashlib.sha256(backup.read_bytes()).digest()
    with subprocess.Popen([str(binary), "--serve-write-copy", str(backup), str(destination)]) as server:
        try:
            with httpx.Client(base_url="http://127.0.0.1:18092", timeout=5, trust_env=False) as rust, TestClient(create_app()) as python:
                deadline = time.monotonic() + 15
                while True:
                    try:
                        if rust.get("/health").status_code == 200:
                            break
                    except httpx.TransportError:
                        pass
                    if time.monotonic() >= deadline or server.poll() is not None:
                        raise RuntimeError("Writable Rust server did not start")
                    time.sleep(.1)
                # Calendar writes are compared on the two independent writable
                # copies.  Failed writes must leave the last valid schedule in
                # place, since later parity checks depend on stable fixtures.
                def calendar_put(payload, token=admin):
                    headers = {"Host": "testserver"}
                    if token is not None:
                        headers["Cookie"] = "tk_session=" + token
                    expected = python.put("/api/school-calendar", headers=headers, json=payload)
                    actual = rust.put("/api/school-calendar", headers=headers, json=payload)
                    if expected.status_code == 200:
                        assert actual.status_code == 200, (actual.status_code, actual.text)
                        assert actual.json() == expected.json(), (actual.json(), expected.json())
                    else:
                        assert actual.status_code == expected.status_code, (
                            actual.status_code, expected.status_code)
                        assert "detail" in actual.json() and "detail" in expected.json()
                        if isinstance(expected.json()["detail"], str):
                            assert actual.json()["detail"] == expected.json()["detail"]
                    assert actual.headers["cache-control"] == expected.headers["cache-control"]
                    return expected, actual

                valid_calendar = {
                    "weekly": {"Школа": [0, 2, 4]},
                    "exceptions": [],
                }
                calendar_put(valid_calendar)
                with_exception = {
                    "weekly": {"Школа": [0, 2, 4]},
                    "exceptions": [{"building": "Школа", "start": "2026-02-10",
                                    "end": "2026-02-12", "expected": False}],
                }
                calendar_put(with_exception)
                calendar_get = lambda: (python.get("/api/school-calendar", headers={"Cookie": "tk_session=" + admin}),
                                        rust.get("/api/school-calendar", headers={"Cookie": "tk_session=" + admin}))
                expected_before, actual_before = calendar_get()
                assert actual_before.json() == expected_before.json() == with_exception | {
                    "default_weekdays": [0, 1, 2, 3, 4], "buildings": ["Школа"]}
                for invalid in (
                    {"weekly": {"Другой корпус": [0]}, "exceptions": []},
                    {"weekly": {"Школа": [0]}, "exceptions": [
                        {"building": "Школа", "start": "2026-02-10", "end": "2026-02-12", "expected": False},
                        {"building": "Школа", "start": "2026-02-12", "end": "2026-02-14", "expected": True},
                    ]},
                    {"weekly": {"Школа": ["not-a-day"]}, "exceptions": []},
                ):
                    calendar_put(invalid)
                    expected_after, actual_after = calendar_get()
                    assert expected_after.status_code == actual_after.status_code == 200
                    assert actual_after.json() == expected_after.json() == expected_before.json()
                for token in (None, viewer, revoked, "invalid"):
                    expected, actual = calendar_put(valid_calendar, token=token)
                    assert expected.status_code == actual.status_code == 401
                    assert "detail" in expected.json() and "detail" in actual.json()
                print("School calendar write parity passed")
                import admin_writes_parity, assignment_parity
                for suite in (admin_writes_parity, assignment_parity):
                    suite.compare(python, rust, admin, viewer, revoked, source, destination)
                for token, origin, payload in [
                    (None, None, {"room_id":1,"value":21}),
                    (viewer, None, {"room_id":1,"value":21}),
                    (revoked, None, {"room_id":1,"value":21}),
                    (admin, "https://wrong.example", {"room_id":1,"value":21}),
                    (admin, None, {"room_id":1,"value":21.25}),
                    (admin, "http://testserver", {"room_id":1,"value":"-40"}),
                    (admin, None, {"room_id":2,"value":21}),
                    (admin, None, {"room_id":999,"value":21}),
                    (admin, None, {"room_id":0,"value":21}),
                    (admin, None, {"room_id":1,"value":61}),
                    (admin, None, {"room_id":1}),
                ]:
                    headers = {"Host":"testserver"}
                    if token is not None:
                        headers["Cookie"] = "tk_session="+token
                    if origin is not None:
                        headers["Origin"] = origin
                    expected = python.post("/api/readings",headers=headers,json=payload)
                    actual = rust.post("/api/readings",headers=headers,json=payload)
                    a, e = actual.json(), expected.json()
                    if expected.status_code == 201:
                        from datetime import datetime
                        for obj in (a,e):
                            assert datetime.fromisoformat(obj.pop("observed_at")).utcoffset().total_seconds() == 0
                    assert (actual.status_code,a) == (expected.status_code,e), (payload, actual.status_code,a,expected.status_code,e)
                    assert actual.headers["cache-control"] == expected.headers["cache-control"]


                for token, origin, payload in [
                    (None,None,{"building":"Школа","name":"301"}),
                    (viewer,None,{"building":"Школа","name":"301"}),
                    (admin,"https://wrong.example",{"building":"Школа","name":"301"}),
                    (admin,None,{"building":" Школа ","name":" 301 ","floor":"3"}),
                    (admin,None,{"building":"Школа","name":"301"}),
                    (admin,None,{"building":"Школа","name":"302","min_temp":20,"max_temp":"25"}),
                    (admin,None,{"building":"Школа","name":" "}),
                    (admin,None,{"building":"Школа","name":"303","min_temp":25,"max_temp":24}),
                    (admin,None,{"building":"Школа"}),
                    (admin,None,{"building":"Школа","name":"303","min_temp":-41}),
                    (admin,None,{"building":"Школа","name":"x"*101}),
                ]:
                    headers = {"Host":"testserver"}
                    if token is not None:
                        headers["Cookie"] = "tk_session="+token
                    if origin is not None:
                        headers["Origin"] = origin
                    expected = python.post("/api/rooms",headers=headers,json=payload)
                    actual = rust.post("/api/rooms",headers=headers,json=payload)
                    a,e = actual.json(),expected.json()
                    if expected.status_code == 201:
                        from datetime import datetime
                        for obj in (a,e):
                            assert datetime.fromisoformat(obj.pop("created_at")).utcoffset().total_seconds() == 0
                    assert (actual.status_code,a) == (expected.status_code,e), (payload,actual.status_code,a,expected.status_code,e)
                print("Protected HTTP room creation parity passed")

                for method,path,payload in [
                    ("PATCH","/api/rooms/3",{"name":" 311 ","active":False}),
                    ("PATCH","/api/rooms/3",{"active":False}),
                    ("PATCH","/api/rooms/3",{"name":"302","active":True}),
                    ("PATCH","/api/rooms/3",{"active":True}),
                    ("PATCH","/api/rooms/3",{"floor":None}),
                    ("PATCH","/api/rooms/3",{"min_temp":30}),
                    ("PATCH","/api/rooms/999",{"active":False}),
                    ("POST","/api/rooms/bulk",{"building":"Школа","names":["301"," 401 ","402"]}),
                    ("POST","/api/rooms/bulk",{"building":"Школа","names":["501"," 501 "]}),
                    ("POST","/api/rooms/bulk",{"building":"Школа","names":[""]}),
                ]:
                    headers = {"Host":"testserver","Cookie":"tk_session="+admin}
                    expected = python.request(method,path,headers=headers,json=payload)
                    actual = rust.request(method,path,headers=headers,json=payload)
                    a,e = actual.json(),expected.json()
                    if expected.status_code == 200 and method == "PATCH":
                        a.pop("created_at")
                        e.pop("created_at")
                    assert (actual.status_code,a) == (expected.status_code,e), (method,path,payload,actual.status_code,a,expected.status_code,e)
                print("Protected HTTP room patch and bulk parity passed")


                for method,path,payload in [
                    ("PUT","/api/sensors/devices/sensor-test/config",{}),
                    ("PUT","/api/sensors/devices/pending/config",{"version":1,"wifi_min_mv":3100,"cutoff_mv":3400,"ota_min_mv":0}),
                    ("PUT","/api/sensors/devices/sensor-test/config",{"measure_s":0}),
                    ("PUT","/api/sensors/devices/sensor-test/config",{"enabled":1}),
                    ("PUT","/api/sensors/devices/sensor-test/config",{"extra":1}),
                    ("PUT","/api/sensors/devices/retired/config",{}),
                    ("PUT","/api/sensors/devices/unknown/config",{}),
                    ("PATCH","/api/sensors/devices/sensor-test",{"name":" Новое имя ","room_id":3,"enabled":True}),
                    ("PATCH","/api/sensors/devices/sensor-test",{"name":"Новое имя","room_id":2,"enabled":True}),
                    ("PATCH","/api/sensors/devices/sensor-test",{"name":"Новое имя","room_id":3,"enabled":False}),
                    ("PATCH","/api/sensors/devices/sensor-test",{"name":"Новое имя","room_id":3,"enabled":"true"}),
                    ("PATCH","/api/sensors/devices/retired",{"name":"старый","room_id":1,"enabled":True}),
                ]:
                    headers={"Host":"testserver","Cookie":"tk_session="+admin}
                    actual=rust.request(method,path,headers=headers,json=payload)
                    expected=python.request(method,path,headers=headers,json=payload)
                    assert (actual.status_code,actual.json())==(expected.status_code,expected.json()),(method,path,payload,actual.status_code,actual.json(),expected.status_code,expected.json())
                print("Sensor configuration and assignment parity passed")

                # Queue operations generate distinct random IDs. Verify structure
                # and behavior, not equality of independently generated secrets.
                headers={"Host":"testserver","Cookie":"tk_session="+admin}
                for path,payload in [
                    ("/api/sensors/devices/sensor-test/boot-debug",{}),
                    ("/api/sensors/devices/disabled/boot-debug",{}),
                    ("/api/sensors/devices/retired/boot-debug",{}),
                    ("/api/sensors/devices/unknown/boot-debug",{}),
                    ("/api/sensors/devices/sensor-test/boot-debug",{"duration_s":301}),
                    ("/api/sensors/devices/sensor-test/boot-debug",{"send_now":1}),
                ]:
                    actual=rust.put(path,headers=headers,json=payload)
                    expected=python.put(path,headers=headers,json=payload)
                    assert (actual.status_code,actual.json())==(expected.status_code,expected.json()),(path,payload,actual.json(),expected.json())
                # Use another enabled, enrolled sensor for the successful queue.
                for path in (source,destination):
                    with closing(sqlite3.connect(path)) as conn:
                        conn.execute("UPDATE sensor_devices SET token_hash='synthetic-token-hash' WHERE id='waiting'")
                        conn.commit()
                path="/api/sensors/devices/waiting/boot-debug"
                actual=rust.put(path,headers=headers,json={"duration_s":900,"send_now":False})
                expected=python.put(path,headers=headers,json={"duration_s":900,"send_now":False})
                assert actual.status_code==expected.status_code==200
                a,e=actual.json(),expected.json()
                a_id,e_id=a.pop("command_id"),e.pop("command_id")
                assert len(a_id)==len(e_id)==32 and all(c in "0123456789abcdef" for c in a_id+e_id)
                assert abs(a.pop("expires_at")-e.pop("expires_at"))<=5
                assert a==e
                for token in (None,viewer,revoked):
                    h={"Host":"testserver"} if token is None else {"Host":"testserver","Cookie":"tk_session="+token}
                    assert rust.put(path,headers=h,json={}).status_code==python.put(path,headers=h,json={}).status_code==401
                for path2 in (path+"?command_id="+"f"*32,path+"?command_id=bad",
                              "/api/sensors/devices/low/boot-debug"):
                    actual=rust.delete(path2,headers=headers)
                    expected=python.delete(path2,headers=headers)
                    assert (actual.status_code,actual.json())==(expected.status_code,expected.json()),(path2,actual.json(),expected.json())
                actual=rust.delete(path+"?command_id="+a_id,headers=headers)
                expected=python.delete(path+"?command_id="+e_id,headers=headers)
                assert (actual.status_code,actual.json())==(expected.status_code,expected.json())==(200,{"ok":True})
                assert rust.get(path,headers=headers).json()==python.get(path,headers=headers).json() is None
                print("Sensor boot debug queue and cancel parity passed")

                headers={"Host":"testserver","Cookie":"tk_session="+admin}
                for payload in ({"name":"Датчик","room_id":2},{"name":"Датчик","room_id":999},
                                {"name":"Датчик","room_id":1,"model":"old"},{"name":"","room_id":1},
                                {"name":"Датчик","room_id":"1"}):
                    actual=rust.post("/api/sensors/devices",headers=headers,json=payload)
                    expected=python.post("/api/sensors/devices",headers=headers,json=payload)
                    assert (actual.status_code,actual.json())==(expected.status_code,expected.json()),(payload,actual.json(),expected.json())
                import json
                import re
                setup={"sensor_type":"sht3x","config":Config(send_s=3600).model_dump()}
                for path in (source,destination):
                    with closing(sqlite3.connect(path)) as conn:
                        conn.execute("INSERT OR REPLACE INTO settings(key,value) VALUES('sensor_setup_defaults',?)",(json.dumps(setup),))
                        conn.execute("INSERT INTO sensor_identities(fingerprint,public_key,hardware_id,sensor_type,firmware,state,device_id,created_at,last_seen) VALUES(?,?,?,?,?,?,?,?,?)",
                                     ("synthetic-fp","synthetic-pub","hw-l","sht4x","1.0.0","approved","low",1700000000,1700000000))
                        conn.commit()
                payload={"name":" Новый датчик ","room_id":1}
                created=[]
                for client,path in ((rust,destination),(python,source)):
                    response=client.post("/api/sensors/devices",headers=headers,json=payload)
                    assert response.status_code==200,response.text
                    data=response.json()
                    assert re.fullmatch(r"tk-[0-9a-f]{16}",data["device_id"])
                    assert re.fullmatch(r"[A-Za-z0-9_-]{43}",data["code"])
                    assert data["expires_in"]==604800
                    with closing(sqlite3.connect(path)) as conn:
                        row=conn.execute("SELECT name,room_id,enrollment_hash,enrollment_until,config,sensor_type,token_hash FROM sensor_devices WHERE id=?",(data["device_id"],)).fetchone()
                        assert row[:3]==("Новый датчик",1,hashlib.sha256(data["code"].encode()).hexdigest())
                        assert abs(row[3]-int(time.time())-604800)<=5
                        assert json.loads(row[4])==setup["config"] and row[5:]==("sht3x",None)
                        created.append((path,data["device_id"]))
                for ident in ("sensor-test","low","unknown","retired"):
                    path="/api/sensors/devices/"+ident+"/rekey"
                    actual=rust.post(path,headers=headers)
                    expected=python.post(path,headers=headers)
                    assert actual.status_code==expected.status_code
                    a,e=actual.json(),expected.json()
                    if ident=="sensor-test":
                        for data,dbpath in ((a,destination),(e,source)):
                            assert re.fullmatch(r"[A-Za-z0-9_-]{43}",data.pop("code")) is not None
                            with closing(sqlite3.connect(dbpath)) as conn:
                                assert conn.execute("SELECT token_hash FROM sensor_devices WHERE id=?",(ident,)).fetchone()==(None,)
                        assert a==e
                    else:
                        assert a==e,(ident,a,e)
                # Generated IDs differ by design: assert the generated rows above,
                # then remove just those fixtures before comparing shared IDs.
                for path,ident in created:
                    with closing(sqlite3.connect(path)) as conn:
                        conn.execute("DELETE FROM sensor_events WHERE device_id=?",(ident,))
                        conn.execute("DELETE FROM sensor_devices WHERE id=?",(ident,))
                        conn.commit()
                print("Sensor registration and rekey parity passed")

                # Deterministic enrollment tokens must be identical on retries.
                import hmac
                code="synthetic-code-"+"x"*32
                device="tk-0123456789abcdef"
                now=int(time.time())
                for path in (source,destination):
                    with closing(sqlite3.connect(path)) as conn:
                        conn.execute("INSERT INTO sensor_devices(id,name,room_id,enrollment_hash,enrollment_until,config,created_at) VALUES(?,?,?,?,?,?,?)",
                                     (device,"Enrollment test",1,hashlib.sha256(code.encode()).hexdigest(),now+3600,Config().model_dump_json(),"2026-01-01T00:00:00+00:00"))
                        conn.commit()
                payload={"device_id":device,"code":code,"hardware_id":"0123456789ab","model":"c3-sht40-v1","sensor_type":"sht3x"}
                for data in ({**payload,"code":"z"*43},payload,payload,{**payload,"hardware_id":"0123456789ac"},
                             {**payload,"hardware_id":"invalid"},{**payload,"code":"short"},
                             {**payload,"device_id":"tk-0000000000000000"}):
                    actual=rust.post("/api/sensors/enroll",json=data)
                    expected=python.post("/api/sensors/enroll",json=data)
                    assert (actual.status_code,actual.json())==(expected.status_code,expected.json()),(actual.status_code,expected.status_code)
                    if actual.status_code==200:
                        assert actual.json()["token"]==hmac.new(code.encode(),(device+":"+payload["hardware_id"]).encode(),"sha256").hexdigest()
                with closing(sqlite3.connect(source)) as py,closing(sqlite3.connect(destination)) as rs:
                    query="SELECT hardware_id,token_hash,sensor_type,enrollment_hash FROM sensor_devices WHERE id=?"
                    assert rs.execute(query,(device,)).fetchone()==py.execute(query,(device,)).fetchone()
                print("Deterministic sensor enrollment parity passed")

                # Exercise first sync, idempotent retry, rollback on a conflict,
                # lost-sequence acknowledgement, and persisted fingerprints.
                token=hmac.new(code.encode(),(device+":"+payload["hardware_id"]).encode(),"sha256").hexdigest()
                path="/api/sensors/devices/"+device+"/sync"
                auth_header={"Authorization":"Bearer "+token}
                def record(seq,temp=20.5):
                    return dict(seq=seq,boot_id="0123456789abcdef",uptime_s=100,
                                measured_at=1700000000+seq,time_quality="sntp",
                                temperature=temp,humidity=45.0,battery_mv=3900,interval_s=1800)
                def packet(records,next_seq,lost=0,**kw):
                    return dict(model="c3-sht40-v1",sensor_type="sht3x",firmware="1.0.0",
                                records=records,next_seq=next_seq,lost=lost,rssi=-60,
                                battery_mv=3900,config_version=1,boots=1,**kw)
                for data,headers in [
                    (packet([record(1)],2),{}),
                    (packet([record(1)],2),auth_header),
                    (packet([record(1)],2),auth_header),
                    (packet([record(1,22)],2),auth_header),
                    (packet([record(2),record(4)],5),auth_header),
                    (packet([record(2),record(4)],5,1),auth_header),
                    (packet([],6,1,journal_end=True),auth_header),
                    (packet([],6,2,journal_end=True),auth_header),
                ]:
                    actual=rust.post(path,json=data,headers=headers)
                    expected=python.post(path,json=data,headers=headers)
                    a,e=actual.json(),expected.json()
                    if expected.status_code==200:
                        assert abs(a.pop("time")-e.pop("time"))<=5
                    assert (actual.status_code,a)==(expected.status_code,e),(data,actual.status_code,a,expected.status_code,e)
                with closing(sqlite3.connect(source)) as py,closing(sqlite3.connect(destination)) as rs:
                    for query in (
                        "SELECT seq,room_id,measured_at,temperature,humidity,fingerprint FROM sensor_records WHERE device_id=? ORDER BY seq",
                        "SELECT ack_seq,lost,acknowledged_lost,sync_incomplete,enrollment_hash FROM sensor_devices WHERE id=?",
                        "SELECT generation,attempts,next_retry,error FROM sensor_mqtt_outbox WHERE device_id=?",
                    ):
                        assert rs.execute(query,(device,)).fetchall()==py.execute(query,(device,)).fetchall(),query
                print("Transactional sensor synchronization parity passed")

                # Upload is a separate milestone. Use existing stored firmware
                # bytes and compare both authorization and exact download content.
                for dbpath in (source,destination):
                    with closing(sqlite3.connect(dbpath)) as conn:
                        conn.execute("INSERT INTO sensor_firmware(version,model,sha256,image,created_at) VALUES(?,?,?,?,?)",
                                     ("2.0.0","c3-sht40-v1",hashlib.sha256(b"ota-image").hexdigest(),b"ota-image","2026-01-01"))
                        conn.commit()
                ota_path="/api/sensors/devices/"+device+"/ota"
                image_path="/api/sensors/devices/"+device+"/firmware/2"
                for query in ("?firmware_id=999","?firmware_id=0","?firmware_id=2&bundled_version=2.0.0",
                              "?firmware_id=2"):
                    actual=rust.put(ota_path+query,headers={"Host":"testserver","Cookie":"tk_session="+admin})
                    expected=python.put(ota_path+query,headers={"Host":"testserver","Cookie":"tk_session="+admin})
                    assert (actual.status_code,actual.json())==(expected.status_code,expected.json()),(query,actual.json(),expected.json())
                for h in ({},{"Authorization":"Bearer wrong"},auth_header):
                    actual=rust.get(image_path,headers=h)
                    expected=python.get(image_path,headers=h)
                    assert (actual.status_code,actual.content)==(expected.status_code,expected.content)
                    if actual.status_code==200:
                        assert actual.content==b"ota-image"
                        assert actual.headers["content-type"]==expected.headers["content-type"]
                actual=rust.put(ota_path,headers={"Host":"testserver","Cookie":"tk_session="+admin})
                expected=python.put(ota_path,headers={"Host":"testserver","Cookie":"tk_session="+admin})
                assert (actual.status_code,actual.json())==(expected.status_code,expected.json())==(200,{"ok":True})
                assert rust.get(image_path,headers=auth_header).status_code==python.get(image_path,headers=auth_header).status_code==403
                print("Stored firmware assignment and download parity passed")

                # Configuration only: do not start a broker or publish in tests.
                headers={"Host":"testserver","Cookie":"tk_session="+admin}
                path="/api/sensors/mqtt"
                def normalize_mqtt(response):
                    data=response.json()
                    if isinstance(data,dict) and "outbox" in data:
                        data["outbox"].sort(key=lambda row:row["device_id"])
                        assert "password" not in data
                    return response.status_code,data
                assert normalize_mqtt(rust.get(path,headers=headers))==normalize_mqtt(python.get(path,headers=headers))
                for payload in ({"enabled":True},{"port":0},{"host":"bad host"},{"tls":1},
                                {"enabled":False,"host":"mqtt.test","username":"synthetic","password":"synthetic-secret"},
                                {"enabled":False,"host":"mqtt.test","username":"synthetic","password":None},
                                {"enabled":False,"host":"mqtt.test","password":""}):
                    actual=rust.put(path,headers=headers,json=payload)
                    expected=python.put(path,headers=headers,json=payload)
                    assert normalize_mqtt(actual)==normalize_mqtt(expected),(payload,actual.status_code,expected.status_code)
                with closing(sqlite3.connect(source)) as py,closing(sqlite3.connect(destination)) as rs:
                    query="SELECT device_id,generation,attempts,next_retry,error FROM sensor_mqtt_outbox ORDER BY device_id"
                    assert rs.execute(query).fetchall()==py.execute(query).fetchall()
                print("MQTT configuration and durable generation parity passed")

                # Compare the actual MQTT topics and decoded payloads without
                # starting a broker or exposing stored MQTT credentials.
                from termokontur import sensor_mqtt, sensors
                for ident in ("sensor-test","waiting","low",device):
                    with db.connect() as conn:
                        d=sensors.get_device(conn,ident)
                        latest=conn.execute("SELECT * FROM sensor_records WHERE device_id=? AND error='' ORDER BY seq DESC LIMIT 1",(ident,)).fetchone()
                    expected=list(sensor_mqtt.messages(d,latest,sensor_mqtt.configuration()))
                    preview_before=hashlib.sha256(destination.read_bytes()).digest()
                    raw=subprocess.run([str(binary),"--mqtt-preview",str(destination),ident],capture_output=True,text=True,check=True)
                    actual=json.loads(raw.stdout)
                    assert hashlib.sha256(destination.read_bytes()).digest()==preview_before
                    def normalized_messages(messages):
                        result=[]
                        for topic,payload in messages:
                            result.append((topic,json.loads(payload) if payload.startswith("{") else payload))
                        return result
                    assert normalized_messages(actual)==normalized_messages(expected),ident
                print("MQTT discovery topic and payload parity passed")

                # Exercise the exact compare-and-delete/update semantics on
                # isolated copies, including an obsolete acknowledgement.
                with closing(sqlite3.connect(destination)) as conn:
                    generation=conn.execute("SELECT generation FROM sensor_mqtt_outbox WHERE device_id=?",(device,)).fetchone()[0]
                queue_source=destination
                for index,(gen,delivered,changed) in enumerate([
                    (generation-1,True,False),
                    (generation-1,False,False),
                    (generation,False,True),
                    (generation,True,True),
                ]):
                    target=destination.with_name(f"mqtt-result-{index}.sqlite3")
                    queue_before=hashlib.sha256(queue_source.read_bytes()).digest()
                    raw=subprocess.run([str(binary),"--mqtt-result-copy",str(queue_source),str(target)],
                        input=json.dumps(dict(device_id=device,generation=gen,delivered=delivered,error="TimeoutError")),text=True,capture_output=True,check=True)
                    assert json.loads(raw.stdout)=={"changed":changed}
                    assert hashlib.sha256(queue_source.read_bytes()).digest()==queue_before
                    with closing(sqlite3.connect(target)) as conn:
                        row=conn.execute("SELECT generation,attempts,next_retry,error FROM sensor_mqtt_outbox WHERE device_id=?",(device,)).fetchone()
                        if index==3: assert row is None
                        elif index==2:
                            assert row[:2]==(generation,1) and row[3]=="TimeoutError"
                            assert abs(row[2]-int(time.time())-60)<=5
                        else: assert row==(generation,0,0,"")
                    queue_source=target
                print("MQTT generation-aware acknowledgment and retry passed")

                # A local protocol fixture acknowledges retained QoS 1 messages.
                # It is not a mock of the Rust queue: actual TCP MQTT is exchanged.
                import socket
                import threading
                def run_broker(acknowledge):
                    listener=socket.socket()
                    listener.bind(("127.0.0.1",0))
                    listener.listen(1)
                    listener.settimeout(10)
                    received=[]
                    errors=[]
                    def recv_exact(conn,n):
                        result=b""
                        while len(result)<n:
                            chunk=conn.recv(n-len(result))
                            if not chunk: raise EOFError()
                            result+=chunk
                        return result
                    def packet(conn):
                        kind=recv_exact(conn,1)[0]
                        length=0
                        multiplier=1
                        while True:
                            byte=recv_exact(conn,1)[0]
                            length+=(byte&127)*multiplier
                            if not byte&128: break
                            multiplier*=128
                            assert multiplier<=128**3
                        return kind,recv_exact(conn,length)
                    def worker():
                        try:
                            with listener:
                                conn,_=listener.accept()
                                with conn:
                                    conn.settimeout(10)
                                    kind,_=packet(conn)
                                    assert kind==0x10
                                    conn.sendall(b"\x20\x02\x00\x00")
                                    while True:
                                        try: kind,body=packet(conn)
                                        except EOFError: break
                                        if kind==0xe0: break
                                        assert kind&0xf6==0x32 and kind&1
                                        size=int.from_bytes(body[:2],"big")
                                        topic=body[2:2+size].decode()
                                        packet_id=body[2+size:4+size]
                                        received.append((topic,body[4+size:].decode()))
                                        if not acknowledge: break
                                        conn.sendall(b"\x40\x02"+packet_id)
                        except Exception as exc:
                            errors.append(exc)
                    thread=threading.Thread(target=worker,daemon=True)
                    port=listener.getsockname()[1]
                    thread.start()
                    return port,thread,received,errors
                for acknowledge in (True,False):
                    port,thread,received,errors=run_broker(acknowledge)
                    mqtt_source=destination.with_name(f"mqtt-transport-{acknowledge}.sqlite3")
                    mqtt_target=destination.with_name(f"mqtt-delivery-{acknowledge}.sqlite3")
                    with closing(sqlite3.connect(destination)) as src,closing(sqlite3.connect(mqtt_source)) as dst:
                        src.backup(dst)
                        dst.execute("UPDATE sensor_devices SET last_seen=NULL WHERE id<>?",(device,))
                        dst.execute("DELETE FROM sensor_mqtt_outbox WHERE device_id<>?",(device,))
                        cfg=dict(enabled=True,host="127.0.0.1",port=port,tls=False,username="",password=None,discovery_prefix="homeassistant")
                        dst.execute("UPDATE sensor_mqtt_settings SET data=? WHERE id=1",(json.dumps(cfg),))
                        dst.commit()
                    before_transport=hashlib.sha256(mqtt_source.read_bytes()).digest()
                    result=subprocess.run([str(binary),"--mqtt-drain-copy",str(mqtt_source),str(mqtt_target)],
                                          capture_output=True,text=True,check=True,timeout=20)
                    thread.join(10)
                    assert not thread.is_alive() and not errors, errors
                    assert hashlib.sha256(mqtt_source.read_bytes()).digest()==before_transport
                    outcome=json.loads(result.stdout)
                    with closing(sqlite3.connect(mqtt_target)) as conn:
                        row=conn.execute("SELECT attempts,next_retry,error FROM sensor_mqtt_outbox WHERE device_id=?",(device,)).fetchone()
                    if acknowledge:
                        assert outcome=={"attempted":1,"delivered":1,"failed":0} and row is None,outcome
                        assert len(received)==6,received
                        assert received[-1][0]==f"termokontur/{device}/availability"
                    else:
                        assert outcome=={"attempted":1,"delivered":0,"failed":1},outcome
                        assert row[0]==1 and row[1]>int(time.time()) and row[2] in ("ConnectionError","TimeoutError"),row
                print("MQTT TCP publish and actual PUBACK parity passed")

                # Existing P-256 protocol, with real DER signatures generated in Python.
                from cryptography.hazmat.primitives.asymmetric import ec
                from cryptography.hazmat.primitives import hashes, serialization
                private=ec.generate_private_key(ec.SECP256R1())
                public=private.public_key().public_bytes(serialization.Encoding.X962,serialization.PublicFormat.UncompressedPoint)
                fp=hashlib.sha256(public).hexdigest()
                identity=dict(public_key=public.hex(),hardware_id="0123456789ab",sensor_type="sht3x",firmware="1.0.0")
                challenge_path="/api/sensors/auth/challenge"
                proof_path="/api/sensors/auth/prove"
                for bad in ({**identity,"public_key":"04"+"00"*64},{**identity,"hardware_id":"bad"}):
                    a,e=rust.post(challenge_path,json=bad),python.post(challenge_path,json=bad)
                    assert (a.status_code,a.json())==(e.status_code,e.json()),(a.status_code,e.status_code)
                for client,dbpath in ((rust,destination),(python,source)):
                    def issue():
                        reply=client.post(challenge_path,json=identity)
                        assert reply.status_code==200,reply.status_code
                        data=reply.json()
                        assert data["message"]=="\n".join(("TK-AUTH-1",data["challenge"],fp,identity["hardware_id"],identity["sensor_type"],identity["firmware"]))
                        assert data["expires_in"]==60
                        sig=private.sign(data["message"].encode(),ec.ECDSA(hashes.SHA256())).hex()
                        return {**identity,"challenge":data["challenge"],"signature":sig}
                    payload=issue()
                    wrong={**payload,"signature":"00"*32}
                    assert client.post(proof_path,json=wrong).status_code==401
                    assert client.post(proof_path,json=payload).json()=={"status":"pending","fingerprint":fp}
                    assert client.post(proof_path,json=payload).status_code==401
                    with closing(sqlite3.connect(dbpath)) as conn:
                        assert conn.execute("SELECT state,device_id FROM sensor_identities WHERE fingerprint=?",(fp,)).fetchone()==("pending",None)
                        assert conn.execute("SELECT count FROM sensor_auth_limits WHERE bucket=?",("proof:key:"+fp,)).fetchone()==(3,)
                        conn.execute("UPDATE sensor_identities SET state='approved',device_id=? WHERE fingerprint=?",(device,fp))
                        conn.commit()
                    payload=issue()
                    reply=client.post(proof_path,json=payload)
                    assert reply.status_code==200,reply.status_code
                    data=reply.json()
                    assert data["status"]=="approved" and data["fingerprint"]==fp and data["device_id"]==device
                    assert len(data["token"])==64
                    with closing(sqlite3.connect(dbpath)) as conn:
                        assert conn.execute("SELECT token_hash FROM sensor_devices WHERE id=?",(device,)).fetchone()==(hashlib.sha256(data["token"].encode()).hexdigest(),)
                        conn.execute("UPDATE sensor_devices SET token_hash=? WHERE id=?",(hashlib.sha256(token.encode()).hexdigest(),device))
                        conn.execute("DELETE FROM sensor_identities WHERE fingerprint=?",(fp,))
                        conn.commit()
                    for index in range(6):
                        assert client.post(challenge_path,json=identity).status_code==200,index
                    assert client.post(challenge_path,json=identity).status_code==429
                print("P-256 challenge, proof, replay protection and durable throttling passed")

                # Factory tickets must not be consumed by an invalid proof or
                # different hardware; the original holder can retry after success.
                factory_key=ec.generate_private_key(ec.SECP256R1())
                factory_pub=factory_key.public_key().public_bytes(serialization.Encoding.X962,serialization.PublicFormat.UncompressedPoint)
                factory_fp=hashlib.sha256(factory_pub).hexdigest()
                factory_identity=dict(public_key=factory_pub.hex(),hardware_id="abcdef012345",sensor_type="sht4x",firmware="1.0.0")
                ticket="a7"*32
                ticket_hash=hashlib.sha256(ticket.encode()).hexdigest()
                for client,dbpath in ((rust,destination),(python,source)):
                    with closing(sqlite3.connect(dbpath)) as conn:
                        conn.execute("INSERT INTO sensor_factory_tickets(ticket_hash,hardware_id,name,room_id,sensor_type,config,expires) VALUES(?,?,?,?,?,?,?)",
                                     (ticket_hash,factory_identity["hardware_id"],"Factory fixture",1,"sht4x",Config().model_dump_json(),int(time.time())+600))
                        conn.commit()
                    def factory_proof():
                        data=client.post(challenge_path,json=factory_identity).json()
                        sig=factory_key.sign(data["message"].encode(),ec.ECDSA(hashes.SHA256())).hex()
                        return {**factory_identity,"challenge":data["challenge"],"signature":sig,"setup_ticket":ticket}
                    packet=factory_proof()
                    assert client.post(proof_path,json={**packet,"signature":"00"*32}).status_code==401
                    assert client.post(proof_path,json={**packet,"setup_ticket":"b7"*32}).status_code==403
                    with closing(sqlite3.connect(dbpath)) as conn:
                        assert conn.execute("SELECT consumed_fp FROM sensor_factory_tickets WHERE ticket_hash=?",(ticket_hash,)).fetchone()==(None,)
                        assert conn.execute("SELECT count(*) FROM sensor_identities WHERE fingerprint=?",(factory_fp,)).fetchone()==(0,)
                    data=client.post(proof_path,json=packet).json()
                    assert data["status"]=="approved" and data["fingerprint"]==factory_fp
                    factory_id=data["device_id"]
                    retry=client.post(proof_path,json=factory_proof()).json()
                    assert retry["device_id"]==factory_id and retry["token"]!=data["token"]
                    with closing(sqlite3.connect(dbpath)) as conn:
                        assert conn.execute("SELECT consumed_fp FROM sensor_factory_tickets WHERE ticket_hash=?",(ticket_hash,)).fetchone()==(factory_fp,)
                        assert conn.execute("SELECT hardware_id,room_id,sensor_type,token_hash FROM sensor_devices WHERE id=?",(factory_id,)).fetchone()==(factory_identity["hardware_id"],1,"sht4x",hashlib.sha256(retry["token"].encode()).hexdigest())
                        conn.execute("DELETE FROM sensor_factory_tickets WHERE ticket_hash=?",(ticket_hash,))
                        conn.execute("DELETE FROM sensor_identities WHERE fingerprint=?",(factory_fp,))
                        conn.execute("DELETE FROM sensor_events WHERE device_id=?",(factory_id,))
                        conn.execute("DELETE FROM sensor_devices WHERE id=?",(factory_id,))
                        conn.commit()
                print("Factory ticket rollback, consumption and token rotation passed")

                # Compare administrator claims and board checks, including
                # reauthorizing an existing linked board without changing rooms.
                headers={"Host":"testserver","Cookie":"tk_session="+admin}
                for endpoint in ("/api/sensors/claims","/api/sensors/usb/check/hw-l","/api/sensors/usb/check/0123456789ab","/api/sensors/usb/check/abcdefabcdef"):
                    for h in (headers,{},{"Cookie":"tk_session="+viewer}):
                        actual,expected=rust.get(endpoint,headers=h),python.get(endpoint,headers=h)
                        assert (actual.status_code,actual.json())==(expected.status_code,expected.json()),endpoint
                for action,ident,payload in [
                    ("approve","unknown",{"name":"Test","room_id":1}),
                    ("approve","synthetic-fp",{"name":"Test","room_id":2}),
                    ("reject","unknown",None),
                    ("reject","synthetic-fp",None),
                    ("approve","synthetic-fp",{"name":"Recovered","room_id":1}),
                    ("reject","synthetic-fp",None),
                ]:
                    endpoint=f"/api/sensors/claims/{ident}/{action}"
                    actual,expected=rust.post(endpoint,headers=headers,json=payload),python.post(endpoint,headers=headers,json=payload)
                    assert (actual.status_code,actual.json())==(expected.status_code,expected.json()),(action,ident,actual.json(),expected.json())
                print("Sensor claims, reauthorization and board checks parity passed")

                # Factory preparation must issue independent random tickets,
                # store only digests, reset config version, and replace old grants.
                prepare="/api/sensors/usb/prepare"
                setup=dict(hardware_id="123456abcdef",name=" Factory USB ",room_id=1,sensor_type="sht4x",config={"version":9,"measure_s":60})
                for payload in ({**setup,"name":" "},{**setup,"room_id":999},{**setup,"hardware_id":"bad"},{**setup,"config":{"measure_s":0}}):
                    a,e=rust.post(prepare,headers=headers,json=payload),python.post(prepare,headers=headers,json=payload)
                    assert (a.status_code,a.json())==(e.status_code,e.json()),(a.json(),e.json())
                for client,dbpath in ((rust,destination),(python,source)):
                    previous=None
                    for _ in range(2):
                        response=client.post(prepare,headers=headers,json=setup)
                        assert response.status_code==200,response.text
                        assert response.headers["cache-control"]=="no-store"
                        data=response.json()
                        ticket=data["ticket"]
                        assert len(ticket)==64 and data["expires_in"]==86400 and ticket!=previous
                        with closing(sqlite3.connect(dbpath)) as conn:
                            rows=conn.execute("SELECT ticket_hash,name,room_id,sensor_type,config,expires FROM sensor_factory_tickets WHERE hardware_id=?",(setup["hardware_id"],)).fetchall()
                            assert len(rows)==1
                            row=rows[0]
                            assert row[:4]==(hashlib.sha256(ticket.encode()).hexdigest(),"Factory USB",1,"sht4x")
                            assert json.loads(row[4])==Config(measure_s=60).model_dump()
                            assert abs(row[5]-int(time.time())-86400)<=5
                        previous=ticket
                    with closing(sqlite3.connect(dbpath)) as conn:
                        conn.execute("DELETE FROM sensor_factory_tickets WHERE hardware_id=?",(setup["hardware_id"],))
                        conn.commit()
                print("USB factory preparation and ticket rotation parity passed")

                defaults="/api/sensors/defaults"
                options="/api/sensors/usb/options"
                for endpoint in (defaults,options):
                    for h in ({},{"Cookie":"tk_session="+viewer},headers):
                        a,e=rust.get(endpoint,headers=h),python.get(endpoint,headers=h)
                        assert (a.status_code,a.json())==(e.status_code,e.json()),endpoint
                        if a.status_code==200:
                            assert a.headers["cache-control"]==e.headers["cache-control"]=="no-store"
                for payload in (
                    {"ssid":"я"*17},{"dns_primary":"127.0.0.1"},{"dns_secondary":"224.0.0.1"},
                    {"password":"test-password"},{"ssid":"lab","password":"short"},
                    {"config":{"measure_s":0}},{"sensor_type":"unknown"},
                    {"ssid":"lab","password":"test-password","dns_primary":" 192.168.0.1 ","config":{"version":9,"measure_s":60}},
                    {"ssid":"lab"},{"ssid":"new-network"},{"ssid":"new-network","password":"another-password"},
                    {"ssid":"new-network","password":""},
                ):
                    a,e=rust.put(defaults,headers=headers,json=payload),python.put(defaults,headers=headers,json=payload)
                    assert (a.status_code,a.json())==(e.status_code,e.json()),(a.status_code,e.status_code)
                    if a.status_code==200:
                        assert "password" not in a.json()
                        assert a.headers["cache-control"]==e.headers["cache-control"]=="no-store"
                        assert a.json()["config"]["version"]==1
                        a,e=rust.get(options,headers=headers),python.get(options,headers=headers)
                        assert a.json()==e.json()
                with closing(sqlite3.connect(source)) as py,closing(sqlite3.connect(destination)) as rs:
                    query="SELECT value FROM settings WHERE key='sensor_setup_defaults'"
                    assert json.loads(py.execute(query).fetchone()[0])==json.loads(rs.execute(query).fetchone()[0])
                print("Factory setup defaults, Wi-Fi password and DNS parity passed")

                # Signed USB archive adoption preserves the old journal and
                # defers sensor-type changes until the board proves the new type.
                archive_id="tk-1234567890abcdef"
                archive_hw="fedcba987654"
                private=ec.generate_private_key(ec.SECP256R1())
                pub=private.public_key().public_bytes(serialization.Encoding.X962,serialization.PublicFormat.UncompressedPoint)
                fp=hashlib.sha256(pub).hexdigest()
                ident=dict(public_key=pub.hex(),hardware_id=archive_hw,sensor_type="sht3x",firmware="1.0.0")
                onboard="/api/sensors/onboard"
                results=[]
                for client,dbpath in ((rust,destination),(python,source)):
                    with closing(sqlite3.connect(dbpath)) as conn:
                        conn.execute("INSERT INTO sensor_devices(id,name,room_id,hardware_id,enrollment_until,config,created_at,ack_seq,config_version) VALUES(?,?,?,?,0,?,?,5,3)",
                                     (archive_id,"Archive",1,archive_hw,Config(version=2).model_dump_json(),"2026-01-01T00:00:00+00:00"))
                        conn.execute("INSERT INTO sensor_records(device_id,seq,room_id,received_at,boot_id,uptime_s,time_quality,temperature,battery_mv,interval_s,error,fingerprint) VALUES(?,4,1,1700000000,'0000000000000000',1,'unknown',20,4000,1800,'','archive-fixture')",(archive_id,))
                        conn.commit()
                    reply=client.post(challenge_path,json=ident)
                    assert reply.status_code==200,reply.status_code
                    nonce=reply.json()
                    payload={**ident,"challenge":nonce["challenge"],"signature":private.sign(nonce["message"].encode(),ec.ECDSA(hashes.SHA256())).hex(),
                             "name":"Recovered archive","room_id":1,"config":{"measure_s":60},"archive_device":archive_id}
                    assert client.post(onboard,json=payload).status_code==401
                    wrong=client.post(onboard,headers=headers,json={**payload,"archive_device":"tk-0000000000000000"})
                    assert wrong.status_code==409,wrong.text
                    assert client.post(onboard,headers=headers,json={**payload,"signature":"00"*32}).status_code==401
                    with closing(sqlite3.connect(dbpath)) as conn:
                        assert conn.execute("SELECT count(*) FROM sensor_identities WHERE fingerprint=?",(fp,)).fetchone()==(0,)
                        assert conn.execute("SELECT count(*) FROM sensor_auth_challenges WHERE nonce=?",(nonce["challenge"],)).fetchone()==(1,)
                    response=client.post(onboard,headers=headers,json=payload)
                    assert response.status_code==200,response.text
                    result=response.json()
                    assert result["device_id"]==archive_id and result["config"]["version"]==4 and result["pending_sensor_type"]=="sht3x"
                    results.append(result)
                    assert client.post(onboard,headers=headers,json=payload).status_code==401
                    with closing(sqlite3.connect(dbpath)) as conn:
                        assert conn.execute("SELECT ack_seq,sensor_type,pending_sensor_type FROM sensor_devices WHERE id=?",(archive_id,)).fetchone()==(5,"sht4x","sht3x")
                        assert conn.execute("SELECT temperature FROM sensor_records WHERE device_id=? AND seq=4",(archive_id,)).fetchone()==(20.0,)
                        assert conn.execute("SELECT version FROM sensor_config_history WHERE device_id=?",(archive_id,)).fetchone()==(2,)
                        assert conn.execute("SELECT device_id,state FROM sensor_identities WHERE fingerprint=?",(fp,)).fetchone()==(archive_id,"approved")
                        conn.execute("DELETE FROM sensor_identities WHERE fingerprint=?",(fp,))
                        conn.execute("DELETE FROM sensor_records WHERE device_id=?",(archive_id,))
                        conn.execute("DELETE FROM sensor_config_history WHERE device_id=?",(archive_id,))
                        conn.execute("DELETE FROM sensor_events WHERE device_id=?",(archive_id,))
                        conn.execute("DELETE FROM sensor_devices WHERE id=?",(archive_id,))
                        conn.commit()
                assert results[0]==results[1]
                print("Signed USB archive adoption and replay protection parity passed")









                # Integration keys are synthetic and written only to test databases.
                from termokontur import settings
                key = "synthetic-ingest-key-" + "x" * 32
                payload = {"room_id":1,"value":22,"device":"Датчик","event_id":"evt-1"}
                for path in (source,destination):
                    with closing(sqlite3.connect(path)) as conn:
                        conn.execute("DELETE FROM settings WHERE key='ingest_key'")
                        conn.commit()
                actual = rust.post("/api/ingest",json=payload)
                expected = python.post("/api/ingest",json=payload)
                assert (actual.status_code,actual.json()) == (expected.status_code,expected.json())
                assert actual.status_code == 503
                settings.set_secret("ingest_key",key)
                with closing(sqlite3.connect(destination)) as conn:
                    conn.execute("INSERT INTO settings(key,value) VALUES('ingest_key',?)",(key,))
                    conn.commit()
                for supplied, data in [
                    (None,payload), ("wrong",payload), (key,payload),
                    (key,{**payload,"value":23}),
                    (key,{**payload,"device":"Другой датчик"}),
                    (key,{**payload,"event_id":None}),
                    (key,{**payload,"room_id":2}),
                    (key,{**payload,"room_id":999}),
                    (key,{**payload,"device":"x"*129}),
                    (key,{**payload,"event_id":"x"*129}),
                ]:
                    headers = {} if supplied is None else {"X-API-Key":supplied}
                    actual = rust.post("/api/ingest",headers=headers,json=data)
                    expected = python.post("/api/ingest",headers=headers,json=data)
                    a,e = actual.json(),expected.json()
                    if expected.status_code == 200:
                        from datetime import datetime
                        for obj in (a,e):
                            assert datetime.fromisoformat(obj["reading"].pop("observed_at")).utcoffset().total_seconds() == 0
                    assert (actual.status_code,a) == (expected.status_code,e), (data,actual.status_code,a,expected.status_code,e)
                print("Protected HA ingest and external ID parity passed")
                import firmware_parity
                firmware_parity.compare(python,rust,admin,viewer,revoked,source,destination)
                import wave143_parity
                wave143_parity.compare(python, rust, admin, viewer, revoked, source, destination)
                import wave144_parity
                wave144_parity.compare(python, rust, admin, viewer, revoked, source, destination)
                import wave145_parity
                wave145_parity.compare(python, rust, admin, viewer, revoked, source, destination)
                import auth_settings_parity
                auth_settings_parity.compare(python, rust, admin, viewer, revoked, source, destination)
        finally:
            server.terminate()
            server.wait(timeout=10)
    assert hashlib.sha256(backup.read_bytes()).digest() == before
    with closing(sqlite3.connect(source)) as py, closing(sqlite3.connect(destination)) as rs:
        for query in (
            "SELECT id,room_id,value,source,reporter,external_id FROM readings ORDER BY id",
            "SELECT id,building,floor,name,kind,min_temp,max_temp,active FROM rooms ORDER BY id",
            "SELECT room_id,active FROM room_activity ORDER BY id",
            "SELECT method,route,target,status FROM admin_audit ORDER BY id",
        ):
            assert rs.execute(query).fetchall() == py.execute(query).fetchall(), query
        for query in ("SELECT id,name,room_id,enabled FROM sensor_devices ORDER BY id","SELECT device_id,room_id FROM sensor_room_history ORDER BY device_id,starts_at","SELECT device_id,command_id FROM sensor_boot_debug ORDER BY device_id","SELECT device_id,kind,detail FROM sensor_events ORDER BY id"):
            assert rs.execute(query).fetchall() == py.execute(query).fetchall(), query
        import json
        for query in ("SELECT id,config FROM sensor_devices ORDER BY id","SELECT device_id,version,config FROM sensor_config_history ORDER BY device_id,version"):
            def normalized(conn):
                return [(*row[:-1],json.loads(row[-1])) for row in conn.execute(query)]
            assert normalized(rs)==normalized(py),query
        assert rs.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        assert not rs.execute("PRAGMA foreign_key_check").fetchall()
    print("Protected HTTP manual reading write parity passed")


if __name__ == "__main__":
    main()
