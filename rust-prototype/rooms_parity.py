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
    binary = Path('target/release/termokontur-prototype').resolve()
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


if __name__ == '__main__':
    main()
