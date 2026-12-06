// Neighbor test: against a running development engine, acts as tenant `a` and calls every public
// query and mutation that takes a `tenantId` argument with `tenantId: "b"`. Any call that succeeds is
// a leak across tenants and fails the run. Plain Node 22, no dependencies:
//
//   VITRAL_ADMIN_TOKEN=... node scripts/neighbor-test.mjs [--url http://127.0.0.1:8787]
//       [--tenant-a a] [--tenant-b b] [--allow name,name]
//
// How it acts as tenant `a`: with the admin token it mints a server key scoped to `a`
// (`POST /admin/keys` with `{ name, tenant }`, the same as `vitral keys create NAME --tenant a`) and
// revokes it at the end. Per docs/operations/access.md a key scoped to `a` passes `access: "member"` and
// `"server"` for tenant `a` only, and passes `{ public }` and `{ custom }` anywhere, so:
//   - "member" / "server": the engine's gate must refuse tenant `b` (`no access to this tenant`).
//   - `{ public }`, `{ custom }`, or no access (only possible when the engine runs with
//     VITRAL_ACCESS=warn): nothing in the gate refuses `b`, so the function's own handler must.
//   - "admin", { role }, "self", "user", "project": a tenant key never passes these, whatever the
//     tenant, so the call would prove nothing. They are listed as not covered; a test of them needs a
//     user identity (a JWT and a `members` row), which this script does not create.
// `access: { member: { role } }` is listed with the label "member" like the plain mode, but a key scoped
// to a tenant is refused by it for every tenant, so it shows as REFUSED here although the call proves
// nothing; the listing has no field that tells the two apart.
// Also not covered: actions (not called: they reach outside the engine), functions without a `tenantId`
// argument (the tenant comes from the identity or is fixed), and functions whose arguments the script
// cannot build from their types. A call that fails for another reason than a refusal (bad arguments,
// a 5xx) is not covered either. The sample arguments are dummies, so a handler that throws
// "not found" on them before it checks the tenant looks refused: read the list of covered functions.
//
// A refused mutation rolls back: nothing is written for tenant `b`. A mutation that succeeds did write
// there; that is the leak being reported. A function that is public on purpose (a public booking page)
// goes in --allow; it is then called, reported as allowed and does not fail the run.
// Only an engine on this machine is accepted, there is no flag to change that.
import { randomBytes } from "node:crypto";
import http from "node:http";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

// ---- the types the engine prints ----

/**
 * Parses the TypeScript the engine's `api` declarations use for arguments (src/codegen.rs `ts`):
 * `{ a: string; b?: number | null; }`, `Array<T>`, `Record<string, T>`, `Id<"t">`, literals, `(A) | (B)`.
 * Returns a tree, or null if the text is not in that subset.
 */
export function parseType(text) {
  let i = 0;
  const ws = () => {
    while (i < text.length && /\s/.test(text[i])) i++;
  };
  const eat = (s) => {
    ws();
    if (text.startsWith(s, i)) {
      i += s.length;
      return true;
    }
    return false;
  };
  const fail = () => {
    throw new SyntaxError("unsupported type");
  };
  const string = () => {
    const m = /^"(?:[^"\\]|\\.)*"/.exec(text.slice(i));
    if (m === null) fail();
    i += m[0].length;
    return JSON.parse(m[0]);
  };
  function union() {
    const members = [primary()];
    while (eat("|")) members.push(primary());
    return members.length === 1 ? members[0] : { t: "union", members };
  }
  function primary() {
    ws();
    if (eat("(")) {
      const inner = union();
      if (!eat(")")) fail();
      return inner;
    }
    if (eat("{")) {
      const fields = [];
      while (!eat("}")) {
        ws();
        const quoted = text[i] === '"';
        const name = quoted ? string() : /^[A-Za-z_$][\w$]*/.exec(text.slice(i))?.[0];
        if (name === undefined) fail();
        if (!quoted) i += name.length;
        const optional = eat("?");
        if (!eat(":")) fail();
        fields.push({ name, optional, type: union() });
        eat(";");
      }
      return { t: "object", fields };
    }
    if (eat("Array<")) {
      const item = union();
      if (!eat(">")) fail();
      return { t: "array", item };
    }
    if (eat("Record<string,")) {
      const item = union();
      if (!eat(">")) fail();
      return { t: "record", item };
    }
    if (eat("Id<")) {
      string();
      if (!eat(">")) fail();
      return { t: "string" };
    }
    if (text[i] === '"') return { t: "literal", value: string() };
    const word = /^(?:-?\d+(?:\.\d+)?|[A-Za-z]+)/.exec(text.slice(i))?.[0];
    if (word === undefined) fail();
    i += word.length;
    if (/^-?\d/.test(word)) return { t: "literal", value: Number(word) };
    if (word === "true" || word === "false") return { t: "literal", value: word === "true" };
    if (["string", "number", "boolean", "null", "any"].includes(word)) return { t: word };
    return fail(); // never, unknown, anything else
  }
  try {
    const tree = union();
    ws();
    return i === text.length ? tree : null;
  } catch (err) {
    if (err instanceof SyntaxError) return null;
    throw err;
  }
}

/** One valid value for a parsed type. Optional fields are left out. */
export function sampleValue(type) {
  switch (type.t) {
    case "string":
      return "neighbor-test";
    case "number":
      return 1;
    case "boolean":
      return false;
    case "null":
      return null;
    case "any":
      return "neighbor-test";
    case "literal":
      return type.value;
    case "array":
      return [];
    case "record":
      return {};
    case "union":
      return sampleValue(type.members[0]);
    case "object":
      return Object.fromEntries(type.fields.filter((f) => !f.optional).map((f) => [f.name, sampleValue(f.type)]));
  }
}

/** Arguments for a call with `tenantId` set to `tenant`; null if the type is not understood or has no `tenantId`. */
export function buildArgs(typeText, tenant) {
  const type = parseType(typeText ?? "");
  if (type === null || type.t !== "object") return null;
  if (!type.fields.some((f) => f.name === "tenantId")) return null;
  return { ...sampleValue(type), tenantId: tenant };
}

/** name -> argument type text, from the engine's generated `api` declarations (one line per public function). */
export function apiArgTypes(api) {
  const out = new Map();
  for (const line of String(api ?? "").split("\n")) {
    const m = /^ {2}("(?:[^"\\]|\\.)*"): FunctionRef<"(?:query|mutation|action)", (.*)>;$/.exec(line);
    if (m === null) continue;
    // The arguments end where the return type starts: the first comma outside brackets and strings.
    const rest = m[2];
    let depth = 0;
    let quote = false;
    for (let i = 0; i < rest.length; i++) {
      const ch = rest[i];
      if (quote) {
        if (ch === "\\") i++;
        else if (ch === '"') quote = false;
      } else if (ch === '"') quote = true;
      else if ("{[(<".includes(ch)) depth++;
      else if ("}])>".includes(ch)) depth--;
      else if (ch === "," && depth === 0) {
        out.set(JSON.parse(m[1]), rest.slice(0, i).trim());
        break;
      }
    }
  }
  return out;
}

// ---- deciding what a call proves ----

/** Modes a key scoped to a tenant never passes, for any tenant: calling them proves nothing. */
const NEEDS_IDENTITY = new Set(["admin", "role", "self", "user", "project"]);
/** What the engine says when the arguments, not the caller, were the problem (src/registry.rs `validate_args`). */
const BAD_ARGS = /^(?:\S+: )*(?:argument \S+ is required|unexpected argument|the arguments are not an object|expected|does not match)/;

/** Why a public function is not called, or null if it is. `fn` is one entry of `GET /admin/functions`. */
export function skipReason(fn, args) {
  if (fn.kind === "action") return "an action: not called (it can reach outside the engine)";
  if (NEEDS_IDENTITY.has(fn.access)) {
    return `access "${fn.access}": a tenant key never passes it, so the call proves nothing (needs a user identity)`;
  }
  if (args === null) return "no tenantId argument, or its arguments cannot be built from their types";
  return null;
}

export const isListed = (fn) => fn.visibility === "public";

/** The verdict for one call's answer: `{ http status, errorMessage }` of `/api/query` or `/api/mutation`. */
export function verdict(status, body) {
  if (status === 200 && body?.status === "success") return { result: "LEAK", detail: "the call succeeded for tenant b" };
  const message = typeof body?.errorMessage === "string" ? body.errorMessage : "";
  if (status === 400 && !BAD_ARGS.test(message)) return { result: "refused", detail: message };
  if (status === 400) return { result: "not covered", detail: `arguments rejected: ${message}` };
  return { result: "not covered", detail: `HTTP ${status}${message === "" ? "" : `: ${message}`}` };
}

// ---- talking to the engine ----

export function isLocalUrl(text) {
  try {
    const u = new URL(text);
    return u.protocol === "http:" && ["localhost", "127.0.0.1", "[::1]"].includes(u.hostname);
  } catch {
    return false;
  }
}

/**
 * One request with node:http. Not `fetch`: Node's fetch sends `Sec-Fetch-Mode: cors`, which the engine
 * takes for a browser and answers 403 `browser request` (a server key never travels from a browser).
 */
function call(url, route, token, init = {}) {
  return new Promise((resolveDone, reject) => {
    const body = init.body ?? "";
    const req = http.request(
      `${url}${route}`,
      {
        method: init.method ?? "GET",
        headers: { authorization: `Bearer ${token}`, "content-type": "application/json", "content-length": Buffer.byteLength(body) },
        timeout: 30_000,
      },
      (res) => {
        const chunks = [];
        res.on("data", (chunk) => chunks.push(chunk));
        res.on("end", () => {
          let parsed = null;
          try {
            parsed = JSON.parse(Buffer.concat(chunks).toString("utf8"));
          } catch {
            // not JSON: the status says enough
          }
          resolveDone({ status: res.statusCode ?? 0, body: parsed });
        });
      },
    );
    req.on("timeout", () => req.destroy(new Error(`${route} timed out`)));
    req.on("error", reject);
    req.end(body);
  });
}

/** Runs the whole test. Returns the rows and whether it passed; throws on a setup problem. */
export async function run({ url, adminToken, tenantA, tenantB, allow = [] }) {
  const listed = await call(url, "/admin/functions", adminToken);
  if (listed.status !== 200) throw new Error(`GET /admin/functions answered ${listed.status}: is VITRAL_ADMIN_TOKEN the engine's admin token?`);
  const types = apiArgTypes(listed.body.api);
  const key = await call(url, "/admin/keys", adminToken, {
    method: "POST",
    body: JSON.stringify({ name: `neighbor-test-${randomBytes(6).toString("hex")}`, tenant: tenantA }),
  });
  if (key.status !== 201) throw new Error(`POST /admin/keys answered ${key.status}`);
  const rows = [];
  try {
    for (const fn of listed.body.functions.filter(isListed).sort((x, y) => x.name.localeCompare(y.name))) {
      const access = fn.access ?? "none";
      const args = fn.kind === "action" ? null : buildArgs(types.get(fn.name), tenantB);
      const skip = skipReason({ ...fn, access }, args);
      if (skip !== null) {
        rows.push({ name: fn.name, kind: fn.kind, access, result: "not covered", detail: skip });
        continue;
      }
      const route = fn.kind === "query" ? "/api/query" : "/api/mutation";
      const answer = await call(url, route, key.body.key, {
        method: "POST",
        body: JSON.stringify({ path: fn.name, args, format: "json" }),
      });
      if (answer.status === 401) throw new Error("the engine rejected the tenant key it just minted");
      let { result, detail } = verdict(answer.status, answer.body);
      if (result === "LEAK" && allow.includes(fn.name)) result = "allowed";
      rows.push({ name: fn.name, kind: fn.kind, access, result, detail, called: true });
    }
  } finally {
    await call(url, `/admin/keys/${encodeURIComponent(key.body.id)}`, adminToken, { method: "DELETE" }).catch(() => undefined);
  }
  // Calls were made but none could tell refusal from failure (a wrong URL, a proxy, a changed API):
  // that is not a pass.
  const called = rows.filter((r) => r.called);
  const inconclusive = called.length > 0 && called.every((r) => r.result === "not covered");
  return { rows, inconclusive, passed: !inconclusive && !rows.some((r) => r.result === "LEAK") };
}

export function report({ rows, inconclusive }, tenantA, tenantB) {
  const lines = [`neighbor test: acting as tenant "${tenantA}", calling with tenantId "${tenantB}"`];
  for (const r of rows) lines.push(`${r.result.toUpperCase().padEnd(11)} ${r.name} (${r.kind}, access ${r.access}): ${r.detail}`);
  const count = (what) => rows.filter((r) => r.result === what).length;
  lines.push(
    `summary: ${count("refused")} refused, ${count("LEAK")} leak, ${count("allowed")} allowed, ${count("not covered")} not covered`,
  );
  if (inconclusive) lines.push("FAILED: every call was inconclusive, so nothing was tested. Fix the cause above and run again.");
  return lines.join("\n");
}

if (process.argv[1] !== undefined && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const argv = process.argv.slice(2);
  const opt = (name, fallback) => {
    const i = argv.indexOf(name);
    return i >= 0 && argv[i + 1] !== undefined ? argv[i + 1] : fallback;
  };
  const url = opt("--url", process.env.VITRAL_URL ?? "http://127.0.0.1:8787").replace(/\/+$/, "");
  const tenantA = opt("--tenant-a", "a");
  const tenantB = opt("--tenant-b", "b");
  const allow = opt("--allow", "").split(",").filter((s) => s !== "");
  const adminToken = process.env.VITRAL_ADMIN_TOKEN ?? "";
  const problem =
    adminToken === ""
      ? "VITRAL_ADMIN_TOKEN is not set"
      : !isLocalUrl(url)
        ? `${url} is not an engine on this machine: this test only runs against a local development engine`
        : tenantA === tenantB || ![tenantA, tenantB].every((t) => /^[A-Za-z0-9_.-]{1,64}$/.test(t))
          ? "--tenant-a and --tenant-b must each be 1-64 of A-Z a-z 0-9 _ . - and differ from each other"
          : null;
  if (problem !== null) {
    console.error(`neighbor-test: ${problem}`);
    process.exit(2);
  }
  try {
    const result = await run({ url, adminToken, tenantA, tenantB, allow });
    console.log(report(result, tenantA, tenantB));
    process.exit(result.passed ? 0 : 1);
  } catch (err) {
    console.error(`neighbor-test: ${err instanceof Error ? err.message : String(err)}`);
    process.exit(2);
  }
}
