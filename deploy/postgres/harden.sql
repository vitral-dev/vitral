-- Harden this database for SQL readers.
-- The vitral_engine group keeps EXECUTE on the advisory-lock functions
-- and PUBLIC loses it, along with the lo_* functions. Idempotent.
BEGIN;

-- Group without login. If it already exists, its attributes are left unchanged.
DO $$
BEGIN
    CREATE ROLE vitral_engine NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS;
EXCEPTION
    WHEN duplicate_object THEN
        NULL;
END
$$;

GRANT EXECUTE ON FUNCTION
    pg_advisory_lock(bigint),
    pg_advisory_lock(integer, integer),
    pg_advisory_lock_shared(bigint),
    pg_advisory_lock_shared(integer, integer),
    pg_advisory_unlock(bigint),
    pg_advisory_unlock(integer, integer),
    pg_advisory_unlock_shared(bigint),
    pg_advisory_unlock_shared(integer, integer),
    pg_advisory_xact_lock(bigint),
    pg_advisory_xact_lock(integer, integer),
    pg_advisory_xact_lock_shared(bigint),
    pg_advisory_xact_lock_shared(integer, integer),
    pg_try_advisory_lock(bigint),
    pg_try_advisory_lock(integer, integer),
    pg_try_advisory_lock_shared(bigint),
    pg_try_advisory_lock_shared(integer, integer),
    pg_try_advisory_xact_lock(bigint),
    pg_try_advisory_xact_lock(integer, integer),
    pg_try_advisory_xact_lock_shared(bigint),
    pg_try_advisory_xact_lock_shared(integer, integer)
    TO vitral_engine;

-- The database owner inherits the group if it is not already a member.
-- pg_has_role is true for a superuser, so this grant is skipped in that case.
DO $$
DECLARE
    owner_name name;
BEGIN
    SELECT pg_get_userbyid(datdba) INTO owner_name
      FROM pg_database
     WHERE datname = current_database();
    IF NOT pg_has_role(owner_name, 'vitral_engine', 'MEMBER') THEN
        EXECUTE format('GRANT vitral_engine TO %I WITH INHERIT TRUE, SET FALSE', owner_name);
    END IF;
END
$$;

-- GRANT first: this transaction must not leave the engine without its locks.
-- lo_* is revoked and is not granted to the group.
REVOKE EXECUTE ON FUNCTION
    pg_advisory_lock(bigint),
    pg_advisory_lock(integer, integer),
    pg_advisory_lock_shared(bigint),
    pg_advisory_lock_shared(integer, integer),
    pg_advisory_unlock(bigint),
    pg_advisory_unlock(integer, integer),
    pg_advisory_unlock_shared(bigint),
    pg_advisory_unlock_shared(integer, integer),
    pg_advisory_xact_lock(bigint),
    pg_advisory_xact_lock(integer, integer),
    pg_advisory_xact_lock_shared(bigint),
    pg_advisory_xact_lock_shared(integer, integer),
    pg_try_advisory_lock(bigint),
    pg_try_advisory_lock(integer, integer),
    pg_try_advisory_lock_shared(bigint),
    pg_try_advisory_lock_shared(integer, integer),
    pg_try_advisory_xact_lock(bigint),
    pg_try_advisory_xact_lock(integer, integer),
    pg_try_advisory_xact_lock_shared(bigint),
    pg_try_advisory_xact_lock_shared(integer, integer),
    lo_create(oid),
    lo_creat(integer),
    lo_from_bytea(oid, bytea),
    lo_import(text),
    lo_import(text, oid)
    FROM PUBLIC;

COMMIT;
