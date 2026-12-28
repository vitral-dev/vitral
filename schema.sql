create table if not exists documents (
  table_name text not null,
  id text not null,
  tenant_id text not null,
  data jsonb not null,
  version bigint not null,
  primary key (table_name, id)
);

create index if not exists documents_tenant on documents (table_name, tenant_id);

create table if not exists commits (
  num bigserial primary key,
  at timestamptz not null default now(),
  changed jsonb not null
);

-- Tenants that each commit changes: per-tenant validation only looks at its own.
alter table commits add column if not exists tenants text[] not null default '{}';

-- No global lock in the mutation (see src/sequence.rs): the mutation inserts its commit without
-- a number (`num` NULL) with its own `id` and its transaction xid, and a sequence step
-- numbers it after it has committed. `xid` is used for validation: a commit is later than a mutation's
-- snapshot if its transaction was not visible in that snapshot.
alter table commits add column if not exists id bigserial;
alter table commits add column if not exists xid xid8 not null default pg_current_xact_id();
do $$
begin
  if exists (select 1 from pg_constraint where conrelid = 'commits'::regclass and contype = 'p'
             and conname = 'commits_pkey'
             and conkey = array[(select attnum from pg_attribute where attrelid = 'commits'::regclass and attname = 'num')]) then
    alter table commits drop constraint commits_pkey;
    alter table commits add constraint commits_pkey primary key (id);
  end if;
end $$;
alter table commits alter column num drop not null;
alter table commits alter column num drop default;
create unique index if not exists commits_num on commits (num);
create index if not exists commits_unsequenced on commits (id) where num is null;
create index if not exists commits_xid on commits (xid);

-- Where a commit came from (`engine`, or `ext` for a write captured by the opt-in external-writes
-- triggers; see docs/operations/external-writes.md) and whether it touches a whole table or every
-- tenant (`wide`): tenant-scoped queries must not skip those, so they test `wide OR tenants && ...`.
alter table commits add column if not exists origin text not null default 'engine';
alter table commits add column if not exists wide boolean not null default false;

create table if not exists jobs (
  id uuid primary key,
  name text not null,
  args jsonb not null,
  idempotency_key text,
  run_at timestamptz not null,
  status text not null check (status in ('pending', 'running', 'done', 'failed')),
  attempts int not null default 0,
  locked_at timestamptz,
  locked_by text,
  last_error text
);

create index if not exists jobs_due on jobs (status, run_at);

create table if not exists files (
  id text primary key,
  tenant_id text not null,
  status text not null check (status in ('pending', 'ready', 'deleted')),
  content_type text not null,
  byte_size bigint,
  sha256 text,
  path text,
  token_hash text,
  created_at timestamptz not null default now()
);

create index if not exists files_tenant on files (tenant_id, status);

create table if not exists search_index (
  table_name text not null,
  id text not null,
  tenant_id text not null,
  field text not null,
  tsv tsvector not null,
  primary key (table_name, id, field)
);

create index if not exists search_index_tsv on search_index using gin (tsv);
create index if not exists search_index_tenant on search_index (table_name, tenant_id, field);
-- Projection of the `searchIndex` `filterFields` (src/search.rs `filter_projection`). Without
-- `filterFields` it stays '{}'. With a constant default, ADD COLUMN does not rewrite the table.
alter table search_index add column if not exists filter jsonb not null default '{}';

create table if not exists effects (
  key text primary key,
  kind text not null check (kind in ('fetch', 'mutation')),
  result jsonb not null,
  at timestamptz not null default now()
);

-- An action step: job_key is its idempotencyKey and step is its number.
-- retry marks a 429/5xx, which is cleared if the action fails and there is no later step.
-- Rows from before these columns have a null job_key: forget_retriable does not delete them and
-- retention (VITRAL_EFFECTS_RETENTION_DAYS) ties them to their job by the key.
alter table effects add column if not exists job_key text;
alter table effects add column if not exists step bigint;
alter table effects add column if not exists retry boolean not null default false;

-- HTTP API keys. This is not a document table: the scene does not read it.
-- `project` is this deployment's database (one process, one project). There is no multitenancy.
create table if not exists api_keys (
  id text primary key,
  project text not null default current_database(),
  name text not null,
  prefix text not null,
  key_hash text not null unique,
  created_at timestamptz not null default now(),
  revoked_at timestamptz,
  last_used_at timestamptz
);

-- Server secrets (e.g. file URL signing). Created by `db::apply_schema`.
create table if not exists server_secrets (
  name text primary key,
  value text not null
);

-- Scoped key: it only works for that tenant (`ctx.auth.requireMember`).
alter table api_keys add column if not exists tenant_id text;

create unique index if not exists api_keys_active_name
  on api_keys (project, name)
  where revoked_at is null;

-- Data-browser keys (`vak_`). This is not `api_keys`: a `vak_` does not authenticate
-- the HTTP API and a `vtk_` does not open `/admin/data`. The scene does not read it. The plaintext is not
-- stored: only the SHA-256 and a short prefix. `scopes` is exactly one of
-- `data:read`, `data:write`, or `auth:admin`. Revocation sets `revoked_at` and the next request sees it.
create table if not exists admin_keys (
  id text primary key,
  name text not null,
  scopes text[] not null,
  prefix text not null,
  key_hash text not null unique,
  created_at timestamptz not null default now(),
  revoked_at timestamptz,
  constraint admin_keys_scopes_ok check (
    cardinality(scopes) = 1
    and scopes[1] in ('data:read', 'data:write', 'auth:admin')
  )
);

create unique index if not exists admin_keys_active_name
  on admin_keys (name)
  where revoked_at is null;

-- Data-browser audit. One row per operation, in the same
-- transaction as the write. `fields` stores field names, never values.
-- `commit` is commits.id. The public number is assigned by the sequencer afterwards.
-- `actor` is the X-Vitral-Actor header, unverified. 90-day retention in the
-- hourly sweep (src/subscribe.rs).
create table if not exists admin_audit (
  id text primary key,
  at timestamptz not null default now(),
  key_kind text not null,
  key_id text,
  key_name text,
  actor text,
  action text not null,
  table_name text not null,
  doc_id text not null,
  tenant_id text,
  version_before bigint,
  version_after bigint,
  commit bigint not null,
  fields text[] not null,
  undo_of text,
  constraint admin_audit_key_kind_ok check (key_kind in ('admin_token', 'vak')),
  constraint admin_audit_action_ok check (action in ('insert', 'patch', 'replace', 'delete'))
);

create index if not exists admin_audit_at_id
  on admin_audit (at desc, id desc);

create index if not exists admin_audit_table_doc
  on admin_audit (table_name, doc_id, at desc, id desc);

-- Indexes on tables that may already have data are created with CONCURRENTLY
-- from `db::apply_schema` (CONCURRENT_INDEXES), not here.


-- Indexes declared by the scene (`index(table, name, fields)`). The key is the values
-- encoded in byte order plus the id (src/indexes.rs).
create table if not exists index_defs (
  table_name text not null,
  index_name text not null,
  fields jsonb not null,
  primary key (table_name, index_name)
);

-- Batch build (src/indexes.rs): `ready` is false while entries are filled and
-- `build_cursor` holds the last id done. Rows from before are already ready.
alter table index_defs add column if not exists ready boolean not null default true;
alter table index_defs add column if not exists build_cursor text;

create table if not exists index_entries (
  table_name text not null,
  index_name text not null,
  key bytea not null,
  doc_id text not null,
  primary key (table_name, index_name, key)
);

create index if not exists index_entries_doc on index_entries (table_name, index_name, doc_id);

-- `cronJobs()`: the next slot of each cron (src/crons.rs).
create table if not exists crons (
  name text primary key,
  schedule jsonb not null,
  fn text not null,
  args jsonb not null,
  next_run timestamptz not null
);

-- A cron slot is entered into `jobs` only once, even if two replicas see it as due.
create unique index if not exists jobs_cron_key on jobs (idempotency_key)
  where idempotency_key like 'cron:%';

-- `vitral migrate run`: how far each migration has got.
create table if not exists migrations (
  name text primary key,
  cursor text,
  processed bigint not null default 0,
  changed bigint not null default 0,
  done boolean not null default false,
  updated_at timestamptz not null default now()
);

-- Backfill of `searchIndex` and `vectorIndex` per field (src/search.rs): how far it has got and whether
-- it finished. With `done`, a startup with no changes does not walk the documents again.
create table if not exists search_backfills (
  kind text not null check (kind in ('search', 'vector')),
  table_name text not null,
  field text not null,
  cursor text,
  done boolean not null default false,
  primary key (kind, table_name, field)
);
-- `language` of the `searchIndex` the backfill is using or finished with. NULL is `spanish`: a
-- deployment from before, without `language`, does not walk anything again.
alter table search_backfills add column if not exists language text;
-- `filterFields` (sorted) the backfill is using or finished with. NULL is the same as none:
-- a deployment from before, without `filterFields`, does not walk anything again.
alter table search_backfills add column if not exists filter_fields jsonb;

-- Cron slots (key cron:...): workers claim them before the general queue.
create index if not exists jobs_cron_due on jobs (run_at)
  where status = 'pending' and idempotency_key like 'cron:%';

-- Scene `process.env` (src/envvars.rs): value encrypted with VITRAL_MASTER_KEY
-- (ChaCha20-Poly1305, the name as associated data). This is not a document table.
create table if not exists env_vars (
  name text primary key,
  nonce bytea not null,
  value bytea not null,
  updated_at timestamptz not null default now()
);

-- Increments with each env_vars change: replicas compare it to know whether to reread.
create table if not exists env_version (
  id boolean primary key default true check (id),
  v bigint not null default 0
);

-- Scheduled backup slots (src/backup.rs): one replica per slot.
create table if not exists backup_runs (
  slot timestamptz primary key,
  status text not null,
  name text,
  error text,
  started_at timestamptz not null default now(),
  heartbeat_at timestamptz not null default now(),
  finished_at timestamptz
);

-- Function console.* (`src/logs.rs`). One row per line, and `exec_id` groups those of one
-- call. Pruning (retention and row cap) runs in the engine.
create table if not exists function_logs (
    id bigserial primary key,
    ts timestamptz not null,
    exec_id text not null,
    function text not null,
    kind text not null,
    tenant text,
    level text not null,
    message text not null,
    ok boolean not null,
    -- Time of the INSERT (not of the call): `follow` only advances through settled rows.
    inserted_at timestamptz not null default now()
);
alter table function_logs add column if not exists inserted_at timestamptz not null default now();
create index if not exists function_logs_ts on function_logs (ts);
create index if not exists function_logs_function on function_logs (function, id);
create index if not exists function_logs_tenant on function_logs (tenant, id);

-- Fingerprint of the last applied schema (src/db.rs `apply_schema`): if it matches the binary's,
-- startup runs no schema statements.
create table if not exists schema_state (
  name text primary key,
  hash text not null,
  applied_at timestamptz not null default now()
);

-- Progress of `vitral import` (src/transfer.rs): written with each batch, deleted when finished.
create table if not exists import_progress (
  key text primary key,
  table_idx int not null,
  phase text not null,
  line bigint not null default 0,
  after_id text not null default '',
  updated_at timestamptz not null default now()
);

-- Idempotency key of a client mutation (src/idempotency.rs).
-- This is not a document table: the scene does not read it. It lives
-- VITRAL_MUTATION_KEY_TTL_HOURS (24 h, cap 24, because commits are pruned at 24 h).
create table if not exists mutation_keys (
    tenant text not null,
    principal text not null,
    key text not null,
    fn text not null,
    args_hash text not null,
    result jsonb not null,
    commit_num bigint,
    commit_id bigint,
    at timestamptz not null default now(),
    primary key (tenant, principal, key)
);
create index if not exists mutation_keys_at on mutation_keys (at);

-- Postgres roles that read the read-only views (src/sqlread.rs, `vitral sql readers`).
-- `tenants` null: every tenant. This is not a document table: the scene does not read it.
-- `allowed_ips`: networks from which the SQL door (src/sqldoor.rs) lets it in (empty: none).
create table if not exists sql_readers (
  role_name text primary key,
  tenants text[],
  allowed_ips text[] not null default '{}',
  created_at timestamptz not null default now()
);

-- _auth area (Vitral Auth). Engine tables, not documents. The scene does not name them:
-- a name that starts with `_auth` or that is exactly one of these (and the future names
-- in src/auth_area.rs) is reserved. Secrets only as a hash or ciphertext.
-- `pg_dump` includes them. `vitral export` does not, and fails if `documents` has rows with one
-- of those names. See docs/operations/auth-area.md.
--
-- `create table if not exists` does not add columns or checks to a table that was already there
-- (an older database already deployed). The `alter` and `do` below close that gap. Checks
-- are named so they can be extended in v1.1 with a stable `drop/add constraint`.

-- Session. `id` is the sid. `revoked_at` null = active.
-- `device` is a coarse summary (`Chrome on macOS`), never a User-Agent or an address. Null on a
-- session from before the column. `last_seen_at` moves at most once per 5 minutes and session
-- (src/auth_session.rs). Revoking clears both, and the hourly sweep clears them once it expires.
create table if not exists auth_sessions (
  id text primary key,
  user_id text not null,
  created_at timestamptz not null default now(),
  expires_at timestamptz not null,
  revoked_at timestamptz,
  device text,
  last_seen_at timestamptz
);
alter table auth_sessions add column if not exists device text;
alter table auth_sessions add column if not exists last_seen_at timestamptz;
create index if not exists auth_sessions_user on auth_sessions (user_id);
create index if not exists auth_sessions_expires on auth_sessions (expires_at);
-- The rows the device sweep still has to clear.
create index if not exists auth_sessions_device_expires on auth_sessions (expires_at) where last_seen_at is not null;

-- Refresh. The plaintext token is not stored: only the SHA-256.
-- State issued | redeemed | spent | dropped. `redeemed_at` opens the grace window.
-- `successor_hash` is the same successor during that grace window.
-- `last_used` is the inactivity clock: it is updated when a refresh is presented.
create table if not exists auth_refresh_tokens (
  token_hash text primary key,
  session_id text not null,
  state text not null,
  created_at timestamptz not null default now(),
  redeemed_at timestamptz,
  successor_hash text,
  last_used timestamptz not null default now(),
  constraint auth_refresh_tokens_state_ok check (state in ('issued', 'redeemed', 'spent', 'dropped'))
);
create index if not exists auth_refresh_tokens_session on auth_refresh_tokens (session_id);
create index if not exists auth_refresh_tokens_issued on auth_refresh_tokens (session_id) where state = 'issued';
alter table auth_refresh_tokens add column if not exists last_used timestamptz not null default now();
create index if not exists auth_refresh_tokens_session_last_used on auth_refresh_tokens (session_id, last_used);

-- Password in PHC form (argon2id or imported scrypt). Never the plaintext.
create table if not exists auth_passwords (
  user_id text primary key,
  phc text not null,
  updated_at timestamptz not null default now()
);

-- Verified email. The address is stored in lowercase so it can be looked up at sign-in. It is not a secret.
-- An older database that already had uppercase does not start until that is fixed. The table is created empty.
create table if not exists auth_verified_emails (
  email text primary key,
  user_id text not null,
  verified_at timestamptz not null default now(),
  constraint auth_verified_emails_email_lower check (email = lower(email))
);
create index if not exists auth_verified_emails_user on auth_verified_emails (user_id);

-- Email challenge (verify, recovery, magic, or otp). The code and the browser
-- secret are hashes. Lookup is by `id` + `browser_secret_hash`.
-- `email_code_hash` is not unique: a short code collides over the life of
-- the table. `kind` is extended with a named drop/add of the check (below).
create table if not exists auth_challenges (
  id text primary key,
  kind text not null,
  email text not null,
  user_id text,
  email_code_hash text not null,
  browser_secret_hash text not null,
  created_at timestamptz not null default now(),
  expires_at timestamptz not null,
  consumed_at timestamptz,
  -- argon2id PHC until verify confirms. Null on recovery, magic, and otp. An already
  -- an older database may not have the column: the ALTER below adds it, nullable.
  phc text,
  constraint auth_challenges_kind_ok check (kind in ('verify_email', 'recovery', 'magic', 'otp')),
  constraint auth_challenges_email_lower check (email = lower(email))
);
create index if not exists auth_challenges_open on auth_challenges (email) where consumed_at is null;
alter table auth_challenges add column if not exists phc text;

-- Native issuer. A single row (`id` true), the same pattern as `env_version`.
-- Inserted once with ON CONFLICT DO NOTHING (like `files_url`). It does not change
-- with a custom domain. It cannot contain `|`: tokenIdentifier is `<iss>|<sub>`.
-- Native auth rejects it at startup if it collides with a `providers[].issuer`.
create table if not exists auth_issuer (
  id boolean primary key default true check (id),
  issuer text not null,
  constraint auth_issuer_nonempty check (length(issuer) > 0),
  constraint auth_issuer_no_pipe check (position('|' in issuer) = 0)
);

-- ES256 signing key. The private key is encrypted with VITRAL_MASTER_KEY
-- (ChaCha20-Poly1305). `private_key_nonce` is the nonce and the AAD is the `kid`.
-- It is not stored in `server_secrets` or in the JWKS. `retired_at` null = current.
-- The previous one is published in the JWKS during the overlap (access lifetime + leeway + JWKS TTL).
create table if not exists auth_signing_keys (
  kid text primary key,
  public_jwk jsonb not null,
  private_key_ciphertext bytea not null,
  private_key_nonce bytea not null,
  created_at timestamptz not null default now(),
  retired_at timestamptz
);
create index if not exists auth_signing_keys_created on auth_signing_keys (created_at desc);
-- An older database does not have the nonce. The empty default only fills those
-- rows (they are not native keys). New keys always carry it.
alter table auth_signing_keys add column if not exists private_key_nonce bytea not null default '\x'::bytea;
alter table auth_signing_keys alter column private_key_nonce drop default;

-- One counter per (scope, subject). The subject is an id or an IP, never a code or a password.
create table if not exists auth_rate_limits (
  scope text not null,
  subject_kind text not null,
  subject text not null,
  count integer not null,
  window_start timestamptz not null,
  primary key (scope, subject_kind, subject),
  constraint auth_rate_limits_subject_kind_ok check (subject_kind in ('ip', 'account'))
);
create index if not exists auth_rate_limits_window on auth_rate_limits (window_start);

-- Auth audit. Append-only by convention (no trigger in the original schema). `meta` does not carry secrets.
create table if not exists auth_audit (
  id bigserial primary key,
  at timestamptz not null default now(),
  event text not null,
  user_id text,
  session_id text,
  meta jsonb not null default '{}'::jsonb,
  constraint auth_audit_event_ok check (event in (
    'sign_in_success', 'sign_in_failure', 'password_change',
    'factor_add', 'factor_remove', 'revocation', 'key_rotation',
    'admin_action', 'import'
  ))
);
create index if not exists auth_audit_at on auth_audit (at);
create index if not exists auth_audit_user on auth_audit (user_id, at desc);

-- Per-user flag. It does not live in `auth_passwords`: a later method may not have that row.
-- The absence of a row means enabled. Password sign-up does not insert it when creating the user. Auth admin
-- writes it: `POST /admin/auth/users/{id}/disable` and `/enable`, and import (`imported_at`).
-- `disabled_at` null also counts as enabled.
create table if not exists auth_users (
  user_id text primary key,
  disabled_at timestamptz
);
alter table auth_users add column if not exists imported_at timestamptz;

-- An account from a provider (Google, GitHub or Claude) linked to an app user_id.
-- There are no access-token or refresh-token columns: the exchange is not stored.
create table if not exists auth_accounts (
  provider text not null,
  provider_account_id text not null,
  user_id text not null,
  created_at timestamptz not null default now(),
  primary key (provider, provider_account_id),
  constraint auth_accounts_provider_ok check (provider in ('google', 'github', 'claude')),
  constraint auth_accounts_account_nonempty check (length(provider_account_id) > 0),
  constraint auth_accounts_user_nonempty check (length(user_id) > 0)
);
create index if not exists auth_accounts_user on auth_accounts (user_id);

-- In-flight authorization. `state`, the PKCE verifier, and the nonce are stored only
-- as SHA-256 (hex). Several rows can be open at once: there is not just one
-- per browser. The hourly sweep deletes expired ones (10 min from creation).
create table if not exists auth_oauth_requests (
  state_hash text primary key,
  provider text not null,
  verifier_hash text not null,
  nonce_hash text not null,
  created_at timestamptz not null default now(),
  expires_at timestamptz not null,
  constraint auth_oauth_requests_provider_ok check (provider in ('google', 'github', 'claude'))
);
create index if not exists auth_oauth_requests_expires on auth_oauth_requests (expires_at);

-- TOTP factor. One row per user: `pending` or `active`. The secret is ciphertext
-- (ChaCha20-Poly1305, AAD `totp:{user_id}`). A new enrollment only replaces `pending`.
create table if not exists auth_totp (
  user_id text primary key,
  status text not null,
  secret_ciphertext bytea not null,
  secret_nonce bytea not null,
  last_used_counter bigint,
  created_at timestamptz not null default now(),
  confirmed_at timestamptz,
  expires_at timestamptz,
  constraint auth_totp_status_ok check (status in ('pending', 'active')),
  constraint auth_totp_nonce_len check (octet_length(secret_nonce) = 12),
  constraint auth_totp_counter_ok check (last_used_counter is null or last_used_counter >= 0),
  constraint auth_totp_user_nonempty check (length(user_id) > 0)
);
create index if not exists auth_totp_pending_expires on auth_totp (expires_at) where status = 'pending';

-- Backup codes. Only the SHA-256. `used_at` is null until first use.
create table if not exists auth_backup_codes (
  user_id text not null,
  code_hash text not null,
  used_at timestamptz,
  created_at timestamptz not null default now(),
  primary key (user_id, code_hash),
  constraint auth_backup_codes_hash_len check (length(code_hash) = 64),
  constraint auth_backup_codes_user_nonempty check (length(user_id) > 0)
);

-- Short challenge after the first factor, when a TOTP is already active.
-- The token is stored only as SHA-256. It does not use ON CONFLICT.
create table if not exists auth_mfa_challenges (
  id text primary key,
  user_id text not null,
  token_hash text not null,
  factor text not null,
  profile jsonb not null default '{}'::jsonb,
  created_at timestamptz not null default now(),
  expires_at timestamptz not null,
  consumed_at timestamptz,
  constraint auth_mfa_challenges_factor_ok check (factor in ('password', 'google', 'github', 'claude', 'magic', 'otp', 'passkey')),
  constraint auth_mfa_challenges_hash_len check (length(token_hash) = 64),
  constraint auth_mfa_challenges_user_nonempty check (length(user_id) > 0)
);
create index if not exists auth_mfa_challenges_expires on auth_mfa_challenges (expires_at);

-- Passkeys. `credential_id` is unique across the deployment. The
-- attestation statement: `public_key` is the webauthn-rs passkey without attestation.
-- `counter` is the source of truth and is compared under FOR UPDATE.
create table if not exists auth_passkeys (
  id text primary key,
  user_id text not null,
  credential_id bytea not null unique,
  public_key jsonb not null,
  counter bigint not null,
  transports text[] not null default '{}',
  name text not null,
  rp_id text not null,
  created_at timestamptz not null default now(),
  constraint auth_passkeys_counter_ok check (counter >= 0),
  constraint auth_passkeys_user_nonempty check (length(user_id) > 0),
  constraint auth_passkeys_name_len check (length(name) between 1 and 64),
  constraint auth_passkeys_rp_nonempty check (length(rp_id) > 0),
  constraint auth_passkeys_cred_nonempty check (octet_length(credential_id) > 0)
);
create index if not exists auth_passkeys_user on auth_passkeys (user_id);

-- WebAuthn ceremony. State lives here and the client only receives the id.
-- `user_id` is null on a start with no session. It does not use ON CONFLICT.
create table if not exists auth_passkey_challenges (
  id text primary key,
  user_id text,
  kind text not null,
  state jsonb not null,
  expires_at timestamptz not null,
  consumed_at timestamptz,
  constraint auth_passkey_challenges_kind_ok check (kind in ('register', 'authenticate', 'step_up')),
  constraint auth_passkey_challenges_user_ok check (user_id is null or length(user_id) > 0)
);
-- The sweep deletes by `expires_at`, whether consumed or not. If the index is still
-- partial (`indpred`), it is dropped: `create index if not exists` does not replace it.
do $$
begin
  if exists (
    select 1
    from pg_index i
    join pg_class c on c.oid = i.indexrelid
    join pg_namespace n on n.oid = c.relnamespace
    where n.nspname = current_schema()
      and c.relname = 'auth_passkey_challenges_expires'
      and i.indpred is not null
  ) then
    drop index auth_passkey_challenges_expires;
  end if;
end $$;
create index if not exists auth_passkey_challenges_expires
  on auth_passkey_challenges (expires_at);

-- Names the checks an older database left anonymous (`table_column_check`) and adds any that are missing.
-- If `auth_challenges_code` was unique, it is lowered to a non-unique partial index.
do $$
begin
  if exists (
    select 1
    from pg_index i
    join pg_class c on c.oid = i.indexrelid
    join pg_namespace n on n.oid = c.relnamespace
    where n.nspname = current_schema()
      and c.relname = 'auth_challenges_code'
      and i.indisunique
  ) then
    drop index auth_challenges_code;
  end if;

  -- DROP requires ACCESS EXCLUSIVE. Only if the anonymous check exists: otherwise the table is not touched.
  if exists (
    select 1 from pg_constraint
    where conname = 'auth_refresh_tokens_state_check'
      and conrelid = 'auth_refresh_tokens'::regclass
  ) then
    alter table auth_refresh_tokens drop constraint if exists auth_refresh_tokens_state_check;
  end if;
  if exists (
    select 1 from pg_constraint
    where conname = 'auth_challenges_kind_check'
      and conrelid = 'auth_challenges'::regclass
  ) then
    alter table auth_challenges drop constraint if exists auth_challenges_kind_check;
  end if;
  if exists (
    select 1 from pg_constraint
    where conname = 'auth_rate_limits_subject_kind_check'
      and conrelid = 'auth_rate_limits'::regclass
  ) then
    alter table auth_rate_limits drop constraint if exists auth_rate_limits_subject_kind_check;
  end if;
  if exists (
    select 1 from pg_constraint
    where conname = 'auth_audit_event_check'
      and conrelid = 'auth_audit'::regclass
  ) then
    alter table auth_audit drop constraint if exists auth_audit_event_check;
  end if;

  if not exists (
    select 1 from pg_constraint
    where conname = 'auth_refresh_tokens_state_ok'
      and conrelid = 'auth_refresh_tokens'::regclass
  ) then
    alter table auth_refresh_tokens
      add constraint auth_refresh_tokens_state_ok
      check (state in ('issued', 'redeemed', 'spent', 'dropped'));
  end if;
  if not exists (
    select 1 from pg_constraint
    where conname = 'auth_verified_emails_email_lower'
      and conrelid = 'auth_verified_emails'::regclass
  ) then
    alter table auth_verified_emails
      add constraint auth_verified_emails_email_lower
      check (email = lower(email));
  end if;
  -- v1.1 extends kind (magic, otp). A database created before those kinds already has the check without those values:
  -- it is dropped and recreated with the same name. DROP requires ACCESS EXCLUSIVE
  -- only when the old definition is still in place.
  if exists (
    select 1 from pg_constraint
    where conname = 'auth_challenges_kind_ok'
      and conrelid = 'auth_challenges'::regclass
      and pg_get_constraintdef(oid) not like '%magic%'
  ) then
    alter table auth_challenges drop constraint auth_challenges_kind_ok;
  end if;
  if not exists (
    select 1 from pg_constraint
    where conname = 'auth_challenges_kind_ok'
      and conrelid = 'auth_challenges'::regclass
  ) then
    alter table auth_challenges
      add constraint auth_challenges_kind_ok
      check (kind in ('verify_email', 'recovery', 'magic', 'otp'));
  end if;
  if not exists (
    select 1 from pg_constraint
    where conname = 'auth_challenges_email_lower'
      and conrelid = 'auth_challenges'::regclass
  ) then
    alter table auth_challenges
      add constraint auth_challenges_email_lower
      check (email = lower(email));
  end if;
  if not exists (
    select 1 from pg_constraint
    where conname = 'auth_rate_limits_subject_kind_ok'
      and conrelid = 'auth_rate_limits'::regclass
  ) then
    alter table auth_rate_limits
      add constraint auth_rate_limits_subject_kind_ok
      check (subject_kind in ('ip', 'account'));
  end if;
  if not exists (
    select 1 from pg_constraint
    where conname = 'auth_audit_event_ok'
      and conrelid = 'auth_audit'::regclass
  ) then
    alter table auth_audit
      add constraint auth_audit_event_ok
      check (event in (
        'sign_in_success', 'sign_in_failure', 'password_change',
        'factor_add', 'factor_remove', 'revocation', 'key_rotation',
        'admin_action', 'import'
      ));
  end if;
  if not exists (
    select 1 from pg_constraint
    where conname = 'auth_issuer_no_pipe'
      and conrelid = 'auth_issuer'::regclass
  ) then
    alter table auth_issuer
      add constraint auth_issuer_no_pipe
      check (position('|' in issuer) = 0);
  end if;
  if not exists (
    select 1 from pg_constraint
    where conname = 'auth_issuer_nonempty'
      and conrelid = 'auth_issuer'::regclass
  ) then
    alter table auth_issuer
      add constraint auth_issuer_nonempty
      check (length(issuer) > 0);
  end if;
  -- Claude is added to the OAuth providers. DROP requires ACCESS EXCLUSIVE only when the old
  -- definition is still in place. `auth_accounts` goes before `auth_mfa_challenges`: a sign-in
  -- with TOTP locks them in that order, and the opposite one could deadlock with it.
  if exists (
    select 1 from pg_constraint
    where conname = 'auth_accounts_provider_ok'
      and conrelid = 'auth_accounts'::regclass
      and pg_get_constraintdef(oid) not like '%claude%'
  ) then
    alter table auth_accounts drop constraint auth_accounts_provider_ok;
  end if;
  if not exists (
    select 1 from pg_constraint
    where conname = 'auth_accounts_provider_ok'
      and conrelid = 'auth_accounts'::regclass
  ) then
    alter table auth_accounts
      add constraint auth_accounts_provider_ok
      check (provider in ('google', 'github', 'claude'));
  end if;
  if exists (
    select 1 from pg_constraint
    where conname = 'auth_oauth_requests_provider_ok'
      and conrelid = 'auth_oauth_requests'::regclass
      and pg_get_constraintdef(oid) not like '%claude%'
  ) then
    alter table auth_oauth_requests drop constraint auth_oauth_requests_provider_ok;
  end if;
  if not exists (
    select 1 from pg_constraint
    where conname = 'auth_oauth_requests_provider_ok'
      and conrelid = 'auth_oauth_requests'::regclass
  ) then
    alter table auth_oauth_requests
      add constraint auth_oauth_requests_provider_ok
      check (provider in ('google', 'github', 'claude'));
  end if;
  -- Passkeys and Claude may be the first factor of the MFA challenge. Same pattern. A definition
  -- from before passkeys does not name `claude` either, so one condition covers both.
  if exists (
    select 1 from pg_constraint
    where conname = 'auth_mfa_challenges_factor_ok'
      and conrelid = 'auth_mfa_challenges'::regclass
      and pg_get_constraintdef(oid) not like '%claude%'
  ) then
    alter table auth_mfa_challenges drop constraint auth_mfa_challenges_factor_ok;
  end if;
  if not exists (
    select 1 from pg_constraint
    where conname = 'auth_mfa_challenges_factor_ok'
      and conrelid = 'auth_mfa_challenges'::regclass
  ) then
    alter table auth_mfa_challenges
      add constraint auth_mfa_challenges_factor_ok
      check (factor in ('password', 'google', 'github', 'claude', 'magic', 'otp', 'passkey'));
  end if;
  -- The `auth:admin` scope is added. Same pattern: DROP requires ACCESS EXCLUSIVE
  -- only when the old definition is still in place.
  if exists (
    select 1 from pg_constraint
    where conname = 'admin_keys_scopes_ok'
      and conrelid = 'admin_keys'::regclass
      and pg_get_constraintdef(oid) not like '%auth:admin%'
  ) then
    alter table admin_keys drop constraint admin_keys_scopes_ok;
  end if;
  if not exists (
    select 1 from pg_constraint
    where conname = 'admin_keys_scopes_ok'
      and conrelid = 'admin_keys'::regclass
  ) then
    alter table admin_keys
      add constraint admin_keys_scopes_ok
      check (cardinality(scopes) = 1 and scopes[1] in ('data:read', 'data:write', 'auth:admin'));
  end if;
end $$;

create index if not exists auth_challenges_code
  on auth_challenges (email_code_hash)
  where consumed_at is null;
-- The hourly sweep deletes expired, unconsumed challenges (any kind).
create index if not exists auth_challenges_expires
  on auth_challenges (expires_at)
  where consumed_at is null;

-- Scene bundles pushed with `POST /admin/deploy` (src/deploy.rs, development only). A push-mode
-- engine (`VITRAL_SCENES_SOURCE=push`) boots from the row with the highest id. Only bundles that
-- passed validation and reconciliation are stored, and the last 50 are kept. Not a document table.
-- `units` is the deployed artifact: the list `[{"name": "app", "js": ...}, {"name": "<ns>", "js":
-- ..., "manifest": {...}}]` (the app unit and its components). `js` repeats the app unit's script,
-- and `sha256` hashes the canonical units list (`Units::canonical`). A row from before `units`
-- existed has it NULL and is the app unit alone, with `sha256` over `js`.
create table if not exists scene_bundles (
  id bigserial primary key,
  sha256 text not null,
  js text not null,
  applied_at timestamptz not null default now()
);
alter table scene_bundles add column if not exists units jsonb;

-- `"use node"` modules (src/deploy.rs: `NodeUnit`), stored once by the SHA-256 of their source. A
-- bundle's `units` refers to one by `node.hash`; a module no remaining bundle refers to is deleted
-- when the history is pruned.
create table if not exists node_artifacts (
  sha256 text primary key,
  source text not null,
  created_at timestamptz not null default now()
);

-- Installed components (src/components.rs): one row per component unit of the latest stored
-- bundle, written in the same transaction as its `scene_bundles` row. A component that leaves the
-- bundle loses its row. `installed_at` is the first deploy that had it, and `updated_at` moves
-- when its manifest changes. `manifest` is the manifest as deployed. Not a document table.
create table if not exists components (
  name text primary key,
  package text not null,
  version text not null,
  schema_version bigint,
  mode text not null,
  manifest jsonb not null,
  installed_at timestamptz not null default now(),
  updated_at timestamptz not null default now()
);
