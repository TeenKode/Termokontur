"""Pairing is atomic under concurrent requests; updater regression checks."""
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import threading
from termokontur import db, settings


def test_code_is_consumed_by_at_most_one_user(client):
    room=db.create_room("Корпус","2","201","Кабинет",18,24)
    code=db.issue_code(room["id"])
    barrier=threading.Barrier(2)
    def try_bind(user):
        barrier.wait(timeout=5)
        return db.bind_code(user,code)
    with ThreadPoolExecutor(max_workers=2) as executor:
        first=executor.submit(try_bind,"user-a")
        second=executor.submit(try_bind,"user-b")
        outcomes=[first.result(),second.result()]
    assert sum(result is not None for result in outcomes)==1
    with db.connect() as conn:
        assert conn.execute("SELECT COUNT(*) FROM max_bindings").fetchone()[0]==1


def test_updater_is_not_broken_by_literal_escaped_newline():
    path=Path(__file__).resolve().parents[1]/"scripts"/"termokontur-apply-update"
    contents=path.read_text(encoding="utf-8")
    assert "\\nchmod" not in contents
    assert 'REVISION=$(runuser -u termokontur -- git -C "$STAGE" rev-parse HEAD)' in contents
    assert "systemctl daemon-reload" in contents
    assert "pre-update-" in contents
    for phase in ("preparing", "downloading", "dependencies", "backup",
                  "switching", "verifying", "finishing", "success", "failed"):
        assert phase in contents
    assert 'check_writable_dir "$UNITS_DIR"' in contents
    assert 'check_writable_dir "/usr/local/sbin"' in contents
    assert contents.index('check_writable_dir "$UNITS_DIR"') < contents.rindex('systemctl stop termokontur.service')
    assert 'if ! install -o root -g root -m 0644 "$OLD_UNITS/$unit"' in contents
    assert 'install -o root -g root -m 0755 "$APP/scripts/termokontur-apply-update"' in contents
    unit=Path(__file__).resolve().parents[1]/"deploy"/"systemd"/"termokontur-update.service"
    unit_content = unit.read_text(encoding="utf-8")
    assert "ProtectSystem=full" in unit_content
    assert "ReadWritePaths=/opt /var/lib/termokontur /etc/systemd/system /usr/local/sbin" in unit_content


def test_updater_ui_contains_accessible_state_and_version_fields():
    static = Path(__file__).resolve().parents[1] / "termokontur" / "static"
    html = (static / "index.html").read_text(encoding="utf-8")
    js = (static / "updates.js").read_text(encoding="utf-8")
    for element_id in (
        "update-current-version", "update-current-build",
        "update-latest-version", "update-latest-build",
        "update-status-text", "update-progress", "update-step-label",
        "update-step-count", "update-progress-fill", "update-state",
        "check-update", "install-update", "reload-after-update",
    ):
        assert f'id="{element_id}"' in html
        assert f'"{element_id}"' in js
    assert 'aria-live="polite"' in html
    assert 'role="progressbar"' in html
    assert 'setInterval(()=>{' in js
    assert 'updateAvailable=false' in js


def test_settings_workspace_has_unique_ids_and_working_category_targets():
    """Prevent empty panels and missing controls after reorganizing settings."""
    from html.parser import HTMLParser
    import re

    class Scan(HTMLParser):
        def __init__(self):
            super().__init__()
            self.ids = []
            self.targets = []
            self.views = []
        def handle_starttag(self, tag, attrs):
            attrs = dict(attrs)
            if "id" in attrs:
                self.ids.append(attrs["id"])
            if "data-settings-target" in attrs:
                self.targets.append(attrs["data-settings-target"])
            if "data-settings-view" in attrs:
                self.views.append(attrs["data-settings-view"])

    static = Path(__file__).resolve().parents[1] / "termokontur" / "static"
    html = (static / "index.html").read_text(encoding="utf-8")
    js = (static / "app.js").read_text(encoding="utf-8")
    page = Scan()
    page.feed(html)
    assert len(page.ids) == len(set(page.ids))
    assert set(page.targets) == set(page.views) == {
        "summary", "general", "notifications", "appearance", "max",
        "sensors", "backups", "security", "tls", "updates", "calendar", "access"
    }
    assert len(page.views) == len(set(page.views))
    scripts = js + "\n" + "\n".join((static / name).read_text(encoding="utf-8") for name in ("reports.js", "notifications.js", "updates.js", "settings.js", "max-admin.js"))
    assert not (set(re.findall(r'\$\("([a-zA-Z0-9-]+)"\)', scripts)) - set(page.ids))
    for form in (
        "general-settings-form", "reminders-settings-form",
        "alerts-settings-form", "maintenance-form",
        "max-settings-form", "password-settings-form", "tls-form"
    ):
        assert form in page.ids
    assert "saveSettingsPatch" in scripts
    assert "settingsDirty" in scripts
    assert "data-dirty" in scripts
    assert "renderSettingsSummary" in scripts
    assert "updateAvailable=false" in scripts
    assert "X-Api-Key" in html


def test_max_polling_services_use_debian_ca_bundle(admin):
    """The Python httpx default bundle must not mask locally trusted MAX CAs."""
    root = Path(__file__).resolve().parents[1]
    for name in ("termokontur.service", "termokontur-max.service"):
        content = (root / "deploy" / "systemd" / name).read_text(encoding="utf-8")
        assert "Environment=SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt" in content
        assert "verify=False" not in content
    html = (root / "termokontur" / "static" / "index.html").read_text(encoding="utf-8")
    js = (root / "termokontur" / "static" / "max-admin.js").read_text(encoding="utf-8")
    assert 'id="switch-polling"' in html
    assert 'id="max-webhook-form"' not in html
    assert 'id="activate-webhook"' not in html
    settings.set_secret("max_token", None)
    db.set_state("max_poll_last_error", "test connection error")
    assert admin.get("/api/max/diagnostics").json()["poll_last_error"] == "test connection error"
    assert "tls_certificate" in js


def test_release_pointer_advances_only_after_firmware_publication():
    from termokontur import updates
    root = Path(__file__).resolve().parents[1]
    workflow = (root / ".github/workflows/sensors.yml").read_text()
    assert updates.GITHUB_HEAD.endswith("/commits/stable")
    assert workflow.index("Wait for server Test workflow on the exact release commit") < workflow.index("Publish versioned firmware bundle") < workflow.index("Publish panel only after firmware is available")
    assert 'head_sha=$GITHUB_SHA&event=push' in workflow
    assert 'test "$conclusion" = success' in workflow
    assert 'gh release download "firmware-v$VERSION"' in workflow
    assert 'cmp "$download_dir/termokontur-firmware.zip" termokontur-firmware.zip' in workflow
    assert "needs: [firmware, server-binary, browser, bundle-browser, rust-validation]" in workflow
    assert "uses: ./.github/workflows/rust-prototype.yml" in workflow
    rust = (root / ".github/workflows/rust-prototype.yml").read_text()
    assert "  workflow_call:" in rust and "cargo test --locked" in rust
    stable_push = workflow.index('git push origin "$GITHUB_SHA:refs/heads/stable"')
    assert workflow.index("Publish the same archive over Git") < stable_push
    assert workflow.index('cmp "$download_dir/termokontur-firmware.zip" termokontur-firmware.zip') < stable_push
    assert workflow.index('cmp "$download_dir/termokontur-server-linux-amd64" termokontur-server-linux-amd64') < stable_push
    assert workflow.index("sha256sum -c termokontur-server-linux-amd64.sha256") < stable_push
    assert workflow.index("cmp /tmp/published-firmware.zip termokontur-firmware.zip") < stable_push
    updater = (root / "scripts/termokontur-apply-update").read_text()
    assert "--branch stable" in updater
    assert (updater.index('--fetch-firmware "$REVISION"')
            < updater.rindex("systemctl stop termokontur.service"))


def test_bridge_launcher_and_prebuilt_rust_updater():
    import os
    import stat

    root = Path(__file__).resolve().parents[1]
    launcher = root / "scripts/termokontur-run-service"
    assert launcher.is_file()
    mode = os.stat(launcher).st_mode
    assert mode & stat.S_IXUSR and mode & stat.S_IXGRP and mode & stat.S_IXOTH
    launcher_text = launcher.read_text(encoding="utf-8")
    assert "$app/bin/termokontur-server" in launcher_text
    assert "$app/.venv/bin/python" in launcher_text
    assert "termokontur.server" in launcher_text
    assert "termokontur.bot" in launcher_text

    web_unit = (root / "deploy/systemd/termokontur.service").read_text(encoding="utf-8")
    max_unit = (root / "deploy/systemd/termokontur-max.service").read_text(encoding="utf-8")
    assert "ExecStart=/opt/termokontur/scripts/termokontur-run-service web" in web_unit
    assert "ExecStart=/opt/termokontur/scripts/termokontur-run-service bot" in max_unit

    updater = (root / "scripts/termokontur-apply-update").read_text(encoding="utf-8")
    assert "termokontur-server-linux-" in updater
    assert "sha256sum -c" in updater
    assert "--version" in updater
