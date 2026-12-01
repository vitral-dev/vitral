# Test fixtures

The PEM files under `auth/` and `sqldoor/` are throwaway test keys, plus a
self-signed certificate for `localhost` under `sqldoor/`. They are test-only
and are not secrets. Do not use them outside these tests.

The dummy passwords in `auth_import/better_auth_scrypt.json` are also test-only,
not real credentials.
