"""Writable parity checks for MAX room assignment and queued notifications."""

import sqlite3


def _assert_response(actual, expected, label):
    assert actual.status_code == expected.status_code, label
    assert actual.headers.get("cache-control") == expected.headers.get("cache-control"), label
    assert actual.json() == expected.json(), label


def _db_state(path):
    conn = sqlite3.connect(path)
    conn.row_factory = sqlite3.Row
    return conn


def compare(python, rust, admin, viewer, revoked, source, destination):
    """Compare writes without contacting MAX, restoring both copies afterward."""
    fake_token = "parity-only-token-" + "x" * 32
    source_db, destination_db = _db_state(source), _db_state(destination)
    dbs = (source_db, destination_db)
    snapshots = []
    request_id = "assignment-parity-notification"
    try:
        for conn in dbs:
            setting = conn.execute("SELECT value FROM settings WHERE key='max_token'").fetchone()
            bindings = conn.execute("SELECT room_id FROM max_bindings WHERE user_id=? ORDER BY room_id", ("10",)).fetchall()
            snapshots.append((setting, bindings))
            conn.execute("INSERT INTO settings(key,value) VALUES('max_token',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", (fake_token,))
            conn.commit()

        def headers(token):
            return {} if token is None else {"Cookie": "tk_session=" + token}

        assignment_path = "/api/max/users/10/rooms"
        for payload, status in [({"room_ids":[1,2]},422), ({"room_ids":[]},200)]:
            expected = python.put(assignment_path,headers=headers(admin),json=payload)
            actual = rust.put(assignment_path,headers=headers(admin),json=payload)
            _assert_response(actual,expected,"inactive rooms and removals")
            assert actual.status_code == status
        assignment_payload = {"room_ids": [1], "notify": True}
        for token in (None, viewer, revoked, "invalid", admin):
            expected = python.put(assignment_path, headers=headers(token), json=assignment_payload)
            actual = rust.put(assignment_path, headers=headers(token), json=assignment_payload)
            _assert_response(actual, expected, "MAX room assignment authentication")
        for conn in dbs:
            rooms = [row[0] for row in conn.execute("SELECT room_id FROM max_bindings WHERE user_id=? ORDER BY room_id", ("10",))]
            assert rooms == [1], "MAX room assignment was not durable"

            assert conn.execute("SELECT COUNT(*) FROM max_outbox WHERE event_id LIKE 'max-admin-assign:%'").fetchone()[0] == 1
        notification_payload = {"request_id": request_id, "text": "Parity-only queued notice", "user_ids": ["10"], "silent": False}
        for token in (None, viewer, revoked, "invalid", admin):
            expected = python.post("/api/notifications/send", headers=headers(token), json=notification_payload)
            actual = rust.post("/api/notifications/send", headers=headers(token), json=notification_payload)
            _assert_response(actual, expected, "notification queue authentication")
        for text,status in [(notification_payload["text"],200),("Conflict",422)]:
            data = dict(notification_payload, text=text)
            expected = python.post("/api/notifications/send",headers=headers(admin),json=data)
            actual = rust.post("/api/notifications/send",headers=headers(admin),json=data)
            _assert_response(actual,expected,"notification retry")
            assert actual.status_code == status
        for conn in dbs:
            batch = conn.execute("SELECT id,recipients,silent FROM notification_batches WHERE id=?", (request_id,)).fetchone()
            queued = conn.execute("SELECT o.user_id,u.notify FROM max_outbox o JOIN max_outbox_ui u ON u.event_id=o.event_id JOIN notification_recipients n ON n.event_id=o.event_id WHERE n.batch_id=?", (request_id,)).fetchall()
            assert batch and tuple(batch) == (request_id, 1, 0), "notification batch was not durable"
            assert len(queued) == 1 and queued[0][0] == "10" and queued[0][1] == 1, "notification was not queued"
    finally:
        for conn, (setting, bindings) in zip(dbs, snapshots):

            event_ids = [row[0] for row in conn.execute(
                "SELECT event_id FROM notification_recipients WHERE batch_id=?", (request_id,)
            )]
            conn.execute("DELETE FROM notification_recipients WHERE batch_id=?", (request_id,))
            event_ids.extend(row[0] for row in conn.execute("SELECT event_id FROM max_outbox WHERE event_id LIKE 'max-admin-assign:%'"))
            for event_id in event_ids:
                conn.execute("DELETE FROM max_outbox_ui WHERE event_id=?", (event_id,))
                conn.execute("DELETE FROM max_outbox WHERE event_id=?", (event_id,))
                conn.execute("DELETE FROM max_inbox WHERE event_id=?", (event_id,))
            conn.execute("DELETE FROM notification_batches WHERE id=?", (request_id,))
            conn.execute("DELETE FROM max_bindings WHERE user_id=?", ("10",))
            conn.executemany("INSERT INTO max_bindings(user_id,room_id) VALUES(?,?)", [("10", row[0]) for row in bindings])
            if setting is None:
                conn.execute("DELETE FROM settings WHERE key='max_token'")
            else:
                conn.execute("UPDATE settings SET value=? WHERE key='max_token'", (setting[0],))
            conn.commit()

        source_db.close()
        destination_db.close()
    print("MAX assignment and notification queue parity passed")
