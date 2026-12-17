# Termokontur Rust Backend (1.47.2)

Full Rust backend replacement for the Python server and MAX bot:
100% HTTP API parity (waves 141–145, including bundled OTA assignment and full MAX UI/delivery/API parity), live SQLite schema initialization/migrations,
cross-process `write_gate`, background workers (`scheduled_maintenance`, `sensor_mqtt`,
`firmware_fetcher`), `max_bot` (`--run-bot`), live HTTP/HTTPS (`--serve-live`),
healthcheck (`--healthcheck`), and Docker/systemd production cutover.

## Run

Install a current stable Rust toolchain on a disposable development host, then:

    cd rust-prototype
    cargo test
    cargo clippy --all-targets -- -D warnings
    cargo build --release
    ./target/release/termokontur-prototype

It listens only on 127.0.0.1:18092 and implements GET /health with the current
Python JSON contract, including method rejection. CI compares the status, body
and relevant headers against the Python server for GET, HEAD and other methods.
All other API routes, auth, TLS, bot and firmware are
deliberately absent. No database access occurs during HTTP serving.

For an offline SQLite backup made using the existing backup mechanism (not a
raw copy of a live WAL database), optionally run:

    ./target/release/termokontur-prototype --check-db /path/to/offline-copy.sqlite3

This opens an existing database read-only and checks that the rooms table is
readable. Do not point it at production. It does not migrate the schema.
For an offline copy containing synthetic or authorized test data, the catalog
can also be compared with Python, including MAX assignments:

    ./target/release/termokontur-prototype --list-rooms /path/to/offline-copy.sqlite3
    ./target/release/termokontur-prototype --list-rooms /path/to/offline-copy.sqlite3 --include-inactive
    ./target/release/termokontur-prototype --bound-rooms /path/to/offline-copy.sqlite3 MAX_USER_ID

Reading history on an offline copy is available for comparison too:

    ./target/release/termokontur-prototype --list-readings /path/to/offline-copy.sqlite3 --room-id 1 --limit 200
    ./target/release/termokontur-prototype --reading-corrections /path/to/offline-copy.sqlite3 1

The list options are optional; the limit is 1 to 1000, as for the Python API.
Corrections return null for an unknown reading and an array for a known reading.
The JSON output contains personal information if the copy contains MAX users;
handle it accordingly. This is not an authenticated HTTP API and does not make
production catalog functionality available.

## Offline authentication parity

Run `PYTHONPATH=.. python auth_parity.py` after a release build. This checks
PBKDF2-SHA256 password hashes, HMAC-SHA256 cookies, building scope, expired
and revoked sessions, password rotation and building-key rotation using a
synthetic backup. `--check-auth OFFLINE_COPY` reads bounded JSON from stdin
(password mode or session mode), with the signing secret in the environment.
It never issues cookies or modifies the database. Do not use production secrets
or expose this experiment as a login service. HTTP login and session issuance are not yet implemented.

## Experimental HTTP room catalog and history

Use `--serve-offline OFFLINE_COPY` with a synthetic or authorized offline backup
and the matching test `TERMOKONTUR_SECRET` in the environment. Only loopback
127.0.0.1:18092 is bound. GET /api/rooms validates an existing administrator
cookie and reads the catalog in one read transaction. GET /api/readings and
GET /api/readings/{reading_id}/corrections use the same administrator-only
transaction and provide history, filters, limits and MAX correction records. Building-level, revoked,
invalid and missing sessions are denied; duplicate session cookies fail closed.
No HTTP writes or login are available. Never expose this test service externally
or use a live database. CI compares responses and representative validation errors to Python on synthetic data.

## Transactional measurement writes on a new copy

`--write-reading-copy OFFLINE_COPY NEW_COPY` accepts bounded JSON on stdin, e.g.
`{"room_id":1,"value":21.5,"source":"manual","reporter":"Администратор"}`.
It creates a new SQLite snapshot using the backup API, refuses any existing
destination, and never writes to the input. It validates active rooms and
temperature/source constraints, preserves reporter truncation, and implements
external-ID deduplication and conflict rejection. Domain errors return JSON
and remove the new copy. It does not provide HTTP writes, audit logging,
notifications, or production deployment. CI compares it with Python writes.

### Room writes

`--create-room-copy OFFLINE_COPY NEW_COPY` accepts room fields as JSON.
`--patch-room-copy OFFLINE_COPY NEW_COPY` accepts
`{"room_id":1,"patch":{"active":false}}`. These reuse the isolated copy
mechanism; activation history and catalog changes commit together.
`--bulk-rooms-copy OFFLINE_COPY NEW_COPY` accepts shared room fields and a
`names` array, returns created/skipped/total counts, and uses a single transaction.
HTTP request validation, authentication and auditing of writes are not yet exposed.

### Protected HTTP manual measurement writes

Use `--serve-write-copy OFFLINE_COPY NEW_COPY` to opt in to a separate
writable snapshot. It never opens the input for writing. On loopback,
POST /api/readings accepts representative Python-compatible inputs with
admin cookie, origin checks, active-room validation and administrative
audit entries. Existing `--serve-offline` remains read-only.
This is a limited experiment: full request-validation parity, login,
maintenance gates and production deployment remain open.

### Home Assistant ingest

The writable snapshot also accepts POST /api/ingest with its existing
SQLite ingest key, validates representative Python inputs, and uses the
same room/device/event namespace and SHA-256 external ID. Repeated events
return the original reading without a duplicate. This is not ESP-IDF
sensor enrollment, MQTT or production deployment.

### Protected HTTP room creation

POST /api/rooms on the writable copy now shares the administrative session,
origin checking, rollback and audit path used by manual readings. CI
compares representative field errors, duplicates, defaults, and persisted
catalog records with the Python service. PATCH /api/rooms/{room_id} and POST /api/rooms/bulk use the same
transaction-owned authorization, audit and isolated writable database.
Parity tests include history rollback and bulk duplicate handling. Full
request-validation parity and production integration remain open.

### CSV downloads

GET /api/rooms/export.csv and GET /api/export.csv are available in both
snapshot modes to administrators. CSV output uses UTF-8 BOM, semicolons,
CRLF, matching headers and protection against spreadsheet formulas in text.
CI compares representative downloads byte-for-byte with Python.

### Sensor administration read slice

Administrator GET /api/sensors/devices/{device}/records (limit/before_seq),
GET /api/sensors/devices/{device}/events, and GET /api/sensors/firmware are
available in both snapshot modes. Firmware metadata includes byte length,
not the firmware blob or enrollment credentials. CI compares synthetic
records, pagination, errors, events and firmware metadata against Python.
GET /api/sensors/devices includes the public catalog, applied configuration,
scheduling, battery warnings, status and latest valid measurement. GET boot-debug
returns the pending/accepted/expired state without exposing token hashes. CI
compares synthetic states with Python. PUT device config and PATCH device assignment now use strict input validation,
configuration version history, effective voltage limits, room history,
debug-command cancellation and bounded events. CI compares SQLite outcomes.
Boot-debug PUT and DELETE implement command generation, TTL, replacement,
compare-and-cancel and accepted-command protection. Actual delivery awaits sync.
Admin device creation and rekey now issue OS-random registration codes,
store only SHA-256 digests and honor stored setup defaults. Rekey revokes
existing credentials and pending debug commands; identity devices require
new authorization. POST /api/sensors/enroll implements existing code validation and deterministic
HMAC token issuance, including retries and hardware binding conflicts.
POST /api/sensors/devices/{device}/sync ports transactional journal writes,
ACK, sequence gaps, replay, receipts, config rescheduling, OTA/debug metadata
and MQTT outbox generation. CI compares first sync, duplicate and conflicting
records, confirmed losses and fingerprints against Python. Full Pydantic
validation error shape, extreme numeric fingerprints, recovery matrix, physical
firmware tests, identity onboarding and MQTT transport remain outstanding.

### Stored firmware OTA
Admin assignment/cancellation and authenticated download of existing SQLite
firmware images use model, version and assigned-device checks. Tests compare
stored image bytes and authorization against Python. Bundled release download,
firmware upload/validation and hardware OTA tests remain outstanding.

### MQTT settings and durable queue

GET/PUT /api/sensors/mqtt provide administrator-only configuration, password
redaction/preservation and transactional generation bumps for all sensors.
CI compares the settings and outbox with Python without connecting to a broker.
Use --mqtt-preview OFFLINE_COPY DEVICE to compare discovery, state and
availability payloads without publishing or reading credentials in output.
The command is read-only. The --mqtt-result-copy OFFLINE_COPY NEW_COPY harness
applies generation-aware acknowledgment or retry with bounded backoff, without
contacting a broker. The explicit --mqtt-drain-copy OFFLINE_COPY NEW_COPY
command performs one actual MQTT pass on a fresh copy with retained QoS 1,
PUBACK checking, TLS via the system certificate store and generation-aware
retry. Run only against a test broker. CI uses a loopback protocol fixture.
Background scheduling, real TLS broker integration and production deployment
remain outstanding.

## Compare

Start a disposable instance of the existing Python application on port 8092
and the release Rust binary on 18092 on the same host. Use synthetic data and
disable external integrations. Run:

    python3 benchmark.py --requests 1000 --workers 1
    python3 benchmark.py --requests 10000 --workers 8

Repeat with reversed order and record median, p95, throughput and process RSS
(e.g. ps -o pid,rss,cmd -p PID). Record CPU, architecture, OS, build profile,
toolchain and versions. Measure idle RSS separately; distinguish total service
RSS from individual process RSS. Results are health-route microbenchmarks,
not estimates of whole-product performance. A minimal Rust process does not
perform all work of the Python application.

## Migration gates

1. Build/test/clippy and commit Cargo.lock before considering promotion.
2. Inventory API contracts, DB migrations and transactions, credentials and
   cryptographic formats, MAX durable delivery, sensor protocol, assets and reports.
3. Implement one vertical slice on disposable copies with parity tests.
4. Compare equivalent functionality and resource usage before deciding to migrate.
5. Retain existing stable release, updater, ESP-IDF firmware, and rollback
   path until complete compatibility is demonstrated.

### Existing P-256 device authentication

Challenge and proof endpoints on writable copies use the existing TK-AUTH-1 message, P-256 point validation, DER ECDSA verification, one-use challenges, durable proof rate limits and token rotation. Factory ticket processing is included; dedicated ticket/USB approval and archive-recovery coverage remains outstanding. The listener is loopback-only. No firmware or signature protocol change.

Administrative claims listing, approval, rejection and USB board checks now have protected HTTP routes. USB factory preparation now issues administrator-protected, one-day hashed tickets with rotation, configuration validation and no-store responses. Archive recovery remains a separate milestone. Background MQTT scheduling is deferred; the existing transport is unchanged.

Administrator GET/PUT `/api/sensors/defaults` and GET `/api/sensors/usb/options` now validate factory profiles, preserve a password only for the same SSID, normalize IPv4 DNS, reset configuration version and return no-store responses. The password is omitted from the defaults response and available only in authenticated USB options. CI compares profile reads, writes and errors with Python on synthetic snapshots.

Protected POST `/api/sensors/onboard` now verifies the existing signed USB proof, supports explicit and journal-based archive adoption, keeps device IDs and measurement history, and defers sensor-type changes until device proof. Failed requests roll back challenge consumption and identity changes. CI includes a synthetic archive fixture and replay checks. MQTT remains unchanged.

### Sensor downloads (1.38.0)

Administrators can export a device's full history at GET `/api/sensors/devices/{id}/records.csv`. The response streams a UTF-8 BOM, the column names and descending sequence numbers from one SQLite snapshot in batches of up to 500 rows. Pagination parameters apply only to the JSON endpoint.

GET `/api/sensors/installer` returns the latest installer metadata or JSON null. GET `/api/sensors/installer/{id}/factory.bin` returns the stored image by ID. These read-only routes use the existing administrator session and disable caching. Building or uploading an installer is outside this change.

### Dashboard and administration (1.39.0)

The snapshot listener now exposes session status, the dashboard, daily coverage and 7/14/30/90-day history. A building account sees its own rooms and cannot request another building's history. Local dates use the host's IANA files under /usr/share/zoneinfo. Install tzdata and restart the prototype after zone updates.

Administrator reads cover audit entries, building accounts, school calendar, report subscriptions, MAX users and active pairing metadata, notification recipients and delivery history. PUT /api/school-calendar is limited to a writable copy. Invalid calendars are rejected before saving. Validation messages for malformed structures can differ from Pydantic.

Run `python migration_inventory.py contract.json` after generating the Python contract. The remaining_endpoints list uses static handler inspection. It estimates HTTP coverage only. Background work, deployment readiness and runtime parity require separate checks.

### MAX administration and report scheduling (1.40.0)

On a writable copy, administrators can create, pause, resume and delete report subscriptions, issue single and bulk pairing codes (JSON or CSV), revoke codes, remove bindings, assign rooms, and queue notifications. A repeated notification request with the same ID and payload returns the existing batch. Assignments optionally queue one message for newly added rooms. These routes only write to the disposable database. They do not contact MAX or start delivery workers.

### Firmware files (1.41.0)

Writable copies accept multipart uploads under the field `file` at POST /api/sensors/installer (ZIP, up to 16 MiB) and POST /api/sensors/firmware (application binary, up to 0x1C0000 bytes). The installer checks manifest integrity, project and chip identifiers, partition layout and blank setup regions. Nothing is extracted to disk or flashed to hardware.

GET /api/sensors/firmware/bundled and its versioned binary routes resolve the matching package from the firmware directory beside the snapshot or the installer table. No network download is initiated.

### Authentication, building accounts and settings (1.42.0)

Writable copies expose session login and logout (`POST /api/login`, `POST /api/logout`), administrator password rotation (`POST /api/settings/password`), building account management (`PUT/DELETE /api/building-accounts/{username}`), application settings (`GET/PUT/PATCH /api/settings`), and ingest-key rotation (`POST /api/settings/ingest-key`). These routes operate only on the disposable snapshot database.

### Reports, backups, static UI and system updates (1.43.0)

Offline HTTP prototype now supports static UI asset serving (`GET /`, `GET /static/{*path}`), firmware debug UI (`GET /sensors/firmware-debug`), report generation (`GET /api/reports`), backup management (`GET/POST /api/backups`, `GET/DELETE /api/backups/{name}`, `POST /api/backups/import`, `POST /api/backups/restore`), maintenance pruning (`POST /api/maintenance/prune`), and system update status and requests (`GET /api/update/status`, `POST /api/update/request`), with full parity tests.

### TLS management, sensor bootstrap and live SQLite initialization (1.44.0)

Added TLS certificate and sensor CA management (`GET /api/tls/status`, `POST/DELETE /api/tls/certificate`, `POST /api/tls/apply`, `GET/POST/DELETE /api/tls/sensor-ca`), public sensor bootstrap (`GET/POST /api/sensors/bootstrap`), and standalone live SQLite initialization/migrations V1..V13 (`--serve-live DB_PATH`).

### 100% HTTP API coverage (1.45.0)

Added XLSX/PDF report exports (`GET /api/reports/export.xlsx`, `GET /api/reports/export.pdf`), MAX diagnostics/user refresh/token/webhook/polling settings and inbound webhook (`GET /api/max/diagnostics`, `POST /api/max/users/{user_id}/refresh`, `PUT /api/settings/max-token`, `POST /api/settings/max-webhook`, `POST /api/settings/max-polling`, `POST /api/max/webhook`), GitHub update checks (`GET /api/update/check`), and bundled firmware download retry (`POST /api/sensors/firmware/bundled/retry`).

### Production live cutover, Debian installer/updater and CLI tools

- Live HTTP/HTTPS server (`--serve-live`) with live TLS certificate reload via `POST /api/tls/apply` and graceful `SIGTERM` shutdown.
- Standalone MAX Long Polling worker (`--run-bot`) with fixed MAX outbox SQL.
- Containerized deployment (`Dockerfile` with `termokontur/schema_v1.sql` and `compose.yaml` with `--healthcheck`).
- Native Debian installer (`scripts/install-debian.sh`) and updater (`scripts/termokontur-apply-update`) switched from Python `.venv` to `/opt/termokontur/bin/termokontur-server`, supporting `TERMOKONTUR_PREBUILT_BIN`, `reuse_rust_binary`, and updater CLI flags (`--fetch-firmware <REV>`, `--pause-for-update`, `--create-update-backup <PATH>`).
