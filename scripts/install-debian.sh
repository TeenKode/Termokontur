#!/usr/bin/env bash
# Install the web dashboard natively on Debian 12/13 (including Proxmox LXC).
set -euo pipefail
if [ "$(id -u)" -ne 0 ]; then echo "Run as root: sudo bash scripts/install-debian.sh"; exit 1; fi
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_DIR="/opt/termokontur"
CONFIG_DIR="/etc/termokontur"
CONFIG_FILE="${CONFIG_DIR}/termokontur.env"
echo "[1/6] Installing system packages..."
apt-get update
DEBIAN_FRONTEND=noninteractive apt-get install -y \
  ca-certificates git curl tzdata passwd util-linux fonts-dejavu-core \
  pkg-config libssl-dev libssl3 build-essential python3
echo "[2/6] Creating restricted service account..."
if ! id termokontur >/dev/null 2>&1; then
  useradd --system --home-dir "${APP_DIR}" --shell /usr/sbin/nologin termokontur
fi
install -d -o termokontur -g termokontur -m 0750 "${APP_DIR}" /var/lib/termokontur
install -d -o root -g root -m 0700 "${CONFIG_DIR}"
echo "[3/6] Copying application..."
install -d -m 0755 "${APP_DIR}/termokontur" "${APP_DIR}/bin"
cp -a "${ROOT_DIR}/termokontur/static" "${APP_DIR}/termokontur/"
cp "${ROOT_DIR}/termokontur/firmware-debug.html" "${APP_DIR}/termokontur/firmware-debug.html"
cp "${ROOT_DIR}/termokontur/__init__.py" "${APP_DIR}/termokontur/__init__.py"
if [ -f "${ROOT_DIR}/termokontur/schema_v1.sql" ]; then
  cp "${ROOT_DIR}/termokontur/schema_v1.sql" "${APP_DIR}/termokontur/schema_v1.sql"
fi
tar -C "${ROOT_DIR}" --exclude='rust-prototype/target' -cf - rust-prototype | tar -C "${APP_DIR}" -xf -
cp -a "${ROOT_DIR}/deploy" "${APP_DIR}/"
cp -a "${ROOT_DIR}/scripts" "${APP_DIR}/"
echo "[4/6] Installing Rust server binary..."
if [ -n "${TERMOKONTUR_PREBUILT_BIN:-}" ] && [ -x "${TERMOKONTUR_PREBUILT_BIN}" ]; then
  echo "Using prebuilt server binary: ${TERMOKONTUR_PREBUILT_BIN}"
  install -o root -g root -m 0755 "${TERMOKONTUR_PREBUILT_BIN}" "${APP_DIR}/bin/termokontur-server"
else
  export RUSTUP_HOME="${RUSTUP_HOME:-/usr/local/rustup}"
  export CARGO_HOME="${CARGO_HOME:-/usr/local/cargo}"
  if [ -d "${CARGO_HOME}/bin" ]; then
    export PATH="${CARGO_HOME}/bin:${PATH}"
  fi
  if ! command -v cargo >/dev/null 2>&1 && [ -n "${HOME:-}" ] && [ -f "${HOME}/.cargo/env" ]; then
    # shellcheck disable=SC1091
    source "${HOME}/.cargo/env"
  fi
  if ! command -v cargo >/dev/null 2>&1; then
    echo "Installing Rust toolchain via rustup..."
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal --default-toolchain stable
    export PATH="${CARGO_HOME}/bin:${PATH}"
  fi
  cargo build --manifest-path "${ROOT_DIR}/rust-prototype/Cargo.toml" --locked --release
  install -o root -g root -m 0755 "${ROOT_DIR}/rust-prototype/target/release/termokontur-prototype" "${APP_DIR}/bin/termokontur-server"
fi
chown -R root:root "${APP_DIR}"
chmod -R a+rX "${APP_DIR}"
chmod 0755 "${APP_DIR}/bin/termokontur-server"
echo "[5/6] Preparing configuration..."
if [ ! -e "${CONFIG_FILE}" ]; then
  python3 - "${CONFIG_FILE}" <<'PY'
import secrets, sys
with open(sys.argv[1], "x", encoding="utf-8") as fp:
    fp.write("TERMOKONTUR_ADMIN_PASSWORD=" + secrets.token_urlsafe(20) + "\n")
    fp.write("TERMOKONTUR_SECRET=" + secrets.token_urlsafe(48) + "\n")
    fp.write("TERMOKONTUR_INGEST_KEY=" + secrets.token_urlsafe(32) + "\n")
    fp.write("TERMOKONTUR_STALE_HOURS=26\n")
    fp.write("TERMOKONTUR_TZ=Asia/Vladivostok\n")
    fp.write("TERMOKONTUR_REMINDERS_ENABLED=0\n")
    fp.write("TERMOKONTUR_REMINDER_TIME=09:00\n")
    fp.write("TERMOKONTUR_REMINDER_DAYS=0,1,2,3,4\n")
    fp.write("TERMOKONTUR_REMINDER_WINDOW_MINUTES=120\n")
    fp.write("TERMOKONTUR_SECURE_COOKIE=0\n")
    fp.write("MAX_BOT_TOKEN=\n")
PY
  chmod 0600 "${CONFIG_FILE}"
  echo
  echo "Initial administrator password (save securely):"
  sed -n 's/^TERMOKONTUR_ADMIN_PASSWORD=//p' "${CONFIG_FILE}"
  echo
else
  echo "Existing credentials preserved: ${CONFIG_FILE}"
fi
echo "[6/6] Enabling systemd services..."
install -m 0644 "${ROOT_DIR}/deploy/systemd/termokontur.service" /etc/systemd/system/termokontur.service
install -m 0644 "${ROOT_DIR}/deploy/systemd/termokontur-max.service" /etc/systemd/system/termokontur-max.service
install -m 0644 "${ROOT_DIR}/deploy/systemd/termokontur-update.path" /etc/systemd/system/termokontur-update.path
install -m 0644 "${ROOT_DIR}/deploy/systemd/termokontur-update.service" /etc/systemd/system/termokontur-update.service
install -o root -g root -m 0755 "${ROOT_DIR}/scripts/termokontur-apply-update" /usr/local/sbin/termokontur-apply-update
if git -C "${ROOT_DIR}" rev-parse --verify HEAD >/dev/null 2>&1; then
  git -C "${ROOT_DIR}" rev-parse HEAD | runuser -u termokontur -- tee /var/lib/termokontur/installed-revision >/dev/null
  chmod 0600 /var/lib/termokontur/installed-revision
fi
systemctl daemon-reload
systemctl enable termokontur.service termokontur-max.service termokontur-update.path
systemctl restart termokontur.service
systemctl restart termokontur-max.service
systemctl enable --now termokontur-update.path
echo
echo "Installed. HTTP: http://<LXC-IP>:8092/ ; HTTPS (with certificate): https://<LXC-IP>/ on port 443."
echo "Check: systemctl status termokontur --no-pager"
echo "Manage MAX, passwords, reminders and updates in the web panel's Settings tab."
echo "Configuration secrets are imported from ${CONFIG_FILE} once, then managed in SQLite."
