# Vitral engine image: the binary and the Postgres 17 client (pg_dump/pg_restore for
# `vitral backup`). Scenes are not included: each deployment mounts them at /app/scenes or builds
# its own image on top of this one (see docs/operations/deployment.md).

ARG RUST_VERSION=1.97
ARG DEBIAN=bookworm

FROM rust:${RUST_VERSION}-${DEBIAN} AS build
# cargo/rustc threads. Defaults to 2 so it does not hog a shared machine. On your own
# machine: --build-arg CARGO_BUILD_JOBS=8.
ARG CARGO_BUILD_JOBS=2
WORKDIR /src
# Only what the binary build needs. `schema.sql` and `runner/worker.mjs` are pulled in with include_str!.
COPY Cargo.toml Cargo.lock schema.sql ./
COPY src ./src
COPY runner ./runner
# rusty_v8 downloads its prebuilt library from GitHub during the build.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin vitral \
    && cp target/release/vitral /usr/local/bin/vitral

FROM debian:${DEBIAN}-slim
ARG DEBIAN
# Debian ships client 15; backups need 17 or newer, from the PostgreSQL repository.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl libssl3 tini \
    && install -d /usr/share/postgresql-common/pgdg \
    && curl -fsSL -o /usr/share/postgresql-common/pgdg/apt.postgresql.org.asc \
         https://www.postgresql.org/media/keys/ACCC4CF8.asc \
    && echo "deb [signed-by=/usr/share/postgresql-common/pgdg/apt.postgresql.org.asc] https://apt.postgresql.org/pub/repos/apt ${DEBIAN}-pgdg main" \
         > /etc/apt/sources.list.d/pgdg.list \
    && apt-get update \
    && apt-get install -y --no-install-recommends postgresql-client-17 \
    && rm -rf /var/lib/apt/lists/*

RUN useradd --system --uid 10001 --home-dir /app --shell /usr/sbin/nologin vitral \
    && mkdir -p /app/scenes /data/files /data/backups \
    && chown -R vitral:vitral /app /data

COPY --from=build /usr/local/bin/vitral /usr/local/bin/vitral

WORKDIR /app
USER vitral
ENV PORT=8787 \
    VITRAL_BIND=0.0.0.0 \
    SCENES_DIR=/app/scenes \
    FILE_ROOT=/data/files \
    VITRAL_BACKUP_DIR=/data/backups \
    VITRAL_PG_DUMP=/usr/lib/postgresql/17/bin/pg_dump \
    VITRAL_PG_RESTORE=/usr/lib/postgresql/17/bin/pg_restore
EXPOSE 8787

# /health returns 200 with a database and 503 without one or while shutting down.
# Startup creates or rebuilds indexes, which takes a while on a large database.
HEALTHCHECK --interval=10s --timeout=3s --start-period=120s --retries=3 \
    CMD curl -fsS "http://127.0.0.1:${PORT}/health" > /dev/null || exit 1

# tini forwards SIGTERM to the engine, which shuts down in order (VITRAL_SHUTDOWN_SECS).
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/vitral"]
