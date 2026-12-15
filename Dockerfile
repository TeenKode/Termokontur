FROM rust:1-slim-bookworm AS builder
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config libssl-dev && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY rust-prototype ./rust-prototype
COPY termokontur/schema_v1.sql ./termokontur/schema_v1.sql
RUN cargo build --manifest-path rust-prototype/Cargo.toml --locked --release

FROM debian:bookworm-slim
ENV TERMOKONTUR_DB=/data/termokontur.sqlite3 TERMOKONTUR_FETCH_FIRMWARE=1 TERMOKONTUR_STATIC_DIR=/app/termokontur/static TZDIR=/usr/share/zoneinfo
WORKDIR /app
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates fonts-dejavu-core libssl3 tzdata && rm -rf /var/lib/apt/lists/* && \
    useradd --system --uid 10001 --home-dir /app --shell /usr/sbin/nologin termokontur && \
    mkdir -p /data && chown termokontur:termokontur /data
COPY --from=builder /src/rust-prototype/target/release/termokontur-prototype /usr/local/bin/termokontur-server
COPY termokontur/static ./termokontur/static
COPY termokontur/firmware-debug.html ./termokontur/firmware-debug.html
USER termokontur
EXPOSE 8092 443
CMD ["/usr/local/bin/termokontur-server", "--serve-live"]
