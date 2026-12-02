use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

const TEMPLATE: &str = r#"
((__ops, __loadTok, __loadInput) => (async () => {
  // The script is a function: the isolate passes it the ops (globalThis.Deno no longer exists), the
  // token for this run, and the input. That way the script text is the same on every call and V8
  // does not keep a new script per call (that filled the heap until "out of memory").
  // An arrow and not `function`: inside there is no `arguments` for the scene to read.
  const __opCall = __ops.call;
  // Each op carries the token of its run and the engine rejects a stale token: a callback left over
  // from another call (a promise resolved later) cannot read or write in this one.
  const __loadCall = (op, payload) => __opCall(__loadTok, op, payload === undefined ? {} : payload);
  // `let`: with a warm scene (`isolate.rs`), each call brings its input to the function this
  // template returns, which reassigns it. The scene is evaluated once per isolate.
  let __vitralInput = JSON.parse(__loadInput);
  const __handlers = new Map();
  // This engine's `VITRAL_ACCESS=enforce` (`Scenes::set_access_enforce`). Under `enforce`, a public
  // query or mutation without `access` is not called even if it managed to register.
  const __ACCESS_ENFORCE = ___ACCESS_ENFORCE___;
  function __ban(name) {
    const fn = function () { throw new Error(name + " is forbidden"); };
    return fn;
  }
  const Date = __ban("Date");
  Date.now = __ban("Date");
  Date.UTC = __ban("Date");
  Date.parse = __ban("Date");
  const Math = new Proxy(globalThis.Math, {
    get(target, prop, receiver) {
      if (prop === "random") return __ban("Math.random");
      const value = Reflect.get(target, prop, receiver);
      return typeof value === "function" ? value.bind(target) : value;
    },
  });
  const crypto = new Proxy({}, {
    get() { throw new Error("crypto is forbidden"); },
  });
  // globalThis.Date and Math.random are banned in the isolate prelude (BAN_JS), before the `reset`
  // snapshot: that way they stay banned on every call, and writing them here does not dirty globalThis.
  void crypto;
  // `process.env` (see src/envvars.rs): variables are injected as fixed text in the
  // code, so a new version of the variables is different code (the warm scene is rebuilt) and a
  // query that reads them stays deterministic. Frozen: the scene cannot change it.
  const process = Object.freeze({ env: Object.freeze(JSON.parse(___ENV___)) });
  // `console.*`: each line goes to the current function's logs (src/logs.rs), not to
  // stdout. The token is the current call's. Ops are synchronous, so the only thing a call can leave
  // behind is microtasks, and the isolate drains them at the end of each call (also when it fails)
  // with that call's buffer still installed (isolate.rs).
  let __logTok = __loadTok;
  const __fmt = (x) => {
    if (typeof x === "string") return x;
    if (x instanceof Error) return x.stack ? String(x.stack) : String(x);
    if (x === undefined || typeof x === "function" || typeof x === "symbol" || typeof x === "bigint") return String(x);
    try { const t = JSON.stringify(x); return t === undefined ? String(x) : t; } catch (_e) { return String(x); }
  };
  const __log = (level) => (...parts) => {
    let text = "";
    // Headroom over the 4 KiB line limit: the engine first strips `process.env` values (up to
    // 8 KiB each) and then truncates; truncating here first would let a secret fragment through.
    for (let i = 0; i < parts.length && text.length <= 16384; i++) text += (i ? " " : "") + __fmt(parts[i]);
    try { __opCall(__logTok, "log", { level, text: text.length > 16384 ? text.slice(0, 16384) : text }); } catch (_e) {}
  };
  const console = Object.freeze({
    log: __log("log"), info: __log("info"), warn: __log("warn"), error: __log("error"),
    debug: __log("debug"), trace: __log("debug"),
    assert: (cond, ...parts) => { if (!cond) __log("error")("Assertion failed", ...parts); },
  });

  const v = {
    string() { return { t: "string" }; },
    number() { return { t: "number" }; },
    boolean() { return { t: "boolean" }; },
    array(inner) { return { t: "array", inner }; },
    object(fields) { return { t: "object", fields }; },
    optional(inner) { return { t: "optional", inner }; },
    id(table) { return { t: "id", table }; },
    union(...members) { return { t: "union", members }; },
    literal(value) { return { t: "literal", value }; },
    null() { return { t: "null" }; },
    int64() { return { t: "int64" }; },
    any() { return { t: "any" }; },
    record(inner) { return { t: "record", inner }; },
  };

  // Same rules as registry::validate_value; runs before the function returns,
  // so a mutation with an invalid return value does not commit.
  function __check(val, x, path) {
    const bad = (what) => { throw new Error("returns" + path + ": expected " + what); };
    switch (val.t) {
      case "optional": if (x === undefined || x === null) return; return __check(val.inner, x, path);
      case "string": if (typeof x !== "string") bad("string"); return;
      case "number": if (typeof x !== "number" || !Number.isFinite(x)) bad("number"); return;
      case "boolean": if (typeof x !== "boolean") bad("boolean"); return;
      case "null": if (x !== null) bad("null"); return;
      case "any": return;
      case "id": if (typeof x !== "string" || x === "") bad("id of " + val.table); return;
      case "int64": if (!Number.isSafeInteger(x)) bad("int64"); return;
      case "literal": if (x !== val.value) bad(JSON.stringify(val.value)); return;
      case "array":
        if (!Array.isArray(x)) bad("array");
        for (let i = 0; i < x.length; i++) __check(val.inner, x[i], path + "[" + i + "]");
        return;
      case "record":
        if (x === null || typeof x !== "object" || Array.isArray(x)) bad("object");
        for (const k of Object.keys(x)) __check(val.inner, x[k], path + "." + k);
        return;
      case "object": {
        if (x === null || typeof x !== "object" || Array.isArray(x)) bad("object");
        for (const k of Object.keys(x)) if (!Object.hasOwn(val.fields, k) && x[k] !== undefined) throw new Error("returns" + path + ": unexpected field " + k);
        for (const k of Object.keys(val.fields)) __check(val.fields[k], Object.hasOwn(x, k) ? x[k] : undefined, path + "." + k);
        return;
      }
      case "union":
        for (const m of val.members) { try { __check(m, x, path); return; } catch (_e) {} }
        bad("a member of the union");
    }
  }

  // true once the scene has finished evaluating. The scene stays warm between calls (from different
  // tenants), so declaring inside a handler cannot replace anyone's handler.
  let __loaded = false;
  // `access` (src/access.rs). Same shapes as `access::parse`; on one it does not know, it throws: if the
  // two parsers disagree, the scene does not load (fails closed). At registration Rust has already
  // validated the declaration and given its message; this builds the policy the prelude checks on each call.
  const __roleList = (r) => (Array.isArray(r) ? r : [r]);
  // `route`: an httpAction (no args, no tenant) accepts only public, user and project; `server` and
  // the tenant modes throw, same as `access::validate`.
  function __policyOf(access, hasTenant, route) {
    const bad = () => { throw new Error("access: unknown shape"); };
    if (access === undefined || access === null) return { mode: "none", hasTenant };
    if (route === true) {
      if (typeof access === "string") return access === "user" || access === "project" ? { mode: access, hasTenant } : bad();
      if (typeof access === "object" && !Array.isArray(access) && Object.keys(access).length === 1 && typeof access.public === "string") {
        return { mode: "public", hasTenant };
      }
      return bad();
    }
    if (typeof access === "string") {
      switch (access) {
        case "member": return { mode: "member", hasTenant };
        case "admin": return { mode: "member", hasTenant, role: ["admin", "owner"] };
        case "self": case "user": case "server": case "project": return { mode: access, hasTenant };
        default: return bad();
      }
    }
    if (typeof access !== "object" || Array.isArray(access)) return bad();
    const keys = Object.keys(access);
    if (keys.length !== 1) return bad();
    const key = keys[0];
    const val = access[key];
    switch (key) {
      case "role": return { mode: "member", hasTenant, role: __roleList(val) };
      case "member": {
        if (val === null || typeof val !== "object" || Array.isArray(val)) return bad();
        for (const k of Object.keys(val)) if (k !== "table" && k !== "userField" && k !== "role") return bad();
        return {
          mode: "member", hasTenant, table: val.table, userField: val.userField,
          role: val.role === undefined || val.role === null ? undefined : __roleList(val.role),
        };
      }
      case "public": case "custom": return typeof val === "string" ? { mode: key, hasTenant } : bad();
      default: return bad();
    }
  }
  // A single copy of `access`, made through JSON: what Rust validates is what the gate enforces.
  function __accessCopy(access) {
    if (access === undefined) return null;
    const text = JSON.stringify(access);
    if (text === undefined) throw new Error("access: unknown shape");
    return JSON.parse(text);
  }
  // The policy and its `__handlers` entry do not change after loading: a handler that reached
  // them (through `this`) cannot loosen anyone's gate.
  function __freezePolicy(p) {
    if (Array.isArray(p.role)) Object.freeze(p.role);
    return Object.freeze(p);
  }
  // Is the policy this scene built the one Rust validated at load time (`Access::policy_json`)? An
  // `access` that depends on `process.env` can change with `vitral env set` without Rust validating
  // it again: in that case the call fails instead of enforcing a rule the engine never saw.
  function __samePolicy(p, expected) {
    const same = (a, b) => (a === undefined || a === null ? null : a) === (b === undefined || b === null ? null : b);
    const roles = (r) => (Array.isArray(r) ? JSON.stringify(r) : null);
    return p.mode === expected.mode && same(p.table, expected.table) && same(p.userField, expected.userField) &&
      roles(p.role) === roles(expected.role);
  }
  function __reg(kind, name, def) {
    if (__loaded) return;
    // Only `httpAction` produces `http:…` names (it calls `__decl` directly): a user function
    // with such a name cannot pose as a route or shadow one.
    if (typeof name === "string" && name.startsWith("http:")) {
      throw new Error("the name \"" + name + "\" starts with \"http:\", which is reserved for httpAction");
    }
    const access = __accessCopy(def.access);
    __decl("register", {
      kind, name, args: def.args, returns: def.returns === undefined ? null : def.returns,
      access, http: false,
    });
    // Only a public query, mutation or action has a gate here (`__gate`); the httpAction brings its own.
    const hasTenant = def.args !== undefined && def.args !== null && Object.prototype.hasOwnProperty.call(def.args, "tenantId");
    const policy = __freezePolicy(kind === "query" || kind === "mutation" || kind === "action" ? __policyOf(access, hasTenant) : { mode: "skip", hasTenant });
    if (def.returns === undefined) { __handlers.set(name, Object.freeze({ policy, http: false, run: def.handler })); return; }
    __handlers.set(name, Object.freeze({ policy, http: false, run: async (ctx, args) => {
      const raw = await def.handler(ctx, args);
      const out = raw === undefined ? null : raw;
      __check(def.returns, out, "");
      return out;
    } }));
  }

  // cronJobs().interval("cleanup", { hours: 1 }, "cleanup", {}).cron("summary", "0 9 * * 1", "digest", {})
  function cronJobs() {
    const c = {
      interval(name, every, fn, args) {
        const e = every || {};
        const ms = ((e.hours || 0) * 3600 + (e.minutes || 0) * 60 + (e.seconds || 0)) * 1000;
        if (!Number.isInteger(ms) || ms < 1000) throw new Error("cronJobs.interval " + name + ": at least 1 second (whole milliseconds)");
        __decl("cron", { name, schedule: { kind: "interval", ms }, fn, args: args === undefined ? {} : args });
        return c;
      },
      cron(name, expr, fn, args) {
        __decl("cron", { name, schedule: { kind: "cron", expr }, fn, args: args === undefined ? {} : args });
        return c;
      },
    };
    return c;
  }

  // migration("v2_status", { table: "contacts", batch: 100, handler: async (ctx, doc) => patch | null })
  // `vitral migrate run v2_status` runs it in batches; each batch is a mutation.
  function migration(name, def) {
    if (typeof def.table !== "string" || typeof def.handler !== "function") throw new Error("migration: missing table or handler");
    __decl("migration", { name, table: def.table, batch: def.batch === undefined ? 100 : def.batch });
    const fname = "migration:" + name;
    __reg("internal:mutation", fname, { args: { ids: v.array(v.string()), dryRun: v.boolean() }, handler: async (ctx, args) => {
      let changed = 0;
      for (const id of args.ids) {
        const doc = await ctx.db.get(def.table, id);
        if (!doc) continue;
        const patch = await def.handler(ctx, doc);
        if (patch === null || patch === undefined) continue;
        if (typeof patch !== "object" || Array.isArray(patch)) throw new Error("migration: the handler must return an object or null");
        changed += 1;
        if (!args.dryRun) await ctx.db.patch(def.table, id, patch);
      }
      return { changed };
    } });
  }

  function defineTable(table, fields, opts) {
    const strict = !(opts && opts.strict === false);
    if (opts && opts.protected !== undefined && typeof opts.protected !== "boolean") {
      throw new Error(`defineTable ${table}: protected must be a boolean`);
    }
    __decl("defineTable", { table, fields, strict, protected: !!(opts && opts.protected === true) });
  }

  // Declarations (register, index, cron...) reach the engine only while the scene loads, when the registry
  // is built. During a call the registry is already complete: repeating them cost ~16 ops per call and, in a
  // mutation, one savepoint each. During a call the scene only fills __handlers.
  // While loading, a declaration that arrives after the scene was evaluated (a promise that
  // declares when it resolves) is rejected: it is not attributed to the last unit.
  function __decl(op, payload) {
    if (__vitralInput.call) return null;
    if (__loaded) throw new Error("declaration outside the scene load: " + op);
    return __loadCall(op, payload);
  }

  function query(name, def) { __reg("query", name, def); }
  function mutation(name, def) { __reg("mutation", name, def); }
  function action(name, def) { __reg("action", name, def); }
  function internalQuery(name, def) { __reg("internal:query", name, def); }
  function internalMutation(name, def) { __reg("internal:mutation", name, def); }
  function internalAction(name, def) { __reg("internal:action", name, def); }

  // httpAction({ path | pathPrefix, method, handler: async (ctx, req) => ({ status, headers, body }) })
  function httpAction(def) {
    const method = String(def.method || "").toUpperCase();
    const prefix = def.pathPrefix !== undefined;
    const path = prefix ? def.pathPrefix : def.path;
    if (typeof path !== "string") throw new Error("httpAction: missing path or pathPrefix");
    if (typeof def.handler !== "function") throw new Error("httpAction: missing handler");
    // Like __reg: declaring inside a handler cannot replace anyone's handler (or gate).
    if (__loaded) return;
    __decl("httpRoute", { method, path, prefix });
    const name = "http:" + method + " " + path + (prefix ? "*" : "");
    const access = __accessCopy(def.access);
    __decl("register", { kind: "internal:action", name, args: {}, access, http: true });
    // Without `access` it behaves as before; under `enforce` the engine does not start (access::apply).
    const policy = __freezePolicy(__policyOf(access, false, true));
    __handlers.set(name, Object.freeze({ policy, http: true, run: async (ctx, raw, st) => {
      const denied = __httpGate(policy, st);
      if (denied !== null) return denied;
      const req = {
        method: raw.method,
        path: raw.path,
        url: raw.url,
        query: raw.query,
        headers: raw.headers,
        text() { return Promise.resolve(raw.body); },
        json() { return Promise.resolve(JSON.parse(raw.body)); },
      };
      const res = await def.handler(ctx, req);
      if (res === undefined || res === null) return { status: 204, headers: {}, body: "" };
      const status = res.status === undefined ? 200 : res.status;
      if (!Number.isInteger(status) || status < 200 || status > 599) throw new Error("invalid httpAction: status");
      const headers = Object.assign({}, res.headers || {});
      let body = res.body === undefined || res.body === null ? "" : res.body;
      if (typeof body !== "string") {
        body = JSON.stringify(body);
        if (!Object.keys(headers).some((h) => h.toLowerCase() === "content-type")) headers["content-type"] = "application/json";
      }
      for (const k of Object.keys(headers)) headers[k] = String(headers[k]);
      return { status, headers, body };
    } }));
  }

  // The caller, per call: each ctx keeps its own (and its ops function with its token). There is no
  // scene-level caller state that a stale callback could read while another call is running.
  function __callerState(identityText, call, attempt) {
    const caller = JSON.parse(identityText);
    // A server key arrives as { $serverKey: { tenantId } }: it is not a user.
    const server = caller !== null && Object.prototype.hasOwnProperty.call(caller, "$serverKey")
      ? Object.freeze({ tenantId: caller.$serverKey.tenantId ?? null })
      : null;
    const anonymous = caller !== null && Object.prototype.hasOwnProperty.call(caller, "$anonymous");
    const identity = Object.freeze(server || anonymous ? null : caller);
    // user: JWT; server: vtk_ key; anonymous: httpAction without a credential; system: job, cron, migration.
    const kind = server ? "server" : anonymous ? "anonymous" : identity !== null ? "user" : "system";
    // A query that reads the caller cannot be shared between subscribers with different
    // identities; one that does not read it can (fan-out re-runs it once per argument group).
    let used = false;
    const use = () => { if (used) return; used = true; call("identityUsed"); };
    // Membership memo for THIS call (and this attempt: `st` is built on each `__vitralCall`):
    // the gate and `requireMember` read `members` only once. The object is frozen, the Map is not.
    // It never outlives a call: a revocation or a commit that contradicts it is seen on the next one.
    // `gen` goes up with each write: a read that started before the write does not store its row.
    return Object.freeze({ call, attempt, server, identity, kind, use, memo: { gen: 0, rows: new Map() } });
  }
  function __forget(st) { st.memo.gen += 1; st.memo.rows.clear(); }
  function __auth(db, st) {
    const auth = {
      getUserIdentity() {
        st.use();
        return Promise.resolve(st.identity === null ? null : JSON.parse(JSON.stringify(st.identity)));
      },
      get kind() { st.use(); return st.kind; },
      // null, or { tenantId } (null = project-wide key).
      serverKey() { st.use(); return st.server === null ? null : { tenantId: st.server.tenantId }; },
    };
    if (db) {
      // Minimal per-tenant policy. Passes a project-wide server key or one scoped to that
      // tenant, or a user with a document in `members` { tenantId, userId: tokenIdentifier }.
      // Returns the membership document, or null if a server key passed. Otherwise it throws.
      // With `role`, the role belongs to a user: a key scoped to a tenant is not an admin and is
      // rejected; only the project-wide key passes. The document's `role` is read as
      // comma-separated tokens (`__hasRole`).
      auth.requireMember = async (tenantId, opts) => {
        if (typeof tenantId !== "string" || tenantId === "") throw new Error("invalid requireMember: tenantId");
        st.use();
        const o = opts || {};
        if (st.server !== null) {
          if (o.role !== undefined && st.server.tenantId !== null) throw new Error("no access to this tenant");
          if (st.server.tenantId === null || st.server.tenantId === tenantId) return null;
          throw new Error("no access to this tenant");
        }
        // A copy: the memoized row belongs to the whole call and the handler must not be able to change it.
        return JSON.parse(JSON.stringify(await __member(st, db, tenantId, o)));
      };
    }
    return auth;
  }

  // The tokens of a `role` ("admin,member" → admin and member): `split(",")` without `trim`, a token
  // must match exactly and an empty one does not count (`"admin, owner"` is not `owner`). A `role`
  // that is not a string has no tokens. Same as the console's `parseRoles` and `access::role_tokens`.
  function __hasRole(role, wanted) {
    if (typeof role !== "string") return false;
    const list = Array.isArray(wanted) ? wanted : [wanted];
    return role.split(",").some((token) => token !== "" && list.includes(token));
  }

  // A user's membership: a document { tenantId, [userField]: tokenIdentifier } in `table`
  // (by default `members` and `userId`), read with `.where` (it enters the call's read set).
  // `o` = { table?, userField?, role? }. Returns the document or throws.
  async function __member(st, db, tenantId, o) {
    if (st.identity === null) throw new Error("not authenticated");
    const who = st.identity.tokenIdentifier;
    if (typeof who !== "string" || who === "") throw new Error("not authenticated");
    const table = o.table || "members";
    const field = o.userField || "userId";
    // Only a found row is remembered (never "no row"), under the same `(table, field, tenant)` key;
    // the role is always checked against that row. The first read has already entered this call's
    // read set. A write in the mutation clears the memo (`__mutationCtx`): what is read after a write
    // sees what was written, as before.
    const memoKey = table + "\0" + field + "\0" + tenantId;
    let member = st.memo.rows.get(memoKey);
    if (member === undefined) {
      const gen = st.memo.gen;
      member = await db.query(table)
        .where({ tenantId, [field]: who })
        .first();
      if (member === null || member.tenantId !== tenantId || member[field] !== who) {
        throw new Error("no access to this tenant");
      }
      if (st.memo.gen === gen) st.memo.rows.set(memoKey, member);
    }
    if (o.role !== undefined && !__hasRole(member.role, o.role)) throw new Error("no access to this tenant");
    return member;
  }

  // The gate of a public query or mutation: runs after the arguments are validated and before the
  // handler (`__vitralCall`). `p` is the policy from `__policyOf`. The tenant always comes from the
  // top-level `args.tenantId`. A job, a cron or a migration (`system`, null identity) and
  // the `public`/`custom` modes pass without marking identity; everything else marks it before deciding.
  async function __gate(p, st, ctx, args) {
    const mode = p.mode;
    if (mode === "skip" || mode === "public" || mode === "custom" || st.kind === "system") return;
    if (mode === "none") {
      if (__ACCESS_ENFORCE) throw new Error("access not declared");
      return;
    }
    st.use();
    if (st.kind === "anonymous") throw new Error("not authenticated");
    const project = st.server !== null && st.server.tenantId === null;
    const tenant = args.tenantId;
    switch (mode) {
      case "project":
        if (project) return;
        throw new Error("no access");
      case "server":
        if (project) return;
        if (st.server !== null && p.hasTenant && typeof tenant === "string" && tenant !== "" && st.server.tenantId === tenant) return;
        throw new Error("no access");
      case "user":
        if (project || st.identity !== null) return;
        throw new Error("no access");
      case "self":
        if (typeof tenant !== "string" || tenant === "") throw new Error("no access to this tenant");
        if (project) return;
        if (st.server !== null) throw new Error("no access to this tenant");
        if (st.identity === null) throw new Error("not authenticated");
        if (st.identity.tokenIdentifier === tenant) return;
        throw new Error("no access to this tenant");
      case "member":
        if (typeof tenant !== "string" || tenant === "") throw new Error("no access to this tenant");
        if (st.server !== null) {
          // A scoped key is not an admin: with `role` only the project-wide key passes.
          if (project || (p.role === undefined && st.server.tenantId === tenant)) return;
          throw new Error("no access to this tenant");
        }
        await __member(st, ctx.db, tenant, p);
        return;
      default:
        throw new Error("access: unknown mode");
    }
  }

  // The gate of an httpAction: null if it passes, or the rejection response. No credential is 401;
  // another kind of credential is 403. An httpAction has no args and no db: only public, user and project
  // (`server` does not exist here: without a tenant it would be another name for `project`; `__policyOf` rejects it).
  function __httpGate(p, st) {
    const mode = p.mode;
    if (mode === "public" || st.kind === "system") return null;
    const deny = (status, body) => ({ status, headers: { "content-type": "text/plain; charset=utf-8" }, body });
    if (mode === "none") return __ACCESS_ENFORCE ? deny(403, "no access") : null;
    if (st.kind === "anonymous") return deny(401, "not authenticated");
    const project = st.server !== null && st.server.tenantId === null;
    switch (mode) {
      case "project": return project ? null : deny(403, "no access");
      case "user": return project || st.identity !== null ? null : deny(403, "no access");
      default: return deny(403, "no access");
    }
  }
  // searchIndex options `{ filterFields, language }` and vectorIndex options `{ filterFields, type }`. An
  // unknown key is an error (a misspelled `filterFeilds` or `lenguage` is not silently ignored).
  // The engine enforces the filterFields rules and the list of languages.
  function __indexOptions(what, options, known) {
    if (options === undefined || options === null) return {};
    if (typeof options !== "object" || Array.isArray(options)) throw new Error(`${what}: options is not an object`);
    const out = {};
    for (const key of Object.keys(options)) {
      if (!known.includes(key)) throw new Error(`${what}: unknown option: ${key}`);
      if (options[key] !== undefined) out[key] = options[key];
    }
    return out;
  }
  function searchIndex(table, field, options) {
    return __decl("searchIndex", { table, field, ...__indexOptions("searchIndex", options, ["filterFields", "language"]) });
  }
  function vectorIndex(table, field, dimension, options) {
    return __decl("vectorIndex", { table, field, dimension, ...__indexOptions("vectorIndex", options, ["filterFields", "type"]) });
  }

  function index(table, name, fields) {
    return __decl("index", { table, name, fields });
  }

  // withIndex(name, q => q.eq(a, x).eq(b, y).gte(c, lo).lt(c, hi))
  function __rangeBuilder() {
    const spec = { eq: [], range: null };
    const bound = (op) => (field, value) => {
      if (value === undefined) throw new Error(`withIndex: ${op}(${field}) with undefined`);
      if (spec.eq.some(([f]) => f === field)) throw new Error("withIndex: the range field already has eq");
      if (spec.range && spec.range.field !== field) throw new Error("withIndex: only one range field");
      spec.range = spec.range || { field };
      spec.range[op] = value;
      return q;
    };
    const q = {
      eq(field, value) {
        if (spec.range) throw new Error("withIndex: eq goes before the range");
        if (value === undefined) throw new Error(`withIndex: eq(${field}) with undefined`);
        spec.eq.push([field, value]);
        return q;
      },
      gt: bound("gt"),
      gte: bound("gte"),
      lt: bound("lt"),
      lte: bound("lte"),
    };
    return { q, spec };
  }

  // filter(q => q.or(q.eq(q.field("kind"), "a"), q.gt(q.field("n"), 3)))
  const __F = Symbol("expr");
  function __expr(node) { node[__F] = true; return node; }
  function __operand(x) {
    if (x && x[__F] && x.field !== undefined) return { field: x.field };
    if (x && x[__F]) throw new Error("filter: a comparison is not an operand");
    if (x === undefined) throw new Error("filter: a value is undefined");
    return { lit: x };
  }
  function __cond(x) {
    if (!x || !x[__F] || x.op === undefined) throw new Error("filter: expected a condition");
    const out = { op: x.op };
    if (x.args) out.args = x.args.map(__cond);
    if (x.arg) out.arg = __cond(x.arg);
    if (x.l) { out.l = x.l; out.r = x.r; }
    return out;
  }
  const __filterQ = {
    field(name) { return __expr({ field: name }); },
    eq(a, b) { return __expr({ op: "eq", l: __operand(a), r: __operand(b) }); },
    neq(a, b) { return __expr({ op: "neq", l: __operand(a), r: __operand(b) }); },
    lt(a, b) { return __expr({ op: "lt", l: __operand(a), r: __operand(b) }); },
    lte(a, b) { return __expr({ op: "lte", l: __operand(a), r: __operand(b) }); },
    gt(a, b) { return __expr({ op: "gt", l: __operand(a), r: __operand(b) }); },
    gte(a, b) { return __expr({ op: "gte", l: __operand(a), r: __operand(b) }); },
    and(...args) { return __expr({ op: "and", args }); },
    or(...args) { return __expr({ op: "or", args }); },
    not(arg) { return __expr({ op: "not", arg }); },
  };

  function __builder(table, call) {
    const b = {
      where(equals) { this.__equals = equals; return this; },
      withIndex(name, fn) {
        const { q, spec } = __rangeBuilder();
        if (fn) fn(q);
        this.__index = name;
        this.__range = spec;
        return this;
      },
      filter(fn) {
        const cond = __cond(fn(__filterQ));
        this.__filter = this.__filter ? { op: "and", args: [this.__filter, cond] } : cond;
        return this;
      },
      order(dir) { this.__order = dir; return this; },
      take(n) { this.__take = n; return this; },
      __indexed(extra) {
        if (this.__equals) throw new Error("use where or withIndex, not both");
        return call("indexQuery", Object.assign({
          table,
          index: this.__index,
          range: this.__range,
          filter: this.__filter || null,
          order: this.__order || "asc",
          limit: this.__take === undefined ? null : this.__take,
        }, extra || {}));
      },
      list(take) {
        if (take !== undefined) {
          const copy = Object.assign(Object.create(Object.getPrototypeOf(this)), this, { __take: take });
          return copy.list();
        }
        if (this.__index !== undefined) return this.__indexed();
        if (this.__filter) throw new Error("filter requires withIndex");
        if (!this.__equals) throw new Error("a query without where or withIndex is forbidden");
        return call("list", {
          table,
          equals: this.__equals,
          order: this.__order || "asc",
          take: this.__take === undefined ? null : this.__take,
        });
      },
      collect() { return this.list(); },
      async first() {
        const rows = await this.list(1);
        return rows.length ? rows[0] : null;
      },
      async unique() {
        const rows = await this.list(2);
        if (rows.length > 1) throw new Error("unique: more than one document");
        return rows.length ? rows[0] : null;
      },
      paginate(opts) {
        if (this.__index === undefined) throw new Error("paginate requires withIndex");
        const o = opts || {};
        if (!Number.isInteger(o.numItems) || o.numItems < 1) throw new Error("paginate: numItems must be an integer ≥ 1");
        return this.__indexed({ paginate: true, limit: o.numItems, cursor: o.cursor ?? null });
      },
    };
    return b;
  }

  function __tenantOpt(opts) {
    return opts && opts.tenantId !== undefined ? opts.tenantId : null;
  }

  function __readDb(call) {
    return {
      get(table, id, opts) { return call("get", { table, id, tenantId: __tenantOpt(opts) }); },
      query(table) { return __builder(table, call); },
      search(table, spec) {
        return call("search", {
          table,
          tenantId: spec.tenantId,
          field: spec.field,
          text: spec.text,
          limit: spec.limit === undefined ? null : spec.limit,
          filter: spec.filter === undefined ? null : spec.filter,
        });
      },
      vectorSearch(table, spec) {
        return call("vectorSearch", {
          table,
          tenantId: spec.tenantId,
          field: spec.field,
          vector: spec.vector,
          limit: spec.limit === undefined ? null : spec.limit,
          filter: spec.filter === undefined ? null : spec.filter,
        });
      },
    };
  }

  function __storageRead(call) {
    return {
      get(fileId, opts) { return call("storageGet", { fileId, tenantId: __tenantOpt(opts) }); },
      // Signed, expiring download URL; null if it does not exist or is not ready.
      getUrl(fileId, opts) {
        return call("storageUrl", {
          fileId,
          tenantId: __tenantOpt(opts),
          expiresInSecs: opts && opts.expiresInSecs !== undefined ? opts.expiresInSecs : null,
        });
      },
    };
  }

  // `ctx.crypto` (G1): HMAC-SHA256 and constant-time comparison, to verify a webhook signature.
  // Deterministic, so they are valid in every kind of function. The global `crypto` stays
  // forbidden.
  function __crypto(call) {
    return Object.freeze({
      hmacSha256(key, text) {
        if (typeof key !== "string" || typeof text !== "string") throw new Error("crypto.hmacSha256: key and text must be strings");
        return call("hmacSha256", { key, text });
      },
      timingSafeEqual(a, b) {
        if (typeof a !== "string" || typeof b !== "string") throw new Error("crypto.timingSafeEqual: expected two strings");
        return call("timingSafeEqual", { a, b });
      },
    });
  }

  function __queryCtx(st) {
    const db = __readDb(st.call);
    return { db, storage: __storageRead(st.call), auth: __auth(db, st), crypto: __crypto(st.call) };
  }

  function __mutationCtx(st) {
    const call = st.call;
    const db = __readDb(call);
    db.insert = (table, doc) => { __forget(st); return call("insert", { table, doc }); };
    db.patch = (table, id, fields, opts) => { __forget(st); return call("patch", { table, id, fields, tenantId: __tenantOpt(opts) }); };
    db.delete = (table, id, opts) => { __forget(st); return call("delete", { table, id, tenantId: __tenantOpt(opts) }); };
    const storage = __storageRead(call);
    storage.reserve = (input) => call("storageReserve", {
      tenantId: input.tenantId,
      contentType: input.contentType,
    });
    storage.delete = (fileId, opts) => call("storageDelete", { fileId, tenantId: __tenantOpt(opts) });
    return {
      db,
      storage,
      auth: __auth(db, st),
      crypto: __crypto(call),
      scheduler: {
        runAt(date, name, args, opts) {
          return call("schedule", {
            at: date,
            name,
            args: args === undefined ? {} : args,
            idempotencyKey: opts && opts.idempotencyKey !== undefined ? opts.idempotencyKey : null,
          });
        },
      },
      now() { return call("now", {}); },
      newId() { return call("newId", {}); },
    };
  }

  function __actionCtx(st) {
    const call = st.call;
    return {
      attempt: st.attempt,
      auth: __auth(undefined, st),
      crypto: __crypto(call),
      fetch(url, init) {
        const opts = init || {};
        return call("fetch", {
          url: url,
          method: opts.method === undefined ? null : opts.method,
          headers: opts.headers === undefined ? null : opts.headers,
          body: opts.body === undefined ? null : opts.body,
          sensitive: opts.sensitive === undefined ? null : opts.sensitive,
        });
      },
      runMutation(name, args) {
        return call("runMutation", {
          name: name,
          args: args === undefined ? {} : args,
        });
      },
    };
  }

  // Components (src/components.rs): a bundle with components is one block per unit, each one
  // preceded by this marker, so the engine records which unit declares what. The marker is
  // written by the engine (`deploy::Units::scene_js`); inside each unit's block the name is
  // shadowed, so a unit's own code cannot reattribute declarations through the marker. This is
  // not isolation: the units are spliced in as text. Without markers (the app unit alone,
  // `SCENES_DIR`) everything belongs to `app`.
  const __vitralUnit = (name) => { __decl("unit", { name }); };

  // The scene cannot reach engine internals: these names are shadowed in its block (the public
  // functions above still see the real ones, through lexical scope).
  {
    let __ops, __loadTok, __loadInput, __opCall, __loadCall, __vitralInput, __handlers, __ban, __check,
      __loaded, __reg, __decl, __callerState, __auth, __rangeBuilder, __ACCESS_ENFORCE, __roleList,
      __policyOf, __accessCopy, __freezePolicy, __samePolicy, __hasRole, __member, __gate, __httpGate, __F, __expr, __operand, __cond,
      __filterQ, __builder, __tenantOpt, __readDb, __storageRead, __crypto, __queryCtx, __mutationCtx, __actionCtx,
      __call, __identity, __caller, __setCaller, __logTok, __fmt, __log, Deno;
    {
  ___SCENES___
    }
  }

  // The template returns the call function; the isolate keeps it and reuses it as long as the
  // code does not change and globalThis stays clean (warm scene). Each call brings its own input.
  __loaded = true;
  return async function __vitralCall(__inputText, __tok) {
    const __next = JSON.parse(__inputText);
    __vitralInput = __next;
    if (!__next.call) return null;
    // A Node action has no handler in this scene: for its gate-only call Rust sends the whole policy
    // (`access::standalone_policy`), which the scene cannot influence.
    const __e = __next.gate === true && __next.policy ? { policy: __freezePolicy(__next.policy), run() {} } : __handlers.get(__next.name);
    if (__e === undefined || typeof __e.run !== "function") throw new Error("function not registered: " + __next.name);
    __logTok = __tok;
    const __c = (op, payload) => __opCall(__tok, op, payload === undefined ? {} : payload);
    const __st = __callerState(__next.identity, __c, __next.attempt);
    const __ctx = __next.kind === "query" || __next.gate === true ? __queryCtx(__st) : __next.kind === "action" ? __actionCtx(__st) : __mutationCtx(__st);
    const __args = JSON.parse(__next.args);
    // Rust sends the policy it validated at load time: if this scene's policy differs (an `access` that
    // depends on `process.env` and changed with `vitral env set`), the call fails closed, also on a replay.
    if (__next.access !== undefined && __next.access !== null && !__samePolicy(__e.policy, __next.access)) {
      throw new Error("access changed from what loaded the scene (does it depend on process.env?); restart the engine");
    }
    // Only the gate, no handler (idempotent replay of a mutation): with a read-only query ctx and
    // the current identity. Rust sets this up (`script::Check`); the scene does not control it.
    if (__next.gate === true) {
      await __gate(__e.policy, __st, __ctx, __args);
      return null;
    }
    // The gate runs after the arguments are validated (by Rust, before the isolate) and before the handler.
    // An action has none here: it has no database. When a client calls it, Rust first runs the gate alone
    // (above, `query::gate_check`); a job or a cron is `system`. The httpAction carries its own inside.
    if (__next.kind !== "action") await __gate(__e.policy, __st, __ctx, __args);
    // The handler is called without a receiver (`this` is not the `__handlers` entry). Only the http
    // route receives the caller state: a scene handler sees (ctx, args) and nothing else, because
    // `st.call` is the unwrapped ops channel (declarations included).
    const __run = __e.run;
    return await (__e.http === true ? __run(__ctx, __args, __st) : __run(__ctx, __args));
  };
})())
"#;

/// The deployment's scenes plus the current environment variables (`process.env`). The variables
/// change without a restart (`vitral env set`): each `build` takes the version current at that moment.
///
/// The scene JS is swappable too (`install_js`, used by `POST /admin/deploy` in push mode).
///
/// Known cost, not fixed here: every call copies the whole scene JS into its script
/// (`build_checked` fills the template) and the isolate hashes that text to pick a warm scene
/// (`isolate::code_hash`). That is linear in the bundle size on every call; it matters once
/// bundles carry npm packages.
pub struct Scenes {
    id: u64,
    js: std::sync::RwLock<Arc<str>>,
    /// Bumped by every `install_js`. Together with the `process.env` generation it tells a
    /// subscription that its last result may be stale (see `generation`).
    code_gen: std::sync::atomic::AtomicU64,
    /// Write gate for a deploy: every mutation holds a read pass while it runs, and a deploy
    /// takes the write side while it reconciles indexes and swaps the code. Tokio's lock is
    /// fair, so once a deploy waits, new mutations queue behind it and in-flight ones finish.
    writes: tokio::sync::RwLock<()>,
    /// The engine's `function_logs` writer (set by `Engine::boot`).
    log_writer: std::sync::OnceLock<crate::logs::Writer>,
    /// The Node tier (`VITRAL_NODE`): its pool and the live `"use node"` module. Set once by
    /// `Engine::boot`; without it there is no Node (`node()` answers a runtime that is off).
    node: std::sync::OnceLock<Arc<crate::node::runtime::NodeRuntime>>,
    env: std::sync::RwLock<Arc<crate::envvars::Snapshot>>,
    /// This engine's `VITRAL_ACCESS=enforce`. Set once at startup, before the scenes are evaluated:
    /// it goes into the script text, so a different mode is different code and a different warm scene.
    access_enforce: std::sync::atomic::AtomicBool,
}

impl Scenes {
    pub fn new(js: String, env: crate::envvars::Snapshot) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let env = Arc::new(env);
        crate::envvars::install_redaction(id, Some(env.clone()));
        Self {
            id,
            js: std::sync::RwLock::new(Arc::from(js)),
            code_gen: std::sync::atomic::AtomicU64::new(0),
            writes: tokio::sync::RwLock::new(()),
            log_writer: Default::default(),
            node: Default::default(),
            env: std::sync::RwLock::new(env),
            access_enforce: Default::default(),
        }
    }

    pub fn set_access_enforce(&self, enforce: bool) {
        self.access_enforce.store(enforce, std::sync::atomic::Ordering::Release);
    }

    pub fn set_log_writer(&self, writer: crate::logs::Writer) {
        let _ = self.log_writer.set(writer);
    }

    pub fn log_writer(&self) -> Option<&crate::logs::Writer> {
        self.log_writer.get()
    }

    pub fn set_node(&self, node: Arc<crate::node::runtime::NodeRuntime>) {
        let _ = self.node.set(node);
    }

    pub fn node(&self) -> Arc<crate::node::runtime::NodeRuntime> {
        self.node
            .get()
            .cloned()
            .unwrap_or_else(|| Arc::new(crate::node::runtime::NodeRuntime::off()))
    }

    pub fn env(&self) -> Arc<crate::envvars::Snapshot> {
        self.env.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Installs another version. `true` if `process.env` changed (the generation goes up).
    pub fn install_env(&self, mut next: crate::envvars::Snapshot) -> bool {
        let mut slot = self.env.write().unwrap_or_else(|e| e.into_inner());
        if slot.json == next.json {
            // Same `process.env`: the version is stored (otherwise the periodic poll would see it
            // as different forever) but the generation does not move and nothing re-runs.
            if slot.version != next.version || slot.vars != next.vars {
                next.generation = slot.generation;
                *slot = Arc::new(next);
                crate::envvars::install_redaction(self.id, Some(slot.clone()));
            }
            return false;
        }
        next.generation = slot.generation + 1;
        *slot = Arc::new(next);
        crate::envvars::install_redaction(self.id, Some(slot.clone()));
        true
    }

    /// The scene JS in use right now.
    pub fn js(&self) -> Arc<str> {
        self.js.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Installs new scene JS. The next `build` uses it, its code hash differs, and the isolates
    /// drop the warm scenes of the old code. The caller swaps the registry at the same time
    /// (`Engine::deploy` holds the registry lock across both).
    pub fn install_js(&self, js: String) {
        let mut slot = self.js.write().unwrap_or_else(|e| e.into_inner());
        *slot = Arc::from(js);
        self.code_gen
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    /// Changes whenever the scene JS or `process.env` changes. A subscription that ran with an
    /// older value is re-run by the fanout even without a commit that touches its reads. Both
    /// counters only grow, so their sum changes whenever either one does.
    pub fn generation(&self) -> u64 {
        self.env()
            .generation
            .wrapping_add(self.code_gen.load(std::sync::atomic::Ordering::Acquire))
    }

    /// A read pass for one mutation (see `writes`). Held for the whole commit, retries included.
    pub async fn write_pass(&self) -> tokio::sync::RwLockReadGuard<'_, ()> {
        self.writes.read().await
    }

    /// Pauses new mutations until the guard drops. Waits for the in-flight ones to finish.
    pub async fn pause_writes(&self) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.writes.write().await
    }
}

/// The scene JS that `build` puts in the template: borrowed from a fixed text, or a shared copy
/// of the current version of `Scenes`.
pub enum SceneJs<'a> {
    Borrowed(&'a str),
    Shared(Arc<str>),
}

impl std::ops::Deref for SceneJs<'_> {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Borrowed(text) => text,
            Self::Shared(text) => text.as_ref(),
        }
    }
}

impl Drop for Scenes {
    fn drop(&mut self) {
        crate::envvars::install_redaction(self.id, None);
    }
}

/// What `build` puts into the template: the scenes' JS and the JSON text of `process.env`.
pub trait SceneCode {
    fn code(&self) -> (SceneJs<'_>, Option<Arc<crate::envvars::Snapshot>>);

    /// `VITRAL_ACCESS=enforce` (see `Scenes`). Bare scene text (tests) does not carry it.
    fn access_enforce(&self) -> bool {
        false
    }
}

impl SceneCode for str {
    fn code(&self) -> (SceneJs<'_>, Option<Arc<crate::envvars::Snapshot>>) {
        (SceneJs::Borrowed(self), None)
    }
}

impl SceneCode for String {
    fn code(&self) -> (SceneJs<'_>, Option<Arc<crate::envvars::Snapshot>>) {
        (SceneJs::Borrowed(self), None)
    }
}

impl SceneCode for Scenes {
    fn code(&self) -> (SceneJs<'_>, Option<Arc<crate::envvars::Snapshot>>) {
        (SceneJs::Shared(self.js()), Some(self.env()))
    }

    fn access_enforce(&self) -> bool {
        self.access_enforce.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// Does the first statement of `source` read `"use node"`? Whitespace and comments may come
/// before it. A text check, like the CLI's (`hasNodeDirective`): it does not parse the file.
pub fn has_node_directive(source: &str) -> bool {
    let mut rest = source.trim_start_matches('\u{feff}');
    loop {
        rest = rest.trim_start();
        if let Some(line) = rest.strip_prefix("//") {
            rest = line.split_once('\n').map_or("", |(_, after)| after);
        } else if let Some(block) = rest.strip_prefix("/*") {
            match block.split_once("*/") {
                Some((_, after)) => rest = after,
                None => return false,
            }
        } else {
            break;
        }
    }
    let Some(quote) = rest.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
        return false;
    };
    rest[1..]
        .strip_prefix("use node")
        .and_then(|after| after.strip_prefix(quote))
        .is_some_and(|after| {
            let after = after.trim_start_matches([' ', '\t']);
            after.is_empty() || after.starts_with([';', '\n', '\r'])
        })
}

/// Loads the scenes of a directory (`SCENES_DIR`): the `.ts` files, in name order, as one script.
///
/// A file that starts with `"use node"` is refused. Its actions run on a Node worker from a module
/// the CLI bundles and a deploy carries (`POST /admin/deploy`, push mode); here the files are only
/// concatenated, so such a file would load as strict code and its actions would never run in Node.
pub fn load_dir(dir: &Path) -> Result<String, String> {
    let mut files = Vec::new();
    let entries =
        std::fs::read_dir(dir).map_err(|err| format!("cannot read {}: {err}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| err.to_string())?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.ends_with(".d.ts") || !name.ends_with(".ts") {
            continue;
        }
        files.push(path);
    }
    files.sort();
    if files.is_empty() {
        return Err(format!("no scenes in {}", dir.display()));
    }
    let mut js = String::new();
    for (index, path) in files.iter().enumerate() {
        let source = std::fs::read_to_string(path).map_err(|err| err.to_string())?;
        if has_node_directive(&source) {
            return Err(format!(
                "{} starts with \"use node\": a scenes directory cannot carry a Node action. \
                 Deploy it with `vitral deploy` and VITRAL_SCENES_SOURCE=push, or move the file out of {}",
                path.display(),
                dir.display()
            ));
        }
        let transpiled = transpile(index, &source)?;
        js.push_str(&transpiled);
        if !js.ends_with('\n') {
            js.push('\n');
        }
    }
    Ok(js)
}

/// Separates the script code from its input. The code does not change between calls; the input
/// (JSON) goes after the last NUL and the isolate hands it over with `op_input`. JSON escapes every
/// NUL, so the last NUL in the text is always the separator.
pub const INPUT_SEPARATOR: char = '\0';

/// What the engine adds to the input of a client call (public query or mutation).
#[derive(Debug, Clone, Default)]
pub struct Check {
    /// The policy Rust validated at load time (`access::expected_policy`): the prelude compares it
    /// with the one its scene built and fails if they differ.
    pub expected: Option<Value>,
    /// Only the gate, no handler (idempotent replay, or a client's action call): see `query::gate_check`.
    pub gate_only: bool,
    /// The whole policy of a function the scene has no handler for (a Node action), for a gate-only
    /// call (`access::standalone_policy`).
    pub policy: Option<Value>,
}

pub fn build<S: SceneCode + ?Sized>(
    scenes: &S,
    call: bool,
    name: &str,
    args: &Value,
    kind: &str,
    attempt: i64,
    identity: Option<&Value>,
) -> String {
    build_keyed(scenes, call, name, args, kind, attempt, identity, None)
}

/// `build` with the warm-scene key chosen by the caller (shared fan-out uses its own,
/// see `subscribe.rs`).
#[allow(clippy::too_many_arguments)]
pub fn build_keyed<S: SceneCode + ?Sized>(
    scenes: &S,
    call: bool,
    name: &str,
    args: &Value,
    kind: &str,
    attempt: i64,
    identity: Option<&Value>,
    warm: Option<String>,
) -> String {
    build_checked(scenes, call, name, args, kind, attempt, identity, warm, &Check::default())
}

/// `build_keyed` with what the engine knows about the called function (`Check`).
#[allow(clippy::too_many_arguments)]
pub fn build_checked<S: SceneCode + ?Sized>(
    scenes: &S,
    call: bool,
    name: &str,
    args: &Value,
    kind: &str,
    attempt: i64,
    identity: Option<&Value>,
    warm: Option<String>,
    check: &Check,
) -> String {
    // System (job, cron, migration) or anonymous httpAction: nobody in particular.
    let nobody = match identity {
        None | Some(Value::Null) => true,
        Some(Value::Object(map)) => map.contains_key("$anonymous"),
        Some(_) => false,
    };
    let identity = identity
        .and_then(|value| serde_json::to_string(value).ok())
        .unwrap_or_else(|| "null".into());
    // Warm-scene key (`isolate.rs`): scene-level state is seen only by whoever left it. The tenant
    // from the arguments *and* the caller (full identity: user, server key or system): passing
    // another tenant's `tenantId` does not give you that tenant's scene, it gives you your own.
    //
    // With no tenant and no concrete caller (jobs, crons, anonymous httpAction) there is no warm
    // scene: otherwise all of them, from any tenant, would share one.
    let warm = warm.or_else(|| {
        let tenant = args.get("tenantId").and_then(Value::as_str).unwrap_or("");
        if tenant.is_empty() && nobody {
            return None;
        }
        Some(format!("t:{}|u:{identity}", serde_json::to_string(tenant).unwrap_or_default()))
    });
    // `args` and `identity` travel as text and the template reads them with JSON.parse: as an
    // object, a "__proto__" key would change the argument's prototype.
    let args = serde_json::to_string(args).unwrap_or_else(|_| "{}".into());
    let input = serde_json::json!({
        "warm": warm,
        "call": call,
        "name": name,
        "args": args,
        "kind": kind,
        "attempt": attempt,
        "identity": identity,
        "access": check.expected,
        "gate": check.gate_only,
        "policy": check.policy,
    });
    let (js, env) = scenes.code();
    let env_text = env.as_ref().map_or(EMPTY_ENV, |e| e.js_literal.as_str());
    let enforce = if scenes.access_enforce() { "true" } else { "false" };
    let mut out = fill(
        TEMPLATE,
        &[("___SCENES___", &*js), ("___ENV___", env_text), ("___ACCESS_ENFORCE___", enforce)],
    );
    out.push(INPUT_SEPARATOR);
    out.push_str(&input.to_string());
    out
}

/// Empty `process.env`, as a JS literal (`JSON.parse("{}")`).
const EMPTY_ENV: &str = "\"{}\"";

fn fill(template: &str, slots: &[(&str, &str)]) -> String {
    let mut out =
        String::with_capacity(template.len() + slots.iter().map(|(_, v)| v.len()).sum::<usize>());
    let mut rest = template;
    loop {
        let next = slots
            .iter()
            .filter_map(|(key, value)| rest.find(key).map(|at| (at, *key, *value)))
            .min_by_key(|(at, _, _)| *at);
        match next {
            Some((at, key, value)) => {
                out.push_str(&rest[..at]);
                out.push_str(value);
                rest = &rest[at + key.len()..];
            }
            None => {
                out.push_str(rest);
                return out;
            }
        }
    }
}

fn transpile(index: usize, source: &str) -> Result<String, String> {
    let specifier = deno_ast::ModuleSpecifier::parse(&format!("file:///scenes/{index}.ts"))
        .map_err(|err| err.to_string())?;
    let parsed = deno_ast::parse_module(deno_ast::ParseParams {
        specifier,
        text: Arc::from(source),
        media_type: deno_ast::MediaType::TypeScript,
        capture_tokens: false,
        scope_analysis: false,
        maybe_syntax: None,
    })
    .map_err(|err| err.to_string())?;
    let emitted = parsed
        .transpile(
            &deno_ast::TranspileOptions::default(),
            &deno_ast::TranspileModuleOptions::default(),
            &deno_ast::EmitOptions::default(),
        )
        .map_err(|err| err.to_string())?
        .into_source();
    Ok(emitted.text)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{has_node_directive, load_dir};

    fn warm_of(args: Value, identity: Option<Value>) -> Value {
        let text = super::build("", true, "f", &args, "query", 0, identity.as_ref());
        let input = &text[text.rfind(super::INPUT_SEPARATOR).unwrap() + 1..];
        serde_json::from_str::<Value>(input).unwrap()["warm"].clone()
    }

    #[test]
    fn installing_js_swaps_the_code_and_moves_the_generation() {
        let scenes = super::Scenes::new("query_v1();".into(), Default::default());
        let before = scenes.generation();
        scenes.install_js("query_v2();".into());
        assert_eq!(&*scenes.js(), "query_v2();");
        assert_ne!(scenes.generation(), before);
        let text = super::build(&scenes, false, "", &json!({}), "query", 0, None);
        assert!(text.contains("query_v2();") && !text.contains("query_v1();"));
    }

    #[tokio::test]
    async fn pausing_writes_waits_for_running_ones_and_holds_new_ones() {
        use std::time::Duration;
        let scenes = std::sync::Arc::new(super::Scenes::new(String::new(), Default::default()));
        let running = scenes.write_pass().await;
        let pause = {
            let scenes = scenes.clone();
            tokio::spawn(async move {
                let _paused = scenes.pause_writes().await;
                tokio::time::sleep(Duration::from_millis(50)).await;
            })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!pause.is_finished(), "the pause waits for the running mutation");
        // A new mutation queues behind the waiting pause.
        assert!(tokio::time::timeout(Duration::from_millis(30), scenes.write_pass()).await.is_err());
        drop(running);
        pause.await.unwrap();
        let _resumed = tokio::time::timeout(Duration::from_secs(5), scenes.write_pass())
            .await
            .expect("writes resume after the pause");
    }

    #[test]
    fn no_warm_scene_without_tenant_or_concrete_caller() {
        // Jobs, crons and migrations (no identity) and anonymous httpAction, without tenantId.
        assert_eq!(warm_of(json!({}), None), Value::Null);
        assert_eq!(warm_of(json!({"orgId": "a"}), Some(Value::Null)), Value::Null);
        assert_eq!(warm_of(json!({}), Some(json!({"$anonymous": true}))), Value::Null);
        // With a tenant or a concrete caller there is one, and never the same as a tenant's.
        let job = warm_of(json!({"tenantId": "a"}), None);
        let user = warm_of(json!({"tenantId": "a"}), Some(json!({"tokenIdentifier": "u"})));
        assert!(job.is_string() && user.is_string() && job != user);
        assert!(warm_of(json!({}), Some(json!({"tokenIdentifier": "u"}))).is_string());
    }

    #[test]
    fn the_node_directive_is_the_first_statement_only() {
        // The same cases as the CLI's `hasNodeDirective`.
        for yes in [
            "\"use node\";",
            "'use node'",
            "\"use node\"\nexport const a = 1;",
            "// c\n/* d */\n  \"use node\";\n",
            "\u{feff}\"use node\"",
            "\"use node\"  ;",
            "\"use node\"\r\nconst a = 1;",
        ] {
            assert!(has_node_directive(yes), "{yes:?}");
        }
        for no in [
            "",
            "const a = \"use node\";",
            "export {};\n\"use node\";",
            "\"use web\";",
            "\"use nodes\";",
            "\"use node'",
            "\"use node\" + 1;",
            "/* open",
            "// \"use node\"\nconst a = 1;",
        ] {
            assert!(!has_node_directive(no), "{no:?}");
        }
    }

    #[test]
    fn a_scenes_directory_refuses_a_node_file_instead_of_loading_it_as_strict_code() {
        let dir = std::env::temp_dir().join(format!(
            "vitral-load-dir-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.ts"), "const a: number = 1;\n").unwrap();
        let ok = load_dir(&dir);
        std::fs::write(
            dir.join("mail.ts"),
            "\"use node\";\nexport const send = { args: {}, access: \"user\", handler: async () => 1 };\n",
        )
        .unwrap();
        let refused = load_dir(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(ok.is_ok(), "{ok:?}");
        let err = refused.unwrap_err();
        assert!(
            err.contains("mail.ts") && err.contains("\"use node\""),
            "{err}"
        );
        assert!(err.contains("VITRAL_SCENES_SOURCE=push"), "{err}");
    }
}
