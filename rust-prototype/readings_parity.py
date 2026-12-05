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
    binary = Path('target/release/termokontur-prototype').resolve()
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


if __name__ == '__main__':
    main()
