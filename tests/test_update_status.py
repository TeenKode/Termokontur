"""Regression checks for native in-panel upgrade progress reporting."""
import json
import os
import time
from datetime import datetime, timedelta, timezone

import httpx
import pytest

from termokontur import db, updates


def enable_updater(monkeypatch, tmp_path):
    unit = tmp_path / "termokontur-update.path"
    unit.write_text("[Path]\nPathExists=/var/lib/termokontur/update-request\n")
    monkeypatch.setattr(updates, "SYSTEMD_PATH", unit)
    (db.db_path().parent / "installed-revision").write_text("a" * 40 + "\n")
    return db.db_path().parent


def test_history_and_duration_survive_api_reload(admin, monkeypatch, tmp_path):
    data = enable_updater(monkeypatch, tmp_path)
    started = datetime.now(timezone.utc) - timedelta(seconds=93)
    history = [
        {"phase": "preparing", "message": "Проверка прав", "at": started.isoformat()},
        {"phase": "downloading", "message": "Скачивание GitHub", "at": started.isoformat()},
        {"phase": "dependencies", "message": "Установка зависимостей", "at": started.isoformat()},
        {"phase": "firmware", "message": "Загрузка прошивки", "at": started.isoformat()},
    ]
    event = data / "update-status.json"
    event.write_text(json.dumps({
        "state": "installing", "phase": "firmware",
        "message": "Загрузка прошивки", "started_at": started.isoformat(),
        "target_revision": "b" * 40, "history": history,
    }), encoding="utf-8")
    result = admin.get("/api/update/status").json()
    assert result["state"] == "installing"
    assert result["phase"] == "firmware"
    assert result["target_revision"] == "b" * 40
    assert result["started_at"] == started.isoformat()
    assert 90 <= result["duration_seconds"] <= 120
    assert [entry["phase"] for entry in result["history"]] == [
        "preparing", "downloading", "dependencies", "firmware",
    ]
    assert result["history"][-1]["message"] == "Загрузка прошивки"

    event.write_text(json.dumps({
        "state": "success", "phase": "success", "message": "Готово",
        "started_at": started.isoformat(), "history": history,
    }), encoding="utf-8")
    result = admin.get("/api/update/status").json()
    assert result["state"] == "success"
    assert 90 <= result["duration_seconds"] <= 120


def test_stale_queue_is_reported_as_failure_not_endless_spinner(admin, monkeypatch, tmp_path):
    data = enable_updater(monkeypatch, tmp_path)
    marker = data / "update-request"
    marker.write_text("main\n")
    stale = time.time() - updates.QUEUED_STALLED_SECONDS - 10
    os.utime(marker, (stale, stale))
    result = admin.get("/api/update/status").json()
    assert result["state"] == "failed"
    assert result["phase"] == "failed"
    assert "termokontur-update.path" in result["message"]
    # Never override/remove a pending request from an unprivileged API call.
    assert marker.exists()
    assert admin.post("/api/update/request", json={}).status_code == 409


def test_untrusted_history_is_filtered(admin, monkeypatch, tmp_path):
    data = enable_updater(monkeypatch, tmp_path)
    event = data / "update-status.json"
    event.write_text(json.dumps({
        "state": "failed", "phase": "failed", "message": "Сбой",
        "target_revision": "../../root",
        "history": [None, {"phase": "other", "message": "unknown"},
                    {"phase": "failed", "message": "Test", "at": "now"}],
    }), encoding="utf-8")
    result = admin.get("/api/update/status").json()
    assert result["history"] == [{"phase": "failed", "message": "Test", "at": "now"}]
    assert result["target_revision"] is None


@pytest.mark.parametrize(("stable_version", "available"), [
    ("1.3.22", False), ("1.4.1-rc.10", False), ("1.4.10", True), (None, None),
])
def test_availability_requires_a_version_at_least_as_new_as_installed(
    admin, monkeypatch, tmp_path, stable_version, available,
):
    enable_updater(monkeypatch, tmp_path)
    monkeypatch.setattr(updates, "__version__", "1.4.1")

    def get(url, **kwargs):
        request = httpx.Request("GET", url)
        if url == updates.GITHUB_HEAD:
            return httpx.Response(200, request=request, json={"sha": "b" * 40})
        text = f'__version__ = "{stable_version}"\n' if stable_version else "Unknown version"
        return httpx.Response(200, request=request, text=text)

    monkeypatch.setattr(updates.httpx, "get", get)
    result = admin.get("/api/update/check").json()
    assert result["available"] is available
    assert result["latest_version"] == stable_version
    if available is False:
        assert "новее стабильной" in result["message"]


def test_immediately_consumed_update_request_is_still_queued(admin, monkeypatch, tmp_path):
    marker = enable_updater(monkeypatch, tmp_path) / "update-request"
    real_open = os.open
    consumed = []

    def consume(path, flags, *args, **kwargs):
        fd = real_open(path, flags, *args, **kwargs)
        if path == marker and flags & os.O_CREAT:
            consumed.append(os.fstat(fd).st_mode & 0o777)
            marker.unlink()
        return fd

    monkeypatch.setattr(os, "open", consume)
    result = admin.post("/api/update/request", json={})
    assert result.status_code == 200
    assert result.json()["state"] == "queued"
    assert consumed == [0o600]
    assert not marker.exists()
