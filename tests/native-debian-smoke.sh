#!/usr/bin/env bash
# Debian 13 userland smoke: exercise native installer and updater using only
# disposable root filesystem and a mock systemctl (CI has no systemd PID 1).
set -Eeuo pipefail
trap 'status=$?; echo "Debian smoke failed at line $LINENO (status=$status)" >&2; if [[ -f /tmp/tk-web.log ]]; then tail -n 100 /tmp/tk-web.log >&2; fi; if [[ -f /tmp/tk-release-http.log ]]; then tail -n 40 /tmp/tk-release-http.log >&2; fi; if [[ -f /var/lib/termokontur/update-status.json ]]; then cat /var/lib/termokontur/update-status.json >&2; fi; exit "$status"' ERR
http_fixture_pid=""
cleanup_smoke() {
  if [[ -n "$http_fixture_pid" ]]; then
    kill "$http_fixture_pid" >/dev/null 2>&1 || true
    wait "$http_fixture_pid" >/dev/null 2>&1 || true
  fi
}
trap cleanup_smoke EXIT
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq git ca-certificates curl python3 python3-venv python3-pip tzdata passwd util-linux >/dev/null
mkdir -p /usr/local/bin
cat >/usr/local/bin/systemctl <<'SH'
#!/usr/bin/env bash
set -Eeuo pipefail
start_web() {
  if [[ -f /run/termokontur-test.pid ]]; then
    start-stop-daemon --stop --oknodo --retry TERM/5/KILL/2 --pidfile /run/termokontur-test.pid >/dev/null 2>&1 || true
    rm -f /run/termokontur-test.pid
  fi
  set -a
  source /etc/termokontur/termokontur.env
  set +a
  export TERMOKONTUR_DB=/var/lib/termokontur/termokontur.sqlite3
  export TERMOKONTUR_STATIC_DIR=/opt/termokontur/termokontur/static
  if [[ -f /opt/termokontur/.break-upgrade ]]; then
    echo "intentional CI upgrade failure" >> /tmp/tk-web.log
    return 0
  fi
  if [[ -x /opt/termokontur/scripts/termokontur-run-service ]]; then
    start-stop-daemon --start --background --make-pidfile --output /tmp/tk-web.log \
      --pidfile /run/termokontur-test.pid --chuid termokontur \
      --chdir /opt/termokontur \
      --exec /opt/termokontur/scripts/termokontur-run-service -- web
  else
    start-stop-daemon --start --background --make-pidfile --output /tmp/tk-web.log \
      --pidfile /run/termokontur-test.pid --chuid termokontur \
      --chdir /opt/termokontur \
      --exec /opt/termokontur/.venv/bin/python -- \
      -m uvicorn termokontur.app:app --host 127.0.0.1 --port 8092
  fi
}
stop_web() {
  start-stop-daemon --stop --oknodo --retry TERM/5/KILL/2 --pidfile /run/termokontur-test.pid >/dev/null 2>&1 || true
  rm -f /run/termokontur-test.pid
}
verb="$1"
shift || true
case "$verb" in
  start)
    if [[ "${1:-}" == "termokontur.service" ]]; then start_web; fi ;;
  stop)
    if [[ "${1:-}" == "termokontur.service" ]]; then
      if [[ "${TEST_BREAK_UPGRADE:-0}" == "1" && -f /run/termokontur-test.pid && ! -f /tmp/tk-late-reading ]]; then
        touch /tmp/tk-late-reading
        runuser -u termokontur -- python3 -c 'import sqlite3; c=sqlite3.connect("/var/lib/termokontur/termokontur.sqlite3"); c.execute("INSERT INTO readings(room_id,value,source,observed_at) SELECT id,23.5,\x27manual\x27,\x272026-01-01T00:00:00+00:00\x27 FROM rooms WHERE name=\x27101\x27"); c.commit()'
      fi
      stop_web
    elif [[ "${1:-}" == "termokontur-max.service" && -s /tmp/tk-active-max.pid ]]; then
      test -f /var/lib/termokontur/termokontur.sqlite3.update-paused
      kill -TERM "$(cat /tmp/tk-active-max.pid)"
      flock --exclusive --wait 5 /var/lib/termokontur/termokontur.sqlite3.writers.lock true
      rm -f /tmp/tk-active-max.pid
    fi ;;
  restart)
    if [[ "${1:-}" == "termokontur.service" ]]; then
      stop_web
      start_web
    fi ;;
  enable|daemon-reload|status|is-active) ;;
  *) echo "Unexpected mocked systemctl action: $verb $*" >&2; exit 1 ;;
esac
SH
chmod 0755 /usr/local/bin/systemctl
cat >/usr/local/bin/git <<'SH'
#!/usr/bin/env bash
set -Eeuo pipefail
if [[ "${1:-}" == "-C" && "${3:-}" == "show" && "${4:-}" == "HEAD:termokontur-firmware.zip" && -f "$2/termokontur-firmware.zip" ]]; then
  cat "$2/termokontur-firmware.zip"
  exit 0
fi
if [[ "${1:-}" == "clone" ]]; then
  destination="${!#}"
  mkdir -p "$destination"
  for arg in "$@"; do
    if [[ "$arg" == firmware-bundle-v* ]]; then
      [[ "${TEST_NO_BUNDLE:-0}" != 1 ]] || exit 1
      if [[ "${TEST_WRONG_BUNDLE:-0}" == 1 ]]; then
        cp /tmp/tk-wrong-firmware.zip "$destination/termokontur-firmware.zip"
      else
        cp /tmp/tk-firmware.zip "$destination/termokontur-firmware.zip"
      fi
      exit 0
    fi
  done
  cp -r /src/. "$destination/"
  if [[ "${TEST_BROKEN_UPDATER:-0}" == "1" ]]; then
    printf '\nif true; then\n' >> "$destination/scripts/termokontur-apply-update"
  fi
  if [[ "${TEST_BROKEN_BRIDGE:-0}" == "1" ]]; then
    printf '\nif true; then\n' >> "$destination/scripts/termokontur-run-service"
  fi
  if [[ "${TEST_DOWNGRADE:-0}" == "1" ]]; then
    printf '__version__ = "0.0.1"\n' > "$destination/termokontur/__init__.py"
  fi
  if [[ "${TEST_BREAK_UPGRADE:-0}" == "1" ]]; then
    touch "$destination/.break-upgrade"
    printf '\n# Changed Cargo.toml for the rollback test\n' >> "$destination/rust-prototype/Cargo.toml"
  fi
  if [[ "${TEST_BREAK_FINISH:-0}" == 1 ]]; then
    printf '\n# Intentional staged updater difference for rollback\n' >> "$destination/scripts/termokontur-apply-update"
  fi
  exit 0
fi
exec /usr/bin/git "$@"
SH
chmod 0755 /usr/local/bin/git
# Fail only the final success status, after the updater and revision were replaced.
cat >/usr/local/bin/runuser <<'SH'
#!/usr/bin/env bash
if [[ "${TEST_BREAK_FINISH:-0}" == 1 && "${6:-}" == success && "${8:-}" == success ]]; then
  code=$(curl --silent --show-error --output /dev/null --write-out '%{http_code}' \
    --request POST http://127.0.0.1:8092/api/ingest)
  if [[ "$code" != 503 ]]; then
    echo "candidate accepted writes before commit (HTTP $code)" >&2
    touch /tmp/tk-unfenced-update
  fi
  echo "intentional final status write failure" >&2
  exit 1
fi
if [[ "${TEST_BREAK_RESTORE:-0}" == 1 && "${5:-}" == "-" && "${6:-}" == */backups/pre-update-*.sqlite3 && "${7:-}" == /var/lib/termokontur/termokontur.sqlite3 ]]; then
  echo "intentional rollback database failure" >&2
  exit 1
fi
exec /usr/sbin/runuser "$@"
SH
chmod 0755 /usr/local/bin/runuser
export PATH="/usr/local/bin:$PATH"
# Trust only the read-only CI checkout, never every repository.
git config --global --add safe.directory /src
release_version="$(sed -n 's/^__version__ = "\(.*\)"$/\1/p' /src/termokontur/__init__.py)"
release_revision="$(git -C /src rev-parse HEAD)"
python3 /src/tests/make-firmware-fixture.py "$release_version" "$release_revision" /tmp/tk-firmware.zip
python3 /src/tests/make-firmware-fixture.py "$release_version" "$(printf '%040d' 9)" /tmp/tk-wrong-firmware.zip
mkdir -p /tmp/tk-release-http
cp /tmp/tk-firmware.zip /tmp/tk-release-http/termokontur-firmware.zip
if [[ -f /prebuilt/termokontur-server-linux-amd64 && -f /prebuilt/termokontur-server-linux-amd64.sha256 ]]; then
  cp /prebuilt/termokontur-server-linux-amd64 /tmp/tk-release-http/termokontur-server-linux-amd64
  cp /prebuilt/termokontur-server-linux-amd64.sha256 /tmp/tk-release-http/termokontur-server-linux-amd64.sha256
fi
python3 -m http.server 18999 --bind 127.0.0.1 --directory /tmp/tk-release-http >/tmp/tk-release-http.log 2>&1 &
http_fixture_pid="$!"
if [[ -x /prebuilt/termokontur-server-linux-amd64 ]]; then
  export TERMOKONTUR_PREBUILT_BIN=/prebuilt/termokontur-server-linux-amd64
fi
export TERMOKONTUR_RELEASE_BASE_URL="http://127.0.0.1:18999"

if [[ -f /legacy/scripts/install-debian.sh ]]; then
  cd /legacy
else
  cd /src
fi
bash scripts/install-debian.sh
cd /src
test -e /etc/systemd/system/termokontur-update.service
grep -q 'AmbientCapabilities=CAP_NET_BIND_SERVICE' /etc/systemd/system/termokontur.service
test -x /usr/local/sbin/termokontur-apply-update
systemctl start termokontur.service
for i in $(seq 1 30); do
  if curl -fsS --max-time 2 http://127.0.0.1:8092/health >/dev/null; then break; fi
  sleep 1
done
curl -fsS http://127.0.0.1:8092/health
set -a
source /etc/termokontur/termokontur.env
set +a
curl --silent --show-error --fail -c /tmp/termokontur-ci-cookies \
  -H 'Content-Type: application/json' \
  -d "{\"password\":\"$TERMOKONTUR_ADMIN_PASSWORD\"}" \
  http://127.0.0.1:8092/api/login >/dev/null
curl --silent --show-error --fail -b /tmp/termokontur-ci-cookies \
  -H 'Content-Type: application/json' \
  -d '{"building":"CI Test","name":"101","min_temp":18,"max_temp":24}' \
  http://127.0.0.1:8092/api/rooms >/dev/null

if [[ -f /legacy/scripts/install-debian.sh ]]; then
  echo "Testing actual upgrade from 1.2.4"
  runuser -u termokontur -- python3 -c 'import sqlite3; c=sqlite3.connect("/var/lib/termokontur/termokontur.sqlite3"); assert c.execute("PRAGMA user_version").fetchone()[0] == 4; c.execute("INSERT INTO readings(room_id,value,source,observed_at) SELECT id,21.7,\x27manual\x27,\x272026-01-01T00:00:00+00:00\x27 FROM rooms WHERE name=\x27101\x27"); c.commit()'
  runuser -u termokontur -- sh -c 'umask 077; printf "%040d\n" 0 > /var/lib/termokontur/installed-revision'
  runuser -u termokontur -- touch /var/lib/termokontur/update-request
  /usr/local/sbin/termokontur-apply-update
  grep -q '"state": "success"' /var/lib/termokontur/update-status.json
  runuser -u termokontur -- python3 -c 'import sqlite3; c=sqlite3.connect("/var/lib/termokontur/termokontur.sqlite3"); assert c.execute("PRAGMA user_version").fetchone()[0] >= 8; assert c.execute("SELECT value FROM readings").fetchone()[0] == 21.7'
  curl --silent --show-error --fail -b /tmp/termokontur-ci-cookies http://127.0.0.1:8092/api/rooms | grep -q 'CI Test'
fi

# The updater must keep the live installation when the candidate is older
# or the firmware is missing or points to another source revision.
for broken in TEST_NO_BUNDLE TEST_WRONG_BUNDLE TEST_DOWNGRADE TEST_BROKEN_UPDATER TEST_BROKEN_BRIDGE; do
  runuser -u termokontur -- sh -c 'umask 077; printf "%040d\n" 0 > /var/lib/termokontur/installed-revision'
  runuser -u termokontur -- touch /var/lib/termokontur/update-request
  before_pid="$(cat /run/termokontur-test.pid)"
  if env "$broken=1" TERMOKONTUR_RELEASE_BASE_URL="http://127.0.0.1:18998" /usr/local/sbin/termokontur-apply-update; then
    echo "Invalid update accepted: $broken" >&2
    exit 1
  fi
  grep -q '"state": "failed"' /var/lib/termokontur/update-status.json
  if [[ "$broken" == "TEST_DOWNGRADE" ]]; then
    grep -q 'Понижение версии заблокировано' /var/lib/termokontur/update-status.json
  elif [[ "$broken" == TEST_BROKEN_* ]]; then
    cmp /src/scripts/termokontur-apply-update /usr/local/sbin/termokontur-apply-update
    cmp /src/scripts/termokontur-run-service /opt/termokontur/scripts/termokontur-run-service
  else
    grep -q 'Не удалось загрузить или сохранить проверенный комплект прошивки' /var/lib/termokontur/update-status.json
  fi
  test "$(cat /run/termokontur-test.pid)" = "$before_pid"
  test "$(cat /var/lib/termokontur/installed-revision)" = "$(printf '%040d' 0)"
  curl --silent --show-error --fail http://127.0.0.1:8092/health >/dev/null
done

echo "Begin native updater smoke assertions"
# Exercise the bridge -> prebuilt Rust binary download path with Git unavailable.
runuser -u termokontur -- sh -c 'umask 077; printf "%040d\n" 0 > /var/lib/termokontur/installed-revision'
runuser -u termokontur -- touch /var/lib/termokontur/update-request
env -u TERMOKONTUR_PREBUILT_BIN TEST_NO_BUNDLE=1 TERMOKONTUR_RELEASE_BASE_URL="http://127.0.0.1:18999" /usr/local/sbin/termokontur-apply-update
echo "Updater returned; validating post-update state"
cat /var/lib/termokontur/update-status.json
grep -q '"state": "success"' /var/lib/termokontur/update-status.json
grep -q '"phase": "firmware"' /var/lib/termokontur/update-status.json
cmp /tmp/tk-firmware.zip "/var/lib/termokontur/firmware/$release_version.zip"
grep -q 'Предсобранный Rust-бинарник загружен и проверен' /var/lib/termokontur/update-status.json
test -x /opt/termokontur/bin/termokontur-server
test -x /opt/termokontur/scripts/termokontur-run-service
# Request the next update through the same authenticated endpoint as the panel.
# The fixture owns systemctl and runs its updater explicitly, so it can assert
# the UI state between the two steps.
runuser -u termokontur -- sh -c 'umask 077; printf "%040d\n" 0 > /var/lib/termokontur/installed-revision'
curl --silent --show-error --fail -c /tmp/termokontur-ci-cookies \
  -H 'Content-Type: application/json' \
  -d "{\"password\":\"$TERMOKONTUR_ADMIN_PASSWORD\"}" \
  http://127.0.0.1:8092/api/login >/dev/null
curl --silent --show-error --fail -b /tmp/termokontur-ci-cookies \
  -H 'Content-Type: application/json' -d '{}' \
  http://127.0.0.1:8092/api/update/request | grep -q '"state":"queued"'
test "$(stat -c '%a' /var/lib/termokontur/update-request)" = 600
env -u TERMOKONTUR_PREBUILT_BIN TEST_NO_BUNDLE=1 TERMOKONTUR_RELEASE_BASE_URL="http://127.0.0.1:18999" /usr/local/sbin/termokontur-apply-update
grep -q '"state": "success"' /var/lib/termokontur/update-status.json
grep -q 'Готовый Rust-бинарник проверен и скопирован' /var/lib/termokontur/update-status.json
echo "Checking previous application backup"
test -d /opt/termokontur-previous
test -d /var/lib/termokontur/backups
test -n "$(find /var/lib/termokontur/backups -name 'pre-update-*' -print -quit)"
echo "Comparing installed privileged system components"
cmp /src/deploy/systemd/termokontur-update.service /etc/systemd/system/termokontur-update.service
cmp /src/scripts/termokontur-apply-update /usr/local/sbin/termokontur-apply-update
curl --silent --show-error --fail -b /tmp/termokontur-ci-cookies \
  http://127.0.0.1:8092/api/rooms | grep -q 'CI Test'

if [[ -f /legacy/updater-1.5.52 ]]; then
  echo "Testing 1.5.52 updater -> bridge release -> prebuilt Rust transition with a busy MAX worker"
  install -o root -g root -m 0755 /legacy/updater-1.5.52 /usr/local/sbin/termokontur-apply-update
  runuser -u termokontur -- env TERMOKONTUR_DB=/var/lib/termokontur/termokontur.sqlite3 \
    /usr/bin/python3 - <<'PY' &
import os
from pathlib import Path
import sys
from time import sleep

sys.path.insert(0, "/opt/termokontur")
from termokontur import write_gate

# Model a MAX network operation that won't release admission on its own.
with write_gate.activity():
    Path("/tmp/tk-active-max.pid").write_text(str(os.getpid()))
    sleep(120)
PY
  max_worker="$!"
  for i in $(seq 1 50); do
    if [[ -s /tmp/tk-active-max.pid ]]; then break; fi
    sleep 0.1
  done
  test -s /tmp/tk-active-max.pid
  if flock --exclusive --nonblock /var/lib/termokontur/termokontur.sqlite3.writers.lock true; then
    echo "MAX stub did not hold the writers lock" >&2
    exit 1
  fi
  runuser -u termokontur -- sh -c 'umask 077; printf "%040d\n" 0 > /var/lib/termokontur/installed-revision'
  runuser -u termokontur -- touch /var/lib/termokontur/update-request
  TEST_NO_BUNDLE=1 TERMOKONTUR_RELEASE_BASE_URL="http://127.0.0.1:18999" /usr/local/sbin/termokontur-apply-update
  wait "$max_worker" || true
  grep -q '"state": "success"' /var/lib/termokontur/update-status.json
  test ! -e /tmp/tk-active-max.pid
  test ! -e /var/lib/termokontur/termokontur.sqlite3.update-paused
  cmp /src/scripts/termokontur-apply-update /usr/local/sbin/termokontur-apply-update
  # Step 2: bridge installation (no bin/termokontur-server yet) transitions via new updater to Rust binary.
  test ! -e /opt/termokontur/bin/termokontur-server
  runuser -u termokontur -- sh -c 'umask 077; printf "%040d\n" 0 > /var/lib/termokontur/installed-revision'
  runuser -u termokontur -- touch /var/lib/termokontur/update-request
  env -u TERMOKONTUR_PREBUILT_BIN TEST_NO_BUNDLE=1 TERMOKONTUR_RELEASE_BASE_URL="http://127.0.0.1:18999" /usr/local/sbin/termokontur-apply-update
  grep -q '"state": "success"' /var/lib/termokontur/update-status.json
  grep -q 'Предсобранный Rust-бинарник загружен и проверен' /var/lib/termokontur/update-status.json
  test -x /opt/termokontur/bin/termokontur-server
  curl --silent --show-error --fail -b /tmp/termokontur-ci-cookies \
    http://127.0.0.1:8092/api/rooms | grep -q 'CI Test'
fi

# Inject a startup failure into the staged application; rollback must bring
# back the previous working files and SQLite data.
runuser -u termokontur -- sh -c 'umask 077; printf "%040d\n" 0 > /var/lib/termokontur/installed-revision'
runuser -u termokontur -- touch /var/lib/termokontur/update-request
if TEST_BREAK_UPGRADE=1 TERMOKONTUR_RELEASE_BASE_URL="http://127.0.0.1:18999" /usr/local/sbin/termokontur-apply-update; then
  echo "Broken upgrade unexpectedly succeeded" >&2
  exit 1
fi
grep -q '"state": "failed"' /var/lib/termokontur/update-status.json
grep -Eq 'Собираем Rust-сервер из исходников|Предсобранный Rust-бинарник установлен|Предсобранный Rust-бинарник загружен и проверен' /var/lib/termokontur/update-status.json
echo "Checking rollback health after process startup"
recovered=0
for i in $(seq 1 25); do
  if curl --silent --show-error --fail http://127.0.0.1:8092/health; then
    recovered=1
    break
  fi
  sleep 1
done
test "$recovered" = 1
curl --silent --show-error --fail -b /tmp/termokontur-ci-cookies \
  http://127.0.0.1:8092/api/rooms | grep -q 'CI Test'
curl --silent --show-error --fail -b /tmp/termokontur-ci-cookies \
  http://127.0.0.1:8092/api/readings | grep -q '23.5'
# A failed installation is kept in an isolated directory, never nested inside the previous app.
test "$(find /opt -maxdepth 2 -path '/opt/termokontur-failed.*/app' -type d | wc -l)" -ge 1
# Also exercise failure after the privileged updater and revision are replaced.
echo "Testing rollback of privileged updater and revision after final status failure"
cp /usr/local/sbin/termokontur-apply-update /tmp/updater-before
runuser -u termokontur -- sh -c 'umask 077; printf "%040d\n" 1 > /var/lib/termokontur/installed-revision'
cp /var/lib/termokontur/installed-revision /tmp/revision-before
runuser -u termokontur -- touch /var/lib/termokontur/update-request
if TEST_BREAK_FINISH=1 /usr/local/sbin/termokontur-apply-update; then
  echo "Final status failure unexpectedly succeeded" >&2
  exit 1
fi
grep -q '"state": "failed"' /var/lib/termokontur/update-status.json
grep -q 'Сбой на этапе: finishing' /var/lib/termokontur/update-status.json
test ! -e /tmp/tk-unfenced-update
test ! -e /var/lib/termokontur/termokontur.sqlite3.update-paused
cmp /tmp/updater-before /usr/local/sbin/termokontur-apply-update
cmp /tmp/revision-before /var/lib/termokontur/installed-revision
curl --silent --show-error --fail http://127.0.0.1:8092/health
curl --silent --show-error --fail -b /tmp/termokontur-ci-cookies http://127.0.0.1:8092/api/readings | grep -q '23.5'
test "$(find /opt -maxdepth 2 -path '/opt/termokontur-failed.*/app' -type d | wc -l)" -ge 2
# If restoring SQLite fails, leave the writers stopped and report an
# incomplete rollback rather than claiming that the old version is healthy.
runuser -u termokontur -- sh -c 'umask 077; printf "%040d\n" 0 > /var/lib/termokontur/installed-revision'
runuser -u termokontur -- touch /var/lib/termokontur/update-request
if TEST_BREAK_UPGRADE=1 TEST_BREAK_RESTORE=1 /usr/local/sbin/termokontur-apply-update; then
  echo "Broken rollback unexpectedly succeeded" >&2
  exit 1
fi
grep -q 'Восстановление не подтверждено' /var/lib/termokontur/update-status.json
test -f /var/lib/termokontur/termokontur.sqlite3.update-paused
test ! -f /run/termokontur-test.pid
test -n "$(find /var/lib/termokontur/backups -name 'pre-update-*' -print -quit)"
echo "Debian 13 native install, update and rollback smoke succeeded."
