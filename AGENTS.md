# Правила изменений и handoff Термоконтура

## 1. Архитектура и текущий статус (`1.47.2`)

- **Ветка**: `fix/max-and-ota-1.47.2` (отведена от `origin/main`).
- **Бэкенд и MAX-бот (Rust)**: `rust-prototype/` — 100% HTTP API parity с Python (волны 141–145), инициализация и миграции SQLite V1–V13 (`db_init.rs`), кросс-процессный `write_gate` (`write_gate.rs`), фоновые воркеры (`workers.rs`: обслуживание/ретеншен, расписание отчётов с общим `bot_scope`, MQTT-очередь, автозагрузка прошивок), интерактивный MAX-бот (`max_ui.rs` + `max_bot.rs`: полный callback/menu state machine, `POST /answers`, `PUT /messages`, `max_menu_messages`, `bot:{id}` scope, `GET /me`, напоминания `send_reminders`, алерты `queue_temperature_alerts`, webhook/polling, `--run-bot`), полные маршруты MAX API (`max_http.rs`), назначение OTA из комплекта панели (`sensor_write.rs`), production HTTP/HTTPS-сервер (`live_server.rs`, `--serve-live` на портах `8092`/`443` с `tokio-openssl`, живой перезапуск TLS через `/api/tls/apply`, graceful `SIGTERM`, `--healthcheck`), CLI-флаги обновления (`--fetch-firmware`, `--pause-for-update`, `--create-update-backup`).
- **Фронтенд**: `termokontur/static/` и `termokontur/firmware-debug.html` (без изменений, отдаются Rust-сервером через `static_ui.rs`).
- **Деплой и Debian LXC**: `Dockerfile` (включая `termokontur/schema_v1.sql`), `compose.yaml`, `deploy/systemd/termokontur.service` и `deploy/systemd/termokontur-max.service` (запуск через мостовой `scripts/termokontur-run-service`), `scripts/install-debian.sh`, `scripts/termokontur-apply-update` и `tests/native-debian-smoke.sh` переведены на бинарник `termokontur-server` с поддержкой предсобранного `termokontur-server-linux-amd64` + `.sha256` из GitHub Release (`sensors.yml` -> `server-binary`/`publish`), `TERMOKONTUR_PREBUILT_BIN`, `reuse_rust_binary` и плавного двухшагового мостового перехода со старых Python-установок (включая `v1.5.54`).
- **Эталонный Python-код и parity-тесты**: `termokontur/` (используется как эталон для `auth_parity.py`, `http_rooms_parity.py`, `inventory.py`, `migration_inventory.py`).
- **Прошивка ESP32-C3 (C++ / ESP-IDF 5.3.1)**: `firmware/sensor/` (host-тесты в `firmware/sensor/test/`). Усилена шина I2C и драйверы датчиков: `i2c_set_timeout()`, аппаратный glitch-фильтр `i2c_filter_enable()`, программный сброс `0xBA` для AHT20, `recover_i2c` при CRC-ошибках, внутренние pull-up, немедленный откат OTA при ошибках NVS/состояния и сброс GPIO8 перед сном.

## 2. Версионирование

- При **каждом** изменении проекта повышайте версию приложения в `termokontur/__init__.py` (`__version__`) **и** синхронизируйте `rust-prototype/Cargo.toml` + `rust-prototype/Cargo.lock` (`cargo update --offline -w`).
- Используйте SemVer: `PATCH` для совместимых исправлений и улучшений, `MINOR` для новых обратно совместимых возможностей, `MAJOR` для несовместимых изменений.
- В одном PR достаточно одного повышения версии, даже если он меняет несколько файлов. Если целевая ветка уже получила тот же номер, пересчитайте следующую версию перед слиянием.
- Панель и прошивки одного релиза используют `__version__` из `termokontur/__init__.py`. Сборки прошивок считывают эту версию автоматически (`firmware/sensor/version.py`).

## 3. Сборка, тесты и проверка (Linux)

### Системные зависимости
- Rust (`rustc`/`cargo` stable + `clippy`), `pkg-config`, `libssl-dev`, `tzdata`, `fonts-dejavu-core`, Python 3 (`requirements.txt` / `requirements-dev.txt`).

### Проверки Rust (`rust-prototype/`)
- Для промежуточных проверок используйте `cargo check --locked --all-targets` (при наличии `rtk` — `rtk cargo ...` для экономии контекста).
- Перед коммитом прогоните один раз:
  ```bash
  cargo test --locked
  cargo clippy --locked --all-targets -- -D warnings
  cargo build --locked --release
  ```
- Проверка HTTP-паритета и контракта (из `rust-prototype/`):
  ```bash
  python3 auth_parity.py
  TERMOKONTUR_FETCH_FIRMWARE=0 MAX_BOT_TOKEN="" TERMOKONTUR_REMINDERS_ENABLED=0 python3 -u http_rooms_parity.py
  python3 inventory.py > contract.json && python3 migration_inventory.py contract.json && rm contract.json
  ```
  Поле `remaining_endpoints` должно оставаться `[]`.
- Smoke-тест живого сервера и контейнера:
  - `./target/release/termokontur-prototype --serve-live /tmp/test.sqlite3` и `./target/release/termokontur-prototype --healthcheck` (exit `0`).
  - `docker build -t termokontur-rust .` (из корня репозитория).

## 4. Инварианты

- Не меняйте callback payload при косметических правках подписей MAX-бота: это может нарушить уже отправленные кнопки.
- Все мутирующие HTTP-запросы в живом сервере (`POST`/`PUT`/`PATCH`/`DELETE`), воркеры и `/api/backups/restore` (exclusive) должны проходить через `write_gate` (`admission.lock` / `writers.lock`, `503` + `Retry-After: 5` при блокировке).
- `remaining_endpoints` в `migration_inventory.py` должен оставаться пустым (`[]`).

## 5. Следующие задачи

1. **Проверка Docker / systemd на Linux**:
   - Проверить `docker build`, `compose.yaml` (`web`, `max-bot`, `--healthcheck`) и `deploy/systemd/termokontur*.service` (в т.ч. TLS на `443` с `CAP_NET_BIND_SERVICE` и работу `termokontur-max.service`).
   - Проверить `rust-prototype/` под Linux-тулчейном (`cargo test --locked`, `cargo clippy --locked --all-targets -- -D warnings`).
2. **Прошивка ESP32-C3 (`firmware/sensor/`)**:
   - **Не переносить прошивку на Rust**: слоты `ota_0`/`ota_1` ограничены `1.75 МБ` (`partitions.csv`), а код плотно завязан на ESP-IDF (OTA rollback, deep sleep + GPIO wakeup, legacy `driver/i2c.h` как обход бага ESP-IDF 5.3.1, `mbedtls`). Оптимально развивать текущую C++-прошивку.
   - Усиление шины I2C (`i2c_set_timeout()`, `i2c_filter_enable()`, сброс `0xBA` для AHT20, `recover_i2c` при CRC-ошибках, внутренние pull-up) выполнено. При наличии ESP-IDF 5.3.1 прогонять сборку прошивки (`scripts/check-sensor-build.py`) и host-тесты в `firmware/sensor/test/`.
