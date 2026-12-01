#!/bin/bash
# Create the non-superuser login role the engine uses, and the pgvector extension.
# Runs only on first Postgres init (official image /docker-entrypoint-initdb.d).
# Idempotent if re-run as the superuser against an existing volume.
set -euo pipefail

psql -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" --dbname "$POSTGRES_DB" \
  -v pass="$POSTGRES_PASSWORD" <<'SQL'
CREATE EXTENSION IF NOT EXISTS vector;

DO $$
BEGIN
    CREATE ROLE vitral_app LOGIN NOSUPERUSER NOCREATEDB CREATEROLE NOREPLICATION NOBYPASSRLS;
EXCEPTION
    WHEN duplicate_object THEN
        NULL;
END
$$;

ALTER ROLE vitral_app WITH PASSWORD :'pass';

DO $$
BEGIN
    EXECUTE format('GRANT CONNECT, CREATE, TEMPORARY ON DATABASE %I TO vitral_app', current_database());
    EXECUTE format('ALTER DATABASE %I OWNER TO vitral_app', current_database());
END
$$;

ALTER SCHEMA public OWNER TO vitral_app;
GRANT ALL ON SCHEMA public TO vitral_app;
SQL
