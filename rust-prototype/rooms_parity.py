"""Compare the offline Rust catalog to Python using a synthetic SQLite backup."""
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile


def rust(binary, path, *options):
    return subprocess.run([str(binary), '--list-rooms', str(path), *options],
                          capture_output=True, text=True, check=True)


def main():
    binary = Path(os.environ.get("TERMOKONTUR_RUST_BINARY") or ("target/release/termokontur-prototype" + (".exe" if os.name == "nt" else ""))).resolve()
    with tempfile.TemporaryDirectory(prefix='tk-rooms-parity-') as temp:
        source = Path(temp) / 'source.sqlite3'
        backup = Path(temp) / 'backup.sqlite3'
        os.environ['TERMOKONTUR_DB'] = str(source)
        from termokontur import db
        db.initialize()
        with db.connect() as conn:
            with closing(sqlite3.connect(backup)) as dest:
                conn.backup(dest)
        assert json.loads(rust(binary, backup).stdout) == db.room_list() == []
        backup.unlink()
        with db.connect() as conn:
            conn.executemany(
                'INSERT INTO rooms(id, building, floor, name, kind, min_temp, max_temp, active, created_at) '
                'VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)',
                [(1, 'Школа', '2', '203', 'Кабинет', 18.5, 24, 1, '2026-01-01'),
                 (2, 'Школа', '1', '101', 'Кабинет', 18, 25, 0, '2026-01-02'),
                 (3, 'Детсад', '', 'Зал', 'Зал', 19, 23, 1, '2026-01-03')])
            conn.executemany('INSERT INTO max_users VALUES (?, ?, ?, ?, ?)',
                             [('10', 'Анна', 'Иванова', 'anna', '2026-01-01'),
                              ('20', '', '', 'anon', '2026-01-01')])
            conn.executemany('INSERT INTO max_bindings VALUES (?, ?)',
                             [('20', 1), ('10', 1), ('missing', 1), ('10', 2), ('10', 3)])
            conn.commit()
            with closing(sqlite3.connect(backup)) as dest:
                conn.backup(dest)
        before = hashlib.sha256(backup.read_bytes()).digest()
        for include in (False, True):
            expected = db.room_list(active_only=not include)
            actual = json.loads(rust(binary, backup, *(['--include-inactive'] if include else [])).stdout)
            assert actual == expected, (include, expected, actual)
        for user in ('10', '20', 'missing', 'unknown', '', "' OR 1=1 --"):
            result = subprocess.run([str(binary), '--bound-rooms', str(backup), user],
                                    capture_output=True, text=True, check=True)
            assert json.loads(result.stdout) == db.bound_rooms(user), user
        assert before == hashlib.sha256(backup.read_bytes()).digest(), 'backup changed'
        missing = Path(temp) / 'missing.sqlite3'
        failed = subprocess.run([str(binary), '--list-rooms', str(missing)], capture_output=True)
        assert failed.returncode != 0 and not missing.exists()
        failed = subprocess.run([str(binary), '--bound-rooms', str(missing), '10'], capture_output=True)
        assert failed.returncode != 0 and not missing.exists()
        print('Offline catalog and MAX bindings parity passed')
        room_write_parity(binary, source, backup, temp)


def room_write_parity(binary, source, backup, temp):
    from termokontur import db
    current = backup

    def normalize(room):
        return {k:v for k,v in room.items() if k != "created_at"}

    def call(flag, payload, expected, index):
        nonlocal current
        before = hashlib.sha256(current.read_bytes()).digest()
        dest = Path(temp) / f"room-write-{index}.sqlite3"
        result = subprocess.run([str(binary), flag, str(current), str(dest)],
                                input=json.dumps(payload), text=True, capture_output=True, check=True)
        actual = json.loads(result.stdout)
        assert normalize(actual) == normalize(expected), (payload, actual, expected)
        assert hashlib.sha256(current.read_bytes()).digest() == before
        if "error" in expected:
            assert not dest.exists()
            return
        with closing(sqlite3.connect(dest)) as rust, db.connect() as python:
            assert rust.execute("PRAGMA integrity_check").fetchone() == ("ok",)
            assert not rust.execute("PRAGMA foreign_key_check").fetchall()
            for query in (
                "SELECT id,building,floor,name,kind,min_temp,max_temp,active FROM rooms ORDER BY id",
                "SELECT room_id,active FROM room_activity ORDER BY id",
            ):
                assert rust.execute(query).fetchall() == [tuple(r) for r in python.execute(query)]
        current = dest

    create = "--create-room-copy"
    patch = "--patch-room-copy"
    payload = {"building":" Школа ", "name":" 301 ", "floor":" 3 "}
    created = db.create_room("Школа", "3", "301", "Кабинет", 18, 24)
    call(create, payload, created, 0)
    call(create, payload, {"error":"Кабинет с таким названием уже есть в этом корпусе"}, 1)
    changes = {"active":False, "name":"302", "min_temp":17.5}
    call(patch, {"room_id":created["id"],"patch":changes}, db.update_room(created["id"],changes), 2)
    call(patch, {"room_id":created["id"],"patch":{"active":False}}, db.update_room(created["id"],{"active":False}), 3)
    # A uniqueness violation after writing room_activity must roll back both.
    call(patch, {"room_id":created["id"],"patch":{"active":True,"name":"203"}},
         {"error":"Кабинет с таким названием уже существует"}, 4)
    call(patch, {"room_id":created["id"],"patch":{"active":True}}, db.update_room(created["id"],{"active":True}), 5)
    call(patch, {"room_id":999,"patch":{"active":False}}, {"error":"Кабинет не найден"}, 6)
    call(patch, {"room_id":created["id"],"patch":{"min_temp":30}}, {"error":"Неверный диапазон температуры"}, 7)
    with closing(sqlite3.connect(current)) as conn:
        assert conn.execute("SELECT COUNT(*) FROM room_activity WHERE room_id=?", (created["id"],)).fetchone() == (2,)
    print("Transactional room create and patch parity passed")
    # Bulk inserts preserve ordering, report duplicates already present, and reject
    # duplicates in the request before writing anything.
    payload = {"building":" Школа ", "floor":" 4 ", "names":["203", " 401 ", "402"]}
    expected = db.create_rooms_bulk(" Школа "," 4 ","Кабинет",18,24,payload["names"])
    call("--bulk-rooms-copy", payload, expected, 8)
    duplicate = {"building":"Школа","names":["501"," 501 "]}
    call("--bulk-rooms-copy", duplicate, {"error":"Повторяющиеся помещения в списке"}, 9)
    call("--bulk-rooms-copy", {"building":"Школа","names":[""]},
         {"error":"Проверьте названия помещений"}, 10)
    # A patch to one field must not strip an unrelated legacy name.
    with db.connect() as conn:
        conn.execute("UPDATE rooms SET name=' Legacy ' WHERE id=1")
    with closing(sqlite3.connect(current)) as conn:
        conn.execute("UPDATE rooms SET name=' Legacy ' WHERE id=1")
        conn.commit()
    call(patch, {"room_id":1,"patch":{"floor":"5"}}, db.update_room(1,{"floor":"5"}), 11)
    print("Bulk room and legacy field parity passed")



if __name__ == '__main__':
    main()
