// Types for the editor. The server does not check them: the runtime enforces them.

type Scalar = string | number | boolean;

interface Validator<T> {
  readonly __type?: T;
}

interface V {
  string(): Validator<string>;
  number(): Validator<number>;
  boolean(): Validator<boolean>;
  array<T>(inner: Validator<T>): Validator<T[]>;
  object<S extends Record<string, Validator<unknown>>>(
    fields: S,
  ): Validator<{ [K in keyof S]: S[K] extends Validator<infer T> ? T : never }>;
  optional<T>(inner: Validator<T>): Validator<T | undefined>;
  id(table: string): Validator<string>;
  union<T extends Validator<unknown>[]>(...members: T): Validator<T[number] extends Validator<infer U> ? U : never>;
  literal<T extends string | number | boolean>(value: T): Validator<T>;
  null(): Validator<null>;
  /** Exact integer (|n| ≤ 2^53 − 1). */
  int64(): Validator<number>;
  any(): Validator<any>;
  record<T>(inner: Validator<T>): Validator<Record<string, T>>;
}

/**
 * Schema of a table: every insert and patch is validated in the engine (the final document).
 * The engine sets `id` and `tenantId`. With `strict: false`, extra fields are allowed.
 * A table without `defineTable` is unconstrained. With `protected: true` the Data Browser does not write it (only
 * the scene functions do); another declaration of the same name without the option does not reopen it.
 */
declare function defineTable(
  table: string,
  fields: Record<string, Validator<unknown>>,
  opts?: { strict?: boolean; protected?: boolean },
): void;

type ArgsOf<S> = S extends Validator<infer T> ? T : never;

interface Doc {
  id: string;
  tenantId: string;
  [key: string]: unknown;
}

type IndexValue = Scalar | null;

/** `eq` on a prefix of the index fields, in order; then at most one range on the next field. */
interface IndexRange {
  eq(field: string, value: IndexValue): IndexRange;
  gt(field: string, value: IndexValue): IndexRange;
  gte(field: string, value: IndexValue): IndexRange;
  lt(field: string, value: IndexValue): IndexRange;
  lte(field: string, value: IndexValue): IndexRange;
}

interface FilterField {
  readonly __field: true;
}
interface FilterCond {
  readonly __cond: true;
}
type FilterOperand = FilterField | unknown;
/** Evaluated in the engine, after the index range. Same order as the indexes. */
interface FilterBuilder {
  field(path: string): FilterField;
  eq(a: FilterOperand, b: FilterOperand): FilterCond;
  neq(a: FilterOperand, b: FilterOperand): FilterCond;
  lt(a: FilterOperand, b: FilterOperand): FilterCond;
  lte(a: FilterOperand, b: FilterOperand): FilterCond;
  gt(a: FilterOperand, b: FilterOperand): FilterCond;
  gte(a: FilterOperand, b: FilterOperand): FilterCond;
  and(...conds: FilterCond[]): FilterCond;
  or(...conds: FilterCond[]): FilterCond;
  not(cond: FilterCond): FilterCond;
}

interface PaginationOptions {
  numItems: number;
  /** `continueCursor` of the previous page; `null` for the first. */
  cursor: string | null;
}

interface PaginationResult {
  page: Doc[];
  isDone: boolean;
  continueCursor: string;
}

interface QueryBuilder {
  where(equals: Record<string, Scalar>): QueryBuilder;
  /** Index declared with `index(table, name, fields)`. */
  withIndex(name: string, range?: (q: IndexRange) => IndexRange): QueryBuilder;
  filter(cond: (q: FilterBuilder) => FilterCond): QueryBuilder;
  order(dir: "asc" | "desc"): QueryBuilder;
  take(n: number): QueryBuilder;
  list(): Promise<Doc[]>;
  collect(): Promise<Doc[]>;
  first(): Promise<Doc | null>;
  /** Throws if there is more than one. */
  unique(): Promise<Doc | null>;
  /** Only with `withIndex`. `numItems` ≤ 1000. */
  paginate(opts: PaginationOptions): Promise<PaginationResult>;
}

type FilterScalar = string | number | boolean;

/** Filter on the index `filterFields`, applied before the `limit`. Each key is a
 * `filterFields` field or a dotted path inside one (`"meta.lang"`); any other key is an error. Keys
 * are combined with AND; a list (non-empty, at most 100) is OR. Strings and booleans are
 * compared by exact equality; numbers as f64, same as `where`. At most 16 keys. */
type IndexFilter = Record<string, FilterScalar | FilterScalar[]>;

interface SearchSpec {
  tenantId: string;
  field: string;
  text: string;
  limit?: number;
  filter?: IndexFilter;
}

interface VectorSpec {
  tenantId: string;
  field: string;
  vector: number[];
  limit?: number;
  filter?: IndexFilter;
}

interface VectorHit {
  document: Doc;
  distance: number;
}

interface DbRead {
  /** With `{ tenantId }`, a document from another tenant yields `null`. */
  get(table: string, id: string, opts?: TenantOpt): Promise<Doc | null>;
  query(table: string): QueryBuilder;
  search(table: string, spec: SearchSpec): Promise<Doc[]>;
  vectorSearch(table: string, spec: VectorSpec): Promise<VectorHit[]>;
}

interface DbWrite extends DbRead {
  insert(table: string, doc: Doc): Promise<null>;
  /** Does not change `tenantId`. With `{ tenantId }`, another tenant is "does not exist". */
  patch(table: string, id: string, fields: Record<string, unknown>, opts?: TenantOpt): Promise<null>;
  delete(table: string, id: string, opts?: TenantOpt): Promise<null>;
}

interface Scheduler {
  runAt(
    date: number,
    name: string,
    args: Record<string, unknown>,
    opts?: { idempotencyKey?: string },
  ): Promise<null>;
}

interface FileMeta {
  fileId: string;
  status: string;
  contentType: string;
  byteSize: number | null;
  sha256: string | null;
}

interface StorageRead {
  get(fileId: string, opts?: TenantOpt): Promise<FileMeta | null>;
  /** Signed URL `/files/{id}?exp&sig` (default 1 h, cap 7 days); `null` if it is not ready. */
  getUrl(fileId: string, opts?: TenantOpt & { expiresInSecs?: number }): Promise<string | null>;
}

interface StorageWrite extends StorageRead {
  reserve(input: {
    tenantId: string;
    contentType: string;
  }): Promise<{ fileId: string; token: string }>;
  delete(fileId: string, opts?: TenantOpt): Promise<null>;
}

interface FetchInit {
  method?: string;
  headers?: Record<string, string>;
  body?: string;
  /**
   * The response body and headers are not stored in `effects` (e.g. an OAuth
   * token exchange). This run receives the full response; if the action is retried after
   * this step, it receives the state with `body: ""`, `headers: {}`, and `redacted: true`, without calling again.
   */
  sensitive?: boolean;
}

interface FetchResult {
  status: number;
  headers: Record<string, string>;
  /** Empty if `bodyTooLarge`. */
  body: string;
  /**
   * The body exceeded the 1 MiB cap and was not read. It only arrives on a 3xx, 4xx, or 5xx:
   * a 2xx over the cap fails the `fetch`. The status is still recorded.
   */
  bodyTooLarge?: boolean;
  /**
   * Only on a retry that repeats a saved step: the `effects` copy does not include everything. With
   * `sensitive: true`, neither body nor headers; with `VITRAL_EFFECTS_REDACT_SECRETS`, the
   * credentials (`access_token`, `client_secret`…) as `"[redacted]"` and no `set-cookie`.
   */
  redacted?: boolean;
}

/** HMAC and constant-time comparison, for verifying a webhook signature. Deterministic:
 * they are available in every function class. The global `crypto` remains forbidden. */
interface Crypto {
  /** HMAC-SHA256 of `text` with `key` (both in UTF-8), lowercase hex. */
  hmacSha256(key: string, text: string): string;
  /** `a === b` without stopping at the first differing byte. Different lengths give `false`. */
  timingSafeEqual(a: string, b: string): boolean;
}

/** Verified end-user identity (a JWT from a provider in `auth.config.json`). */
interface UserIdentity {
  /** `"<issuer>|<subject>"`: unique and stable across providers. */
  tokenIdentifier: string;
  subject: string;
  issuer: string;
  name?: string;
  givenName?: string;
  familyName?: string;
  nickname?: string;
  preferredUsername?: string;
  profileUrl?: string;
  pictureUrl?: string;
  email?: string;
  emailVerified?: boolean;
  phoneNumber?: string;
  phoneNumberVerified?: boolean;
  updatedAt?: string | number;
  [claim: string]: unknown;
}

interface TenantOpt {
  tenantId?: string;
}

interface Auth {
  /** `null` if a server key, a job, or nobody with a JWT is calling. */
  getUserIdentity(): Promise<UserIdentity | null>;
  /** Who is calling: a JWT, a `vtk_` key, an httpAction without a credential, or a job/cron/migration. */
  kind: "user" | "server" | "anonymous" | "system";
  /** The calling server key; `tenantId: null` = the whole project. */
  serverKey(): { tenantId: string | null } | null;
}

interface MemberOpts {
  /** Memberships table. Defaults to `members`. */
  table?: string;
  /** Field holding the user's `tokenIdentifier`. Defaults to `userId`. */
  userField?: string;
  /** Accepted roles. The document's `role` field is read as comma-separated tokens, with no
   *  `trim` ("admin,member" has `admin`; "admin, owner" does not have `owner`). With `role`, a key
   *  scoped to a tenant does not pass: only the project-wide key or a user with the token. */
  role?: string | string[];
}

interface DbAuth extends Auth {
  /** Throws if the caller is not a member of `tenantId` (or a key of another tenant).
   *  Returns the membership; `null` only when a server key was presented.
   *  With `opts.role`, a tenant-scoped key throws (it is not an admin).
   *  A public query or mutation also declares `access` (the engine checks it before the handler);
   *  this call is for checks inside the handler (`docs/operations/access.md`). */
  requireMember(tenantId: string, opts?: MemberOpts): Promise<Doc | null>;
}

interface QueryCtx {
  db: DbRead;
  storage: StorageRead;
  auth: DbAuth;
  crypto: Crypto;
}

interface MutationCtx {
  db: DbWrite;
  storage: StorageWrite;
  scheduler: Scheduler;
  auth: DbAuth;
  crypto: Crypto;
  now(): number;
  /** 26-character ULID (Crockford base32): the first 10 are the time; the last 16 are
   *  80 bits from the system CSPRNG on each call (they can be used as a secret, e.g. the token of an
   *  invitation in `scenes/orgs/orgs.ts`). */
  newId(): string;
}

interface ActionCtx {
  attempt: number;
  /** Who called the action: the caller of a client's call (`/api/action`), `system` in a job. */
  auth: Auth;
  crypto: Crypto;
  fetch(url: string, init?: FetchInit): Promise<FetchResult>;
  runMutation(name: string, args: Record<string, unknown>): Promise<unknown>;
}

/**
 * What the handler of a `"use node"` action receives (`docs/node-actions.md`). Everything runs as
 * whoever called the action, under that caller's tenant limits:
 * - `runQuery`: a query. A public one passes its own `access` gate for the caller; an
 *   `internalQuery` is callable. A strict action has no `runQuery`.
 * - `runMutation`: a mutation, the same way. It commits at once; a Node action runs once and keeps no journal.
 * - `runAction`: another action, strict or Node, after the target's gate. It nests up to 4 levels
 *   and answers `server busy` when no Node worker is free for it (in a client's call, when its
 *   share of them is taken). At most 4 calls can be open at once.
 * - `auth`: who is calling, as in a strict action. There is no `requireMember` and no `ctx.fetch`:
 *   check membership by calling a query that does, and use Node's own `fetch`.
 * Results and errors cross as JSON: a query's error is its `Error` message.
 */
interface NodeActionCtx {
  auth: Auth;
  runQuery(name: string, args?: Record<string, unknown>): Promise<unknown>;
  runMutation(name: string, args?: Record<string, unknown>): Promise<unknown>;
  runAction(name: string, args?: Record<string, unknown>): Promise<unknown>;
}

/**
 * Who may call a public `query` or `mutation`; the engine checks this after validating the
 * arguments and before the handler (`docs/operations/access.md`). `T` is `args.tenantId`: the
 * tenant modes (`member`, `admin`, `self`, `{ role }`, `{ member }`) require `tenantId: v.string()`.
 * - `"member"`: a row in `members` for T (or a project key, or a key scoped to T).
 * - `"admin"`: a row with the `admin` or `owner` role; a key scoped to a tenant does not pass.
 * - `{ role: [...] }`: a row with one of those roles; a key scoped to a tenant does not pass.
 * - `{ member: { table, userField, role } }`: a custom memberships table. With `role` this follows
 *   `{ role }` (a scoped key does not pass); without `role`, it follows `"member"`.
 * - `"self"`: `tokenIdentifier === T`.
 * - `"user"`: any user with a JWT, or the project-wide key. `"server"`: a project key or one
 *   scoped to T.
 *   `"project"`: only the project-wide key.
 * - `{ public: "reason" }`: intentionally open to any credential. `{ custom: "reason" }`: the check
 *   lives in the handler; replaying a `custom` mutation with `idempotencyKey` is rejected
 *   (`replay not available: custom access`).
 * The reason must contain at least 8 letters or digits. Jobs, crons and migrations skip this gate.
 */
type Access =
  | "member"
  | "admin"
  | "self"
  | "user"
  | "server"
  | "project"
  | { role: string | string[] }
  | { member: MemberOpts }
  | { public: string }
  | { custom: string };

/** Access for an `httpAction`: it has no `args` and no tenant, so there are no tenant modes, no
 *  `server` (it would just be another name for `project`) and no `custom`. Without a credential it
 *  responds 401; with a different kind of credential, 403. */
type HttpAccess = "user" | "project" | { public: string };

/**
 * A function's `args`: an object with one validator per field (`{ tenantId: v.string() }`), which is
 * what the engine reads (`parse_args_schema` in `src/registry.rs`). `v.object({ … })` does not work
 * here: the engine does not load it (`invalid validator`), so the type does not accept it either.
 */
type ArgsMap = Record<string, Validator<unknown>>;

/** What the handler receives: each field typed by its validator. */
type ArgsMapOf<S extends ArgsMap> = {
  [K in keyof S]: S[K] extends Validator<infer T> ? T : never;
};

declare function query<S extends ArgsMap>(
  name: string,
  def: { args: S; access?: Access; returns?: Validator<unknown>; handler: (ctx: QueryCtx, args: ArgsMapOf<S>) => Promise<unknown> | unknown },
): void;

declare function mutation<S extends ArgsMap>(
  name: string,
  def: { args: S; access?: Access; returns?: Validator<unknown>; handler: (ctx: MutationCtx, args: ArgsMapOf<S>) => Promise<unknown> | unknown },
): void;

/**
 * An action a client can call (`POST /api/action`) after its `access` gate, and that a mutation can
 * schedule. Use `internalAction` for one only jobs and crons run.
 */
declare function action<S extends ArgsMap>(
  name: string,
  def: { args: S; access?: Access; returns?: Validator<unknown>; handler: (ctx: ActionCtx, args: ArgsMapOf<S>) => Promise<unknown> | unknown },
): void;

/** Like `query`, but no client (HTTP or WebSocket) can call it. */
declare function internalQuery<S extends ArgsMap>(
  name: string,
  def: { args: S; returns?: Validator<unknown>; handler: (ctx: QueryCtx, args: ArgsMapOf<S>) => Promise<unknown> | unknown },
): void;

/** Called only by `ctx.scheduler.runAt` and `ctx.runMutation`. */
declare function internalMutation<S extends ArgsMap>(
  name: string,
  def: { args: S; returns?: Validator<unknown>; handler: (ctx: MutationCtx, args: ArgsMapOf<S>) => Promise<unknown> | unknown },
): void;

declare function internalAction<S extends ArgsMap>(
  name: string,
  def: { args: S; returns?: Validator<unknown>; handler: (ctx: ActionCtx, args: ArgsMapOf<S>) => Promise<unknown> | unknown },
): void;

/**
 * Index on one or more fields (dotted paths for nested ones). Value order:
 * missing < null < number < string < boolean < array/object. The id breaks ties.
 */
declare function index(table: string, name: string, fields: string[]): void;

interface HttpRequest {
  method: string;
  /** Path without the leading `/http`. */
  path: string;
  url: string;
  query: Record<string, string>;
  /** Lowercase names. */
  headers: Record<string, string>;
  text(): Promise<string>;
  json(): Promise<any>;
}

interface HttpResponse {
  status?: number;
  headers?: Record<string, string>;
  /** An object is sent as JSON. */
  body?: string | object;
}

/**
 * Route under `/http/*` (webhooks). Runs as a synchronous action: no saved steps and no
 * retries; idempotency is up to the handler (e.g. `runMutation` keyed on the event id).
 * An error responds 500 without the message. Body up to 1 MiB.
 */
declare function httpAction(def: {
  path?: string;
  /** Ends in `/`; an exact path wins, then the longest prefix. */
  pathPrefix?: string;
  method: "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS";
  /** Required with `VITRAL_ACCESS=enforce`. For a signed webhook: `{ public: "reason" }`. */
  access?: HttpAccess;
  handler: (ctx: ActionCtx, req: HttpRequest) => Promise<HttpResponse | void> | HttpResponse | void;
}): void;

/** Language used to index and query the field (stemming). */
type SearchLanguage = "spanish" | "english" | "portuguese" | "simple";

interface IndexFilterOptions {
  /** Top-level document fields (at most 8, no `.`, no duplicates, and not the indexed field)
   * that the engine copies into the index row for filtering. Declaring or changing them
   * backfills that copy in batches at startup. */
  filterFields?: string[];
}

interface SearchIndexOptions extends IndexFilterOptions {
  /** Defaults to `"spanish"` when `language` is omitted. `"simple"` does no stemming. Changing it
   * rebuilds that field's rows in batches at startup. A missing or empty field leaves no index row. */
  language?: SearchLanguage;
}

/** Type of the indexed copy of the vector. */
type VectorIndexType = "vector" | "halfvec";

interface VectorIndexOptions extends IndexFilterOptions {
  /** Defaults to `"vector"` (float4), the usual. `"halfvec"` (float16; needs the vector
   * extension 0.7 or newer on the server) stores the indexed copy in half the space; every value
   * must be within ±65504. The document stores the vector unchanged in both cases. All
   * `vectorIndex` declarations share the `type` (like the dimension), and changing it once the
   * vector index exists makes startup fail: it is not rebuilt automatically. */
  type?: VectorIndexType;
}

declare function searchIndex(table: string, field: string, options?: SearchIndexOptions): void;

declare function vectorIndex(
  table: string,
  field: string,
  dimension: number,
  options?: VectorIndexOptions,
): void;

declare const v: V;

/** Deployment environment variables: `VITRAL_ENV_FOO` from the container or
 * `vitral env set FOO …`. A string, or `undefined` if unset. Available in queries, mutations,
 * actions and httpActions. Read-only. */
declare const process: { readonly env: Readonly<Record<string, string | undefined>> };

/** Function logs (`vitral logs`, `GET /admin/logs`), not stdout. Up to 256 lines and 64 KiB
 * per call (4 KiB per line); `process.env` values are emitted as `[redacted]`. */
declare const console: {
  log(...data: unknown[]): void;
  info(...data: unknown[]): void;
  warn(...data: unknown[]): void;
  error(...data: unknown[]): void;
  debug(...data: unknown[]): void;
  trace(...data: unknown[]): void;
  assert(condition: unknown, ...data: unknown[]): void;
};

/** The component's install options, inlined by the developer CLI when the scene is bundled as a
 * component (`cli/README.md`, Components, `__VITRAL_OPTIONS__`). Always defined in a component
 * bundle (`{}` with no options). Not defined at all in app scenes, `SCENES_DIR` or a copied scene:
 * a direct reference throws ReferenceError, so test it with
 * `typeof __VITRAL_OPTIONS__ !== "undefined"` first. Read-only. */
declare const __VITRAL_OPTIONS__: Readonly<Record<string, unknown>> | undefined;

interface CronJobs {
  /** Every `every` (minimum 1 s), aligned to the epoch. Missed ticks run only once. */
  interval(name: string, every: { hours?: number; minutes?: number; seconds?: number }, fn: string, args?: unknown): CronJobs;
  /** 5-field expression in UTC: `minute hour day-of-month month day-of-week`. */
  cron(name: string, expr: string, fn: string, args?: unknown): CronJobs;
}

/** Persistent crons: each slot runs once even with several processes or restarts. */
declare function cronJobs(): CronJobs;

/**
 * Data migration versioned by name. `vitral migrate run <name> [--dry-run]` walks
 * `table` in batches of `batch`; the handler returns a patch or null. It must be idempotent.
 */
declare function migration(
  name: string,
  def: { table: string; batch?: number; handler: (ctx: MutationCtx, doc: Record<string, unknown> & { id: string; tenantId: string }) => Promise<Record<string, unknown> | null | void> | Record<string, unknown> | null | void },
): void;
