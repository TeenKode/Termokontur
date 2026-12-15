"""Compare offline Rust reading history with Python using synthetic data."""
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile


def main():
    binary = Path(os.environ.get("TERMOKONTUR_RUST_BINARY") or ("target/release/termokontur-prototype" + (".exe" if os.name == "nt" else ""))).resolve()
    with tempfile.TemporaryDirectory(prefix='tk-readings-parity-') as temp:
        source, backup = Path(temp) / 'source.sqlite3', Path(temp) / 'backup.sqlite3'
        os.environ['TERMOKONTUR_DB'] = str(source)
        from termokontur import db
        db.initialize()
        with db.connect() as conn:
            conn.executemany('INSERT INTO rooms(id,building,name,created_at) VALUES(?,?,?,?)',
                             [(1, 'Школа', '101', '2026-01-01'), (2, 'Детсад', 'Зал', '2026-01-01')])
            conn.execute('INSERT INTO max_users VALUES(?,?,?,?,?)', ('10', 'Анна', 'Иванова', 'anna', '2026-01-01'))
            conn.executemany('INSERT INTO readings(id,room_id,value,source,reporter,observed_at,external_id) VALUES(?,?,?,?,?,?,?)', [
                (1, 1, 20.5, 'manual', '', '2026-02-01T01:00:00+00:00', None),
                (2, 1, 21, 'max', 'MAX:10', '2026-02-02T01:00:00+00:00', 'a'),
                (3, 2, 22, 'max', 'MAX:99', '2026-02-02T01:00:00+00:00', 'b'),
                (4, 1, 23, 'ha', 'датчик', '2026-02-03T01:00:00+00:00', 'c'),
            ])
            conn.executemany('INSERT INTO max_reading_corrections VALUES(?,?,?,?,?,?,?)', [
                ('event-b', '10', 2, 20, 21, '2026-02-02', '2026-02-03'),
                ('event-a', 'missing', 2, 19, 20, '2026-02-02', '2026-02-03'),
                ('event-c', '10', 3, 21, 22, '2026-02-02', '2026-02-04'),
            ])
            conn.commit()
            with closing(sqlite3.connect(backup)) as dest:
                conn.backup(dest)
        before = hashlib.sha256(backup.read_bytes()).digest()
        for room_id, limit in [(None, 200), (None, 2), (1, 200), (2, 1), (999, 10), (0, 200), (-1, 200), (None, 1000)]:
            options = ['--limit', str(limit)]
            if room_id is not None:
                options += ['--room-id', str(room_id)]
            result = subprocess.run([str(binary), '--list-readings', str(backup), *options],
                                    capture_output=True, text=True, check=True)
            actual = json.loads(result.stdout)
            expected = db.recent_readings(room_id=room_id, limit=limit)
            assert actual == expected, (room_id, limit, expected, actual)
        for reading_id in (1, 2, 3, 999, -1):
            result = subprocess.run([str(binary), '--reading-corrections', str(backup), str(reading_id)],
                                    capture_output=True, text=True, check=True)
            actual = json.loads(result.stdout)
            expected = db.reading_corrections(reading_id)
            assert actual == expected, (reading_id, expected, actual)
        assert subprocess.run([str(binary), '--reading-corrections', str(backup), 'bad'],
                              capture_output=True).returncode != 0
        assert before == hashlib.sha256(backup.read_bytes()).digest(), 'backup changed'
        for options in (['--limit', '0'], ['--limit', '1001'], ['--limit'],
                        ['--room-id', 'bad'], ['--limit', '1', '--limit', '2']):
            assert subprocess.run([str(binary), '--list-readings', str(backup), *options],
                                  capture_output=True).returncode != 0
        missing = Path(temp) / 'missing.sqlite3'
        assert subprocess.run([str(binary), '--list-readings', str(missing)], capture_output=True).returncode != 0
        assert not missing.exists()
        print('Offline readings and correction history parity passed')
        write_parity(binary, source, temp)


def write_parity(binary, source, temp):
    """Compare Rust writes on fresh copies with the existing Python writer."""
    from datetime import datetime
    from termokontur import db

    with db.connect() as conn:
        conn.execute("INSERT INTO rooms(id,building,name,active,created_at) VALUES(?,?,?,?,?)",
                     (3, "Школа", "103", 0, "2026-01-01"))
    current = Path(temp) / "write-base.sqlite3"
    with closing(sqlite3.connect(source)) as src, closing(sqlite3.connect(current)) as dst:
        src.backup(dst)

    def snapshot(path):
        with closing(sqlite3.connect(path)) as conn:
            return (conn.execute("PRAGMA user_version").fetchone(),
                    conn.execute("SELECT * FROM readings ORDER BY id").fetchall(),
                    conn.execute("SELECT * FROM rooms ORDER BY id").fetchall())

    def normalize(reading):
        result = dict(reading)
        stamp = result.pop("observed_at")
        assert datetime.fromisoformat(stamp).utcoffset().total_seconds() == 0
        return result

    cases = [
        (1, 23.25, "manual", "Администратор", None),
        (1, -40, "ha", "я" * 140, "fresh"),
        (1, 60, "ha", "changed", "fresh"),
        (2, 21, "ha", "conflict", "fresh"),
        (3, 20, "manual", "", None),
        (999, 20, "manual", "", None),
        (1, 60.01, "manual", "", None),
        (1, 20, "invalid", "", None),
        (2, 60, "max", "MAX:10", "new-max"),
    ]
    for i, (room_id, value, kind, reporter, external_id) in enumerate(cases):
        output = Path(temp) / f"write-{i}.sqlite3"
        old_hash = hashlib.sha256(current.read_bytes()).digest()
        old_snapshot = snapshot(current)
        payload = dict(room_id=room_id, value=value, source=kind, reporter=reporter,
                       external_id=external_id)
        raw = subprocess.run([str(binary), "--write-reading-copy", str(current), str(output)],
                             input=json.dumps(payload), text=True, capture_output=True, check=True)
        actual = json.loads(raw.stdout)
        assert hashlib.sha256(current.read_bytes()).digest() == old_hash
        try:
            expected, inserted = db.add_reading(**payload)
        except ValueError as exc:
            assert actual == {"error": str(exc)}, (payload, actual, str(exc))
            assert not output.exists()
            assert snapshot(current) == old_snapshot
        else:
            assert actual["inserted"] == inserted
            assert normalize(actual["reading"]) == normalize(expected), (payload, actual, expected)
            if not inserted:
                assert actual["reading"]["observed_at"] == old_snapshot[1][-1][5]
            with closing(sqlite3.connect(output)) as conn:
                assert conn.execute("PRAGMA integrity_check").fetchone() == ("ok",)
                assert not conn.execute("PRAGMA foreign_key_check").fetchall()
            with closing(sqlite3.connect(output)) as rust, db.connect() as python:
                query = "SELECT id,room_id,value,source,reporter,external_id FROM readings ORDER BY id"
                assert rust.execute(query).fetchall() == [tuple(r) for r in python.execute(query)]
            current = output

    before = hashlib.sha256(current.read_bytes()).digest()
    raw = subprocess.run([str(binary), "--write-reading-copy", str(current), str(current)],
                         input=json.dumps(dict(room_id=1,value=20,source="manual")),
                         text=True, capture_output=True)
    assert raw.returncode != 0
    assert hashlib.sha256(current.read_bytes()).digest() == before
    print("Transactional offline measurement write parity passed")


if __name__ == '__main__':
    main()
