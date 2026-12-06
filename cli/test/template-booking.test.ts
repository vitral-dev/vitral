// templates/booking, tested here because the template is copied to other repositories and has no test
// setup of its own:
//   - the file checks (no engine): every function and file-level name has the `res` prefix, the scene
//     uses no clock or randomness and does not import, every list is bounded and every read of one row
//     passes `{ tenantId }`, the README names files and functions that exist, the LICENSE is the
//     scenes-repo one;
//   - the engine part starts `target/debug/vitral` with `templates/scenes-repo/scenes/members.ts` and
//     `templates/booking/scenes/*` in one folder, on its own database (like template-crm.test.ts): the
//     engine's strict access check, the scenes-repo neighbor test, a flow through services, opening
//     hours, slots, bookings, cancelling and the server-key functions, two concurrent bookings of one
//     slot (exactly one wins), the reminder sweep through the real job worker (and a lost sweep, a batch
//     of more than 100 due reminders, and a
//     bounded queue), tenant isolation of live subscriptions, and the roles of the admin-only functions.
// Without the engine binary or VITRAL_TEST_PG the engine tests are skipped. The workflow
// template-checks.yml builds the binary and runs this file with VITRAL_TEMPLATE_IT=1, which turns
// the skip into a failure.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { execFile } from "node:child_process";
import { cpSync, existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { es256Key, jwksOf, signJwt, type TestKey } from "../../client/auth/test/es256.ts";
import { psql, startServer, type TestServer } from "../../client/auth/test/server.ts";
import { vitralDebugBin } from "../../client/test/spawn-engine.ts";
import { VitralClient, type Json } from "../../client/vitral.ts";

const repo = fileURLToPath(new URL("../..", import.meta.url));
const booking = join(repo, "templates/booking");
const scenesRepo = join(repo, "templates/scenes-repo");
const NEIGHBOR = join(scenesRepo, "scripts/neighbor-test.mjs");

// A dummy token for this test's own engine. Not a secret.
const ADMIN_TOKEN = "admin-token-for-template-booking-0123456789";

const sceneFiles = readdirSync(join(booking, "scenes")).filter((f) => f.endsWith(".ts"));
const source = (file: string) => readFileSync(join(booking, "scenes", file), "utf8");

/** Runs a command and returns its exit code and output, whatever the code. */
function run(cmd: string, args: string[], env: Record<string, string> = {}): Promise<{ code: number; out: string; err: string }> {
  return new Promise((resolveDone) => {
    execFile(cmd, args, { cwd: repo, env: { ...process.env, ...env }, timeout: 120_000 }, (error, stdout, stderr) => {
      const code = error === null ? 0 : typeof error.code === "number" ? error.code : 1;
      resolveDone({ code, out: String(stdout), err: String(stderr) });
    });
  });
}

/** Source without comments and string contents, so a rule is checked against code only. */
function codeOnly(text: string): string {
  return text
    .replace(/\/\*[\s\S]*?\*\//g, "")
    .replace(/\/\/[^\n]*/g, "")
    .replace(/`(?:\\[\s\S]|[^`\\])*`/g, "``")
    .replace(/"(?:\\.|[^"\\\n])*"/g, '""');
}

/** Names of the functions a scene file registers: `query("name", ...)`, `internalMutation("name", ...)`, ... */
function functionNames(text: string): { name: string; kind: string }[] {
  return [...text.matchAll(/^(query|mutation|action|internalQuery|internalMutation|internalAction)\(\s*"([^"]+)"/gm)].map((m) => ({
    kind: m[1]!,
    name: m[2]!,
  }));
}

/** The access mode each public function must have. */
const ADMIN_ONLY = /^res(Service(Create|Update)|SettingsSet)$/;
const SERVER_ONLY = /^resCustomer/;
const expectedMode = (name: string) => (ADMIN_ONLY.test(name) ? "role" : SERVER_ONLY.test(name) ? "server" : "member");

// ---- the files (no engine) --------------------------------------------------------------------

describe("templates/booking files", () => {
  test("it has scenes, a README and the scenes-repo LICENSE", () => {
    expect(sceneFiles.length).toBeGreaterThan(0);
    expect(existsSync(join(booking, "README.md"))).toBe(true);
    expect(readFileSync(join(booking, "LICENSE"), "utf8")).toBe(readFileSync(join(scenesRepo, "LICENSE"), "utf8"));
  });

  test("every function name and every file-level name has the res prefix", () => {
    for (const file of sceneFiles) {
      const text = source(file);
      const names = functionNames(text);
      expect(names.length).toBeGreaterThan(5);
      expect({ file, loose: names.filter((n) => !n.name.startsWith("res")) }).toEqual({ file, loose: [] });
      const code = codeOnly(text);
      const topLevel = [...code.matchAll(/^(?:async\s+)?(?:function\*?|const|let|var|class)\s+([A-Za-z_$][\w$]*)/gm)].map((m) => m[1]!);
      expect(topLevel.length).toBeGreaterThan(5);
      const loose = topLevel.filter((n) => !n.startsWith("res") && !n.startsWith("RES_"));
      expect({ file, loose }).toEqual({ file, loose: [] });
    }
  });

  test("no name collides with the members scene it is copied next to", () => {
    const members = readFileSync(join(scenesRepo, "scenes/members.ts"), "utf8");
    const theirs = new Set([...functionNames(members).map((n) => n.name), ...[...codeOnly(members).matchAll(/^(?:async\s+)?(?:function|const)\s+(\w+)/gm)].map((m) => m[1]!)]);
    for (const file of sceneFiles) {
      for (const { name } of functionNames(source(file))) expect(theirs.has(name)).toBe(false);
    }
  });

  test("a scene file has no clock, no randomness, no network, no import and no idempotencyKey", () => {
    for (const file of sceneFiles) {
      const code = codeOnly(source(file));
      expect({ file, hit: /\bDate\b|Math\.random|\bcrypto\b|\bfetch\b|\bIntl\b|idempotencyKey|^\s*import\b|\brequire\(/m.exec(code)?.[0] ?? null }).toEqual({ file, hit: null });
    }
  });

  test("every public function declares access: member, server, or the admin role", () => {
    for (const file of sceneFiles) {
      const text = source(file);
      const publicFns = functionNames(text).filter((n) => !n.kind.startsWith("internal"));
      expect(publicFns.length).toBeGreaterThan(5);
      for (const { name } of publicFns) {
        const start = text.indexOf(`("${name}"`);
        const next = text.indexOf("\n});", start);
        const block = text.slice(start, next);
        const want = { member: 'access: "member"', server: 'access: "server"', role: 'access: { role: ["admin"] }' }[expectedMode(name)]!;
        expect({ name, access: block.includes(`\n  ${want},\n`) }).toEqual({ name, access: true });
      }
    }
  });

  test("every list is bounded and every read, patch and delete of one row passes the tenant", () => {
    for (const file of sceneFiles) {
      const code = codeOnly(source(file));
      // A query chain runs to the `;` that ends the statement, or to a `)` that closes its call.
      const chains = [...code.matchAll(/ctx\.db\s*\.query\([^;]*?\.(?:list|collect|first|unique|paginate)\(/g)].map((m) => m[0]);
      expect(chains.length).toBeGreaterThan(5);
      for (const chain of chains) expect({ chain, bounded: /\.take\(|\.first\(|\.unique\(|\.paginate\(/.test(chain) }).toEqual({ chain, bounded: true });
      for (const chain of chains) expect({ chain, tenantFirst: /tenantId/.test(chain) }).toEqual({ chain, tenantFirst: true });
      const byId = [...code.matchAll(/ctx\.db\.(?:get|patch|delete)\([^;]*;/g)].map((m) => m[0]);
      expect(byId.length).toBeGreaterThan(5);
      for (const call of byId) expect({ call, tenant: /\{ tenantId/.test(call) }).toEqual({ call, tenant: true });
      for (const m of code.matchAll(/^index\(\s*"[^"]+",\s*"[^"]+",\s*(\[[^\]]*\])/gm)) expect(m[1]!.startsWith('["tenantId"')).toBe(true);
    }
  });

  test("the README names files and functions that exist", () => {
    const readme = readFileSync(join(booking, "README.md"), "utf8");
    const known = new Set(sceneFiles.flatMap((f) => functionNames(source(f)).map((n) => n.name)));
    for (const span of [...readme.matchAll(/`([^`\n]+)`/g)].map((m) => m[1]!.trim())) {
      if (/^res[A-Z]\w*$/.test(span)) expect({ span, known: known.has(span) }).toEqual({ span, known: true });
      if (/^[A-Za-z0-9_.][A-Za-z0-9_./-]*\.(ts|md)$/.test(span) && !span.includes("*")) {
        const found = [booking, join(booking, "scenes"), scenesRepo, join(scenesRepo, "scenes"), repo].some((dir) => existsSync(resolve(dir, span)));
        expect({ span, found }).toEqual({ span, found: true });
      }
    }
    for (const link of [...readme.matchAll(/\]\(([^)\s]+)\)/g)].map((m) => m[1]!).filter((t) => !/^([a-z][a-z0-9+.-]*:|#)/i.test(t))) {
      expect({ link, found: existsSync(resolve(booking, link.replace(/#.*$/, ""))) }).toEqual({ link, found: true });
    }
    // Every public function is described, and the limits of the template are stated.
    for (const { name, kind } of functionNames(source("booking.ts"))) {
      if (!kind.startsWith("internal")) expect({ name, described: readme.includes(`\`${name}\``) }).toEqual({ name, described: true });
    }
    expect(readme).toContain("members.ts");
    expect(readme).toContain("LICENSE");
    expect(readme.toLowerCase()).toContain("daylight saving");
  });

  test("the scenes-repo texts point at the template by its public URL", () => {
    for (const file of ["AGENTS.md", ".agents/skills/vitral-db/SKILL.md"]) {
      expect({ file, url: readFileSync(join(scenesRepo, file), "utf8").includes("https://github.com/vitral-dev/vitral/tree/main/templates/booking") }).toEqual({ file, url: true });
    }
  });
});

// ---- against a real engine --------------------------------------------------------------------

const SKIP = vitralDebugBin() === null || process.env.VITRAL_TEST_PG === undefined;
const REQUIRED = process.env.VITRAL_TEMPLATE_IT === "1";

test.skipIf(!(REQUIRED && SKIP))("VITRAL_TEMPLATE_IT=1 needs the engine binary and VITRAL_TEST_PG", () => {
  throw new Error(
    `VITRAL_TEMPLATE_IT=1 but ${vitralDebugBin() === null ? "target/debug/vitral was not built" : "VITRAL_TEST_PG is not set"}: refusing to skip the template engine tests`,
  );
});

const ISSUER = "https://issuer.test";
const AUDIENCE = "vitral-booking-test";
/** The `tokenIdentifier` the engine builds for the JWT of `sub`. */
const uid = (sub: string) => `${ISSUER}|${sub}`;

const MIN = 60_000;
const DAY = 86_400_000;
/** The UTC day number of a time (days since 1970-01-01). */
const dayOf = (ms: number) => Math.floor(ms / DAY);
/** A time of day, in UTC ms, on `day` (valid for a team whose offset is 0). */
const at = (day: number, hour: number, minute = 0) => day * DAY + (hour * 60 + minute) * MIN;
/** The next multiple of five minutes at least `ms` from now. */
const slotAfter = (ms: number) => Math.ceil((Date.now() + ms) / (5 * MIN)) * 5 * MIN;
/** Open all day, every day. */
const ALL_DAY = Array.from({ length: 7 }, () => [{ openMin: 0, closeMin: 1440 }]);

interface Reply {
  status: number;
  ok: boolean;
  value: any;
  error: string;
}

describe.skipIf(SKIP)("templates/booking against a real engine", () => {
  let root: string;
  let scenesDir: string;
  let server: TestServer;
  let key: TestKey;
  let projectKey: string;
  const tokens = new Map<string, string>();
  const clients: VitralClient[] = [];

  const post = async (route: string, token: string, fn: string, args: Record<string, unknown>): Promise<Reply> => {
    const res = await fetch(`${server.httpUrl}${route}`, {
      method: "POST",
      headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
      body: JSON.stringify({ path: fn, args, format: "json" }),
    });
    const body = (await res.json()) as { status?: string; value?: unknown; errorMessage?: string };
    return { status: res.status, ok: body.status === "success", value: body.value, error: body.errorMessage ?? "" };
  };
  const query = (who: string, fn: string, args: Record<string, unknown>) => post("/api/query", tokens.get(who) ?? who, fn, args);
  const mutate = (who: string, fn: string, args: Record<string, unknown>) => post("/api/mutation", tokens.get(who) ?? who, fn, args);
  /** A call that must succeed; returns its value. */
  const must = async (reply: Promise<Reply>) => {
    const r = await reply;
    expect({ ok: r.ok, error: r.error }).toEqual({ ok: true, error: "" });
    return r.value;
  };
  const sql = async (text: string) => (await psql(server.dbUrl, ["-tAc", text])).trim();
  const waitFor = async (what: string, check: () => Promise<boolean> | boolean, ms = 20_000) => {
    const end = Date.now() + ms;
    while (Date.now() < end) {
      if (await check()) return;
      await Bun.sleep(100);
    }
    throw new Error(`timed out waiting for ${what}`);
  };
  const client = (who: string) => {
    const c = new VitralClient(server.wsUrl);
    c.setAuth(() => tokens.get(who) ?? null);
    clients.push(c);
    return c;
  };
  const scopedKey = async (tenant: string, name: string) => {
    const res = await fetch(`${server.httpUrl}/admin/keys`, {
      method: "POST",
      headers: { authorization: `Bearer ${ADMIN_TOKEN}`, "content-type": "application/json" },
      body: JSON.stringify({ name, tenant }),
    });
    expect(res.status).toBe(201);
    return ((await res.json()) as { key: string }).key;
  };
  /** Opening hours, clock and reminder setting of a team, set by `who` (an admin). */
  const configure = (who: string, tenantId: string, over: Record<string, unknown> = {}) =>
    must(mutate(who, "resSettingsSet", { tenantId, utcOffsetMin: 0, slotStepMin: 5, remindBeforeMin: 60, hours: ALL_DAY, ...over }));
  const service = async (who: string, tenantId: string, name: string, durationMin: number, bufferMin = 0) =>
    (await must(mutate(who, "resServiceCreate", { tenantId, name, durationMin, bufferMin }))).id as string;
  const slots = async (who: string, tenantId: string, serviceId: string, day: number) =>
    ((await must(query(who, "resSlots", { tenantId, serviceId, day }))) as { slots: number[] }).slots;

  beforeAll(async () => {
    root = mkdtempSync(join(tmpdir(), "vitral-template-booking-"));
    // What a developer's scenes folder has after following the README: members.ts and the booking scenes.
    scenesDir = join(root, "scenes");
    cpSync(join(scenesRepo, "scenes/members.ts"), join(scenesDir, "members.ts"));
    cpSync(join(booking, "scenes"), scenesDir, { recursive: true });
    key = await es256Key("booking-test");
    writeFileSync(
      join(scenesDir, "auth.config.json"),
      JSON.stringify({ providers: [{ issuer: ISSUER, applicationID: AUDIENCE, jwksJson: jwksOf(key) }] }),
    );
    // startServer appends 32 hex chars to the prefix and the engine rejects database names over 48 bytes.
    server = await startServer({ dbPrefix: "vitral_bk_", env: { SCENES_DIR: scenesDir, VITRAL_ADMIN_TOKEN: ADMIN_TOKEN } });

    const issued = await fetch(`${server.httpUrl}/admin/keys`, {
      method: "POST",
      headers: { authorization: `Bearer ${ADMIN_TOKEN}`, "content-type": "application/json" },
      body: JSON.stringify({ name: "booking-test-project" }),
    });
    expect(issued.status).toBe(201);
    projectKey = ((await issued.json()) as { key: string }).key;

    const now = Math.floor(Date.now() / 1000);
    for (const sub of ["admin-a", "member-a", "stranger", "admin-b"]) {
      tokens.set(sub, await signJwt(key, { iss: ISSUER, aud: AUDIENCE, sub, iat: now, exp: now + 3600 }));
    }
    // The first admin of each tenant comes from a project key, as in docs/operations/members.md.
    // Tenants: a (the flow and the concurrency test), b (the neighbor), h (opening hours), r (reminders), q (a batch of reminders).
    const seed = [
      ["a", "admin-a", "admin"],
      ["a", "member-a", "member"],
      ["b", "admin-b", "admin"],
      ["h", "admin-a", "admin"],
      ["r", "admin-a", "admin"],
      ["r", "member-a", "member"],
      ["q", "admin-a", "admin"],
      ["q", "member-a", "member"],
    ] as const;
    for (const [tenantId, sub, role] of seed) await must(mutate(projectKey, "memberAdd", { tenantId, userId: uid(sub), role }));
  }, 240_000);

  afterAll(async () => {
    for (const c of clients) c.clearAuth();
    await server?.stop();
    if (root) rmSync(root, { recursive: true, force: true });
  }, 60_000);

  // (1)
  test("the engine's strict access check passes: staff are member, services and hours are admin, customers are server", async () => {
    const bin = vitralDebugBin()!;
    const r = await run(bin, ["access", "check", scenesDir, "--strict"], { DATABASE_URL: server.dbUrl });
    expect({ code: r.code, err: r.err }).toEqual({ code: 0, err: "" });
    expect(r.out).not.toContain("MISSING");
    expect(r.out).toContain("without access=0");
    const modes = new Map(r.out.split("\n").map((l) => l.split("\t")).filter((c) => c.length >= 3).map((c) => [c[0]!, c[2]!]));
    const expected = new Map<string, string>();
    for (const { name, kind } of functionNames(source("booking.ts"))) {
      if (!kind.startsWith("internal")) expected.set(name, expectedMode(name));
    }
    expect(expected.size).toBeGreaterThan(10);
    for (const [name, mode] of expected) expect({ name, mode: modes.get(name) }).toEqual({ name, mode });
    // No function is open to the public, and the sweep is a job only: not listed as a public function.
    expect([...modes.values()].filter((m) => m === "public" || m === "custom")).toEqual([]);
    expect(modes.has("resReminderSweep")).toBe(false);
  }, 120_000);

  // (2)
  test("the scenes-repo neighbor test passes: tenant b is refused in every member and server function", async () => {
    const r = await run("node", [NEIGHBOR, "--url", server.httpUrl], { VITRAL_ADMIN_TOKEN: ADMIN_TOKEN });
    expect({ code: r.code, err: r.err }).toEqual({ code: 0, err: "" });
    const refused = functionNames(source("booking.ts")).filter((n) => !n.kind.startsWith("internal") && !ADMIN_ONLY.test(n.name));
    // The gate of "member" names the tenant; the gate of "server" says only `no access`. Anchored at the end
    // of the line, so `no access to this tenant` does not pass for a "server" function.
    for (const { name } of refused) {
      const message = expectedMode(name) === "server" ? "no access" : "no access to this tenant";
      expect(r.out).toMatch(new RegExp(`^REFUSED +${name} \\(.*\\): ${message}$`, "m"));
    }
    for (const name of ["resServiceCreate", "resServiceUpdate", "resSettingsSet"]) {
      expect(r.out).toMatch(new RegExp(`NOT COVERED +${name} .*needs a user identity`));
    }
    expect(r.out).toContain(`summary: ${refused.length + 1} refused, 0 leak, 0 allowed, 6 not covered`); // + membersList; 3 here and 3 of members.ts
  }, 120_000);

  // (3)
  test("a flow: services, hours, slots, bookings that cannot overlap, cancelling, completing, and the server-key functions", async () => {
    const t = "a";
    const admin = "admin-a";
    const me = "member-a";
    const D = dayOf(Date.now()) + 1; // tomorrow, UTC (the team's offset is 0)

    // Nothing is configured yet.
    expect(await must(query(me, "resSettingsGet", { tenantId: t }))).toBeNull();
    expect(await must(query(me, "resDay", { tenantId: t, day: D }))).toEqual([]);

    // Settings that make no sense are refused and nothing is stored.
    const bad: [Record<string, unknown>, string][] = [
      [{ hours: ALL_DAY.slice(0, 6) }, "seven days"],
      [{ hours: ALL_DAY.map((d, i) => (i === 2 ? [{ openMin: 600, closeMin: 600 }] : d)) }, "open before it closes"],
      [{ hours: ALL_DAY.map((d, i) => (i === 2 ? [{ openMin: 0, closeMin: 700 }, { openMin: 600, closeMin: 900 }] : d)) }, "in order and not overlap"],
      [{ hours: ALL_DAY.map((d, i) => (i === 2 ? [{ openMin: 0, closeMin: 1441 }] : d)) }, "closeMin must be a whole number"],
      [{ slotStepMin: 3 }, "slotStepMin must be"],
      [{ slotStepMin: 7.5 }, "slotStepMin must be"],
      [{ utcOffsetMin: 100_000 }, "utcOffsetMin must be"],
      [{ remindBeforeMin: -1 }, "remindBeforeMin must be"],
      [{ remindBeforeMin: 1e300 }, "remindBeforeMin must be"],
    ];
    for (const [over, message] of bad) {
      const r = await mutate(admin, "resSettingsSet", { tenantId: t, utcOffsetMin: 0, slotStepMin: 5, remindBeforeMin: 60, hours: ALL_DAY, ...over });
      expect({ over, ok: r.ok, error: r.error.includes(message) }).toEqual({ over, ok: false, error: true });
    }
    expect(await sql(`select count(*) from documents where table_name = 'res_settings' and tenant_id = 'a'`)).toBe("0");

    // Without opening hours there are no slots and nothing can be booked.
    const cut = await service(admin, t, "Cut", 30, 10);
    const color = await service(admin, t, "Color", 60, 0);
    expect(await slots(me, t, cut, D)).toEqual([]);
    expect((await mutate(me, "resBook", { tenantId: t, serviceId: cut, startAt: at(D, 10), customerName: "Ada", customerContact: "ada" })).error).toBe("the opening hours are not set");
    await configure(admin, t);
    expect(((await must(query(me, "resServicesList", { tenantId: t }))) as { name: string }[]).map((s) => s.name)).toEqual(["Color", "Cut"]);
    expect((await mutate(admin, "resServiceCreate", { tenantId: t, name: "Zero", durationMin: 0 })).error).toContain("durationMin must be");
    expect((await mutate(admin, "resServiceCreate", { tenantId: t, name: "Long", durationMin: 600 })).error).toContain("durationMin must be");
    expect((await mutate(admin, "resServiceCreate", { tenantId: t, name: " ", durationMin: 30 })).error).toContain("name is required");

    // A day of slots: every 5 minutes, the 30-minute service must end by midnight.
    const free = await slots(me, t, cut, D);
    expect(free.length).toBe(283);
    expect(free[0]).toBe(at(D, 0));
    expect(free.at(-1)).toBe(at(D, 23, 30));

    // Book 10:00 as staff. The service ends 10:30; its 10-minute buffer keeps the calendar busy until 10:40.
    const first = await must(mutate(me, "resBook", { tenantId: t, serviceId: cut, startAt: at(D, 10), customerName: "Ada", customerContact: "ada@example.test" }));
    expect(first.startAt).toBe(at(D, 10));
    expect(first.endAt).toBe(at(D, 10, 30));
    const after1 = await slots(me, t, cut, D);
    expect(after1.length).toBe(283 - 15); // 09:25 to 10:35
    expect(after1).not.toContain(at(D, 10, 35));
    expect(after1).toContain(at(D, 10, 40));
    expect(after1).toContain(at(D, 9, 20)); // ends 09:50, its buffer ends 10:00, the booking starts at 10:00

    // Overlaps are refused, the adjacent slots are not.
    for (const startAt of [at(D, 10), at(D, 10, 5), at(D, 10, 35), at(D, 9, 25)]) {
      const r = await mutate(me, "resBook", { tenantId: t, serviceId: cut, startAt, customerName: "Bo", customerContact: "bo" });
      expect({ startAt, ok: r.ok, error: r.error }).toEqual({ startAt, ok: false, error: "that time is not available" });
    }
    // A longer service overlaps by its own length: Color at 09:30 would run into the 10:00 booking.
    expect((await mutate(me, "resBook", { tenantId: t, serviceId: color, startAt: at(D, 9, 30), customerName: "Bo", customerContact: "bo" })).error).toBe("that time is not available");
    const second = await must(mutate(me, "resBook", { tenantId: t, serviceId: cut, startAt: at(D, 10, 40), customerName: "Cy", customerContact: "+000 111" }));
    const early = await must(mutate(me, "resBook", { tenantId: t, serviceId: cut, startAt: at(D, 9, 20), customerName: "Di", customerContact: "di" }));
    expect(await slots(me, t, cut, D)).not.toContain(at(D, 8, 45));
    expect(await slots(me, t, cut, D)).toContain(at(D, 8, 40));

    // Times that are not slots, not in the future or not sane times are refused, and nothing is stored.
    const refusals: [unknown, string][] = [
      [at(D, 12, 2), "not an opening slot"],
      [at(D, 12) + 1, "not an opening slot"],
      [Date.now() - DAY, "startAt must be a time in milliseconds"],
      [Date.now() + 400 * DAY, "startAt must be a time in milliseconds"],
      [1e300, "startAt must be a time in milliseconds"],
      [-5, "startAt must be a time in milliseconds"],
      [1.5, "startAt must be a time in milliseconds"],
    ];
    for (const [startAt, message] of refusals) {
      const r = await mutate(me, "resBook", { tenantId: t, serviceId: cut, startAt, customerName: "Eve", customerContact: "eve" });
      expect({ startAt, ok: r.ok, error: r.error.includes(message) }).toEqual({ startAt, ok: false, error: true });
    }
    expect((await mutate(me, "resBook", { tenantId: t, serviceId: cut, startAt: at(D, 12), customerName: " ", customerContact: "x" })).error).toBe("customerName is required");
    expect((await mutate(me, "resBook", { tenantId: t, serviceId: cut, startAt: at(D, 12), customerName: "x".repeat(201), customerContact: "x" })).error).toContain("longer than 200");
    expect((await mutate(me, "resBook", { tenantId: t, serviceId: "nope", startAt: at(D, 12), customerName: "x", customerContact: "x" })).error).toBe("service not found");
    // Days that are not days.
    for (const day of [1.5, -1, 1e9]) expect((await query(me, "resSlots", { tenantId: t, serviceId: cut, day })).error).toContain("day must be a whole number");
    expect((await query(me, "resSlots", { tenantId: t, serviceId: cut, day: D, after: 1e300 })).error).toContain("after must be a time");
    expect(await sql(`select count(*) from documents where table_name = 'res_appointments' and tenant_id = 'a'`)).toBe("3");

    // The calendar of the day: by start time, with the status; `limit` bounds it.
    const day = (await must(query(me, "resDay", { tenantId: t, day: D }))) as { id: string; startAt: number; status: string; customerName: string }[];
    expect(day.map((a) => [a.id, a.status])).toEqual([[early.id, "booked"], [first.id, "booked"], [second.id, "booked"]]);
    expect(((await must(query(me, "resDay", { tenantId: t, day: D, limit: 1 }))) as unknown[]).length).toBe(1);
    expect(((await must(query(me, "resDay", { tenantId: t, day: D + 1 }))) as unknown[]).length).toBe(0);
    expect((await must(query(me, "resAppointmentGet", { tenantId: t, appointmentId: first.id }))).customerName).toBe("Ada");
    // `after` leaves out the slots before it.
    const afterNoon = ((await must(query(me, "resSlots", { tenantId: t, serviceId: cut, day: D, after: at(D, 23) }))) as { slots: number[] }).slots;
    expect(afterNoon[0]).toBe(at(D, 23));

    // Cancelling frees the time; twice is a no-op; a finished one cannot be cancelled, nor a cancelled one completed.
    expect(await must(mutate(me, "resCancel", { tenantId: t, appointmentId: early.id }))).toEqual({ changed: true });
    expect(await must(mutate(me, "resCancel", { tenantId: t, appointmentId: early.id }))).toEqual({ changed: false });
    expect(await slots(me, t, cut, D)).toContain(at(D, 9, 20));
    expect((await mutate(me, "resComplete", { tenantId: t, appointmentId: early.id })).error).toContain("cancelled appointment cannot be completed");
    expect(await must(mutate(me, "resComplete", { tenantId: t, appointmentId: second.id }))).toEqual({ changed: true });
    expect(await must(mutate(me, "resComplete", { tenantId: t, appointmentId: second.id }))).toEqual({ changed: false });
    expect((await mutate(me, "resCancel", { tenantId: t, appointmentId: second.id })).error).toContain("finished appointment cannot be cancelled");
    // A finished appointment still holds its time.
    expect(await slots(me, t, cut, D)).not.toContain(at(D, 10, 40));
    // The freed time can be booked again.
    await must(mutate(me, "resBook", { tenantId: t, serviceId: cut, startAt: at(D, 9, 20), customerName: "Fay", customerContact: "fay" }));

    // The server-key functions: a key scoped to the team, and the project key, book for a customer.
    const keyA = await scopedKey(t, "booking-test-a");
    const customerServices = (await must(query(keyA, "resCustomerServices", { tenantId: t }))) as Record<string, unknown>[];
    expect(customerServices.map((s) => Object.keys(s).sort())).toEqual([["durationMin", "id", "name"], ["durationMin", "id", "name"]]);
    const customerSlots = await must(query(keyA, "resCustomerSlots", { tenantId: t, serviceId: color, day: D }));
    expect(Object.keys(customerSlots).sort()).toEqual(["day", "durationMin", "slots"]);
    expect(customerSlots.durationMin).toBe(60);
    expect(customerSlots.slots).not.toContain(at(D, 10)); // taken
    const booked = await must(mutate(keyA, "resCustomerBook", { tenantId: t, serviceId: color, startAt: at(D, 13), customerName: "Gus", customerContact: "gus@example.test" }));
    expect(Object.keys(booked).sort()).toEqual(["endAt", "id", "startAt"]);
    expect(await sql(`select data->>'source' || '/' || coalesce(data->>'createdBy', 'none') from documents where table_name = 'res_appointments' and id = '${booked.id}'`)).toBe("customer/none");
    expect(await sql(`select data->>'source' || '/' || (data->>'createdBy') from documents where table_name = 'res_appointments' and id = '${first.id}'`)).toBe(`staff/${uid("member-a")}`);
    expect((await mutate(keyA, "resCustomerBook", { tenantId: t, serviceId: color, startAt: at(D, 13, 30), customerName: "Hal", customerContact: "hal" })).error).toBe("that time is not available");
    await must(mutate(projectKey, "resCustomerBook", { tenantId: t, serviceId: cut, startAt: at(D, 15), customerName: "Ivy", customerContact: "ivy" }));

    // A deactivated service leaves the customer list and cannot be booked; booked appointments keep their times.
    await must(mutate(admin, "resServiceUpdate", { tenantId: t, serviceId: color, active: false }));
    expect(((await must(query(keyA, "resCustomerServices", { tenantId: t }))) as { id: string }[]).map((s) => s.id)).toEqual([cut]);
    expect((await mutate(keyA, "resCustomerBook", { tenantId: t, serviceId: color, startAt: at(D, 17), customerName: "Jo", customerContact: "jo" })).error).toBe("service not found");
    expect((await must(query(me, "resAppointmentGet", { tenantId: t, appointmentId: booked.id }))).endAt).toBe(at(D, 14));
    await must(mutate(admin, "resServiceUpdate", { tenantId: t, serviceId: color, active: true, durationMin: 90, name: "Color long" }));
    expect((await must(query(me, "resAppointmentGet", { tenantId: t, appointmentId: booked.id }))).endAt).toBe(at(D, 14));
    expect(await slots(me, t, color, D)).not.toContain(at(D, 12, 30)); // 90 minutes would run into 13:00

    // A slot late in the day blocks the calendar past midnight: the 23:30 slot of D + 1 (30 minutes, 10 of
    // buffer) is busy until 00:10, so a booking at 00:00 of D + 2 takes it away, and so does 23:25 (until 00:05).
    expect(await slots(me, t, cut, D + 1)).toEqual(expect.arrayContaining([at(D + 1, 23, 20), at(D + 1, 23, 25), at(D + 1, 23, 30)]));
    await must(mutate(me, "resBook", { tenantId: t, serviceId: cut, startAt: at(D + 2, 0), customerName: "Kit", customerContact: "kit" }));
    const lateSlots = await slots(me, t, cut, D + 1);
    expect(lateSlots).toContain(at(D + 1, 23, 20)); // ends 23:50, its buffer ends 00:00
    for (const s of [at(D + 1, 23, 25), at(D + 1, 23, 30)]) {
      expect(lateSlots).not.toContain(s);
      const r = await mutate(me, "resBook", { tenantId: t, serviceId: cut, startAt: s, customerName: "Lu", customerContact: "lu" });
      expect({ s, ok: r.ok, error: r.error }).toEqual({ s, ok: false, error: "that time is not available" });
    }
  }, 120_000);

  // (3b)
  test("opening hours: a fixed UTC offset, a lunch break, closed weekends, Monday first", async () => {
    const t = "h";
    const admin = "admin-a";
    const hour = await service(admin, t, "Hour", 60);
    // UTC+2 (minutes from local midnight), Monday to Friday 09:00-12:00 and 13:00-17:00, weekend closed, step 30.
    const weekday = [{ openMin: 540, closeMin: 720 }, { openMin: 780, closeMin: 1020 }];
    await configure(admin, t, { utcOffsetMin: 120, slotStepMin: 30, hours: [weekday, weekday, weekday, weekday, weekday, [], []] });
    // The next Monday at least two days away: day 0 is a Thursday, so a Monday has (day + 3) % 7 == 0.
    let monday = dayOf(Date.now()) + 2;
    while ((monday + 3) % 7 !== 0) monday++;
    const local = (day: number, h: number, m = 0) => day * DAY + (h * 60 + m) * MIN - 120 * MIN; // local time -> UTC ms
    const expected = [9, 9.5, 10, 10.5, 11, 13, 13.5, 14, 14.5, 15, 15.5, 16].map((h) => local(monday, Math.floor(h), (h % 1) * 60));
    const denied = await query("member-a", "resSlots", { tenantId: t, serviceId: hour, day: monday }); // member-a is no member of h
    expect({ ok: denied.ok, error: denied.error }).toEqual({ ok: false, error: "no access to this tenant" });
    const reader = "admin-a";
    expect(await slots(reader, t, hour, monday)).toEqual(expected);
    expect(await slots(reader, t, hour, monday + 4)).toHaveLength(12); // Friday
    expect(await slots(reader, t, hour, monday - 1)).toEqual([]); // Sunday
    expect(await slots(reader, t, hour, monday + 5)).toEqual([]); // Saturday
    expect(await slots(reader, t, hour, monday + 6)).toEqual([]); // Sunday

    // Booking follows the same grid: the lunch break and off-grid times are not slots.
    const book = (startAt: number) => mutate(reader, "resBook", { tenantId: t, serviceId: hour, startAt, customerName: "Kim", customerContact: "kim" });
    for (const startAt of [local(monday, 12), local(monday, 11, 30), local(monday, 8, 30), local(monday, 16, 30), local(monday + 5, 10), local(monday, 9, 10)]) {
      const r = await book(startAt);
      expect({ startAt, ok: r.ok, error: r.error }).toEqual({ startAt, ok: false, error: "that time is not an opening slot for this service" });
    }
    await must(book(local(monday, 16)));
    expect(await slots(reader, t, hour, monday)).toEqual(expected.slice(0, 10)); // 15:30 and 16:00 now overlap the booking
    expect(((await must(query(reader, "resDay", { tenantId: t, day: monday }))) as unknown[]).length).toBe(1);
    expect(((await must(query(reader, "resDay", { tenantId: t, day: monday - 1 }))) as unknown[]).length).toBe(0);
    // Changing the offset moves the local day: 14:00 UTC is 04:00 on Tuesday at UTC+14.
    await configure(admin, t, { utcOffsetMin: 840, slotStepMin: 30, hours: [weekday, weekday, weekday, weekday, weekday, [], []] });
    expect(((await must(query(reader, "resDay", { tenantId: t, day: monday }))) as unknown[]).length).toBe(0);
    expect(((await must(query(reader, "resDay", { tenantId: t, day: monday + 1 }))) as unknown[]).length).toBe(1);
  }, 120_000);

  // (4)
  test("two concurrent bookings of the same slot make exactly one appointment", async () => {
    const t = "a";
    const D = dayOf(Date.now()) + 3;
    const cutId = ((await must(query("member-a", "resServicesList", { tenantId: t }))) as { id: string; name: string }[]).find((s) => s.name === "Cut")!.id;
    const book = (who: string, fn: string, startAt: number, n: number) =>
      mutate(who, fn, { tenantId: t, serviceId: cutId, startAt, customerName: `Customer ${n}`, customerContact: `c${n}` });
    const count = (from: number, to: number) =>
      sql(`select count(*) from documents where table_name = 'res_appointments' and tenant_id = '${t}' and data->>'status' <> 'cancelled' and (data->>'startAt')::bigint >= ${from} and (data->>'startAt')::bigint < ${to}`);

    // The same start, ten requests at once, from staff and from the server-key function.
    const start = at(D, 11);
    const callers: [string, string][] = Array.from({ length: 10 }, (_, i) => (i % 2 === 0 ? ["member-a", "resBook"] : [projectKey, "resCustomerBook"]));
    const same = await Promise.all(callers.map(([who, fn], i) => book(who, fn, start, i)));
    expect(same.filter((r) => r.ok)).toHaveLength(1);
    // The others fail only because the time is taken, never with an engine error.
    expect(same.filter((r) => !r.ok).map((r) => r.error)).toEqual(Array(9).fill("that time is not available"));
    expect(await count(start, start + DAY)).toBe("1");

    // Overlapping, not identical, starts: every pair of these overlaps (each blocks 40 minutes).
    const base = at(D, 14);
    const starts = [0, 5, 10, 15, 20, 25, 30, 35].map((m) => base + m * MIN);
    const overlap = await Promise.all(starts.map((s, i) => book(i % 2 === 0 ? "member-a" : "admin-a", "resBook", s, i)));
    expect(overlap.filter((r) => r.ok)).toHaveLength(1);
    expect(overlap.filter((r) => !r.ok).map((r) => r.error)).toEqual(Array(7).fill("that time is not available"));
    expect(await count(base, base + 40 * MIN)).toBe("1");

    // Slots that do not overlap both succeed, even when they race (the engine retries the loser).
    const apart = await Promise.all([at(D, 16), at(D, 18), at(D, 20)].map((s, i) => book("member-a", "resBook", s, i)));
    expect(apart.map((r) => r.ok)).toEqual([true, true, true]);
    expect(await count(at(D, 16), at(D, 21))).toBe("3");

    // Nothing was left half done: no appointment overlaps another one that is not cancelled.
    const rows = (await sql(`select data->>'startAt' || ',' || (data->>'blockedUntil') from documents where table_name = 'res_appointments' and tenant_id = '${t}' and data->>'status' <> 'cancelled' order by (data->>'startAt')::bigint`))
      .split("\n")
      .map((l) => l.split(",").map(Number) as [number, number]);
    for (let i = 1; i < rows.length; i++) expect({ i, ok: rows[i]![0] >= rows[i - 1]![1] }).toEqual({ i, ok: true });
  }, 120_000);

  // (5)
  test("the reminder sweep marks appointments reminded through the job worker, with one job per team", async () => {
    const t = "r";
    const admin = "admin-a";
    const me = "member-a";
    await configure(admin, t, { remindBeforeMin: 60 });
    const quick = await service(admin, t, "Quick", 5);
    const book = async (startAt: number, name: string) =>
      (await must(mutate(me, "resBook", { tenantId: t, serviceId: quick, startAt, customerName: name, customerContact: name }))).id as string;
    const status = async (id: string) => (await must(query(me, "resAppointmentGet", { tenantId: t, appointmentId: id }))).status as string;
    const toRemind = async () => ((await must(query(me, "resToRemind", { tenantId: t }))) as { id: string }[]).map((a) => a.id);
    const sweeps = (status: string) => sql(`select count(*) from jobs where name = 'resReminderSweep' and status = '${status}' and args->>'tenantId' = '${t}'`);
    const pendingRuns = async () =>
      (await sql(`select (extract(epoch from run_at) * 1000)::bigint from jobs where name = 'resReminderSweep' and status = 'pending' and args->>'tenantId' = '${t}' order by run_at`))
        .split("\n")
        .filter((l) => l !== "")
        .map(Number);
    // A job's idempotency key is kept for actions only: the template sets none.
    const noKeys = async () => expect(await sql(`select count(*) from jobs where name = 'resReminderSweep' and idempotency_key is not null`)).toBe("0");

    expect(await toRemind()).toEqual([]);
    // Half an hour away with a reminder an hour before: due at once. The booking schedules the sweep in the
    // same transaction, and the worker marks it.
    const a = await book(slotAfter(30 * MIN), "A");
    expect(await status(a)).toBe("booked");
    await waitFor("the appointment to be reminded", async () => (await toRemind()).includes(a));
    expect(await status(a)).toBe("reminded");
    const row = await sql(`select data->>'remindedAt' is not null from documents where table_name = 'res_appointments' and id = '${a}'`);
    expect(row).toBe("t");
    await waitFor("the first sweep to finish", async () => (await sweeps("done")) === "1" && (await sweeps("pending")) === "0");

    // Appointments days away: one pending sweep for all of them, due within a day, never one per appointment.
    const far: string[] = [];
    for (const days of [5, 6, 7, 9, 12]) far.push(await book(slotAfter(days * DAY), `Far ${days}`));
    expect(await sweeps("pending")).toBe("1");
    let runs = await pendingRuns();
    expect(runs).toHaveLength(1);
    expect(runs[0]!).toBeLessThanOrEqual(Date.now() + DAY + 60_000);
    expect(runs[0]!).toBeGreaterThan(Date.now() + DAY - 120_000);
    for (const id of far) expect(await status(id)).toBe("booked");
    expect(await toRemind()).toEqual([a]);
    expect(Number(await sql(`select (data->>'nextAt')::bigint from documents where table_name = 'res_sweeps' and tenant_id = '${t}'`))).toBe(runs[0]!);

    // A reminder due before the pending sweep adds one job, due at the reminder time.
    const soonStart = slotAfter(3 * 60 * MIN);
    const soon = await book(soonStart, "Soon");
    runs = await pendingRuns();
    expect(runs).toHaveLength(2);
    expect(Math.abs(runs[0]! - (soonStart - 60 * MIN))).toBeLessThan(1000);
    expect(runs.every((r) => r <= Date.now() + DAY + 60_000)).toBe(true);
    expect(await status(soon)).toBe("booked");
    await noKeys();

    // Every sweep job fails for good: the recorded time is in the past and no job is left.
    await sql(`update jobs set status = 'failed' where name = 'resReminderSweep' and status = 'pending' and args->>'tenantId' = '${t}'`);
    await sql(`update documents set data = jsonb_set(data, '{nextAt}', to_jsonb(${Date.now() - 3_600_000}::bigint)) where table_name = 'res_sweeps' and tenant_id = '${t}'`);
    expect(await sweeps("pending")).toBe("0");
    // The next booking replaces the lost sweep and its appointment is reminded.
    const g = await book(slotAfter(20 * MIN), "G");
    await waitFor("the appointment to be reminded after the lost sweep", async () => (await toRemind()).includes(g));
    expect((await toRemind()).sort()).toEqual([a, g].sort());
    expect(await status(soon)).toBe("booked"); // its reminder is two hours away: the sweep left it alone

    // Staff take the appointments off the list by completing or cancelling them.
    await must(mutate(me, "resComplete", { tenantId: t, appointmentId: a }));
    await must(mutate(me, "resCancel", { tenantId: t, appointmentId: g }));
    expect(await toRemind()).toEqual([]);
    // A cancelled appointment frees its slot and the sweep never marks it again.
    expect(await status(g)).toBe("cancelled");
  }, 120_000);

  // (5b)
  test("a sweep with more than one batch of due reminders runs again until all are marked", async () => {
    const t = "q";
    const admin = "admin-a";
    const me = "member-a";
    const D = dayOf(Date.now()) + 1;
    const quick = await service(admin, t, "Quick", 5);
    const book = (startAt: number, n: number) =>
      must(mutate(me, "resBook", { tenantId: t, serviceId: quick, startAt, customerName: `C${n}`, customerContact: `c${n}` }));
    const toRemind = async () => ((await must(query(me, "resToRemind", { tenantId: t, limit: 200 }))) as { id: string }[]).length;
    const sweeps = async (status: string) => Number(await sql(`select count(*) from jobs where name = 'resReminderSweep' and status = '${status}' and args->>'tenantId' = '${t}'`));

    // One booking that is not due makes the team's sweep record and job (a day away). Then both are taken
    // away, so that the due appointments below pile up without a sweep running between two bookings.
    await configure(admin, t, { remindBeforeMin: 0 });
    await book(at(D + 3, 10), 0);
    await sql(`update jobs set status = 'failed' where name = 'resReminderSweep' and status = 'pending' and args->>'tenantId' = '${t}'`);
    await sql(`update documents set data = jsonb_set(data, '{nextAt}', to_jsonb(${Date.now() - 60_000}::bigint)) where table_name = 'res_sweeps' and tenant_id = '${t}'`);
    // The recorded sweep is a minute late, which is not yet taken as lost: these bookings schedule nothing.
    await configure(admin, t, { remindBeforeMin: 7 * 24 * 60 });
    const due = 105;
    for (let i = 1; i <= due; i++) await book(at(D, 0) + (i - 1) * 5 * MIN, i);
    expect(await sweeps("pending")).toBe(0);
    expect(await toRemind()).toBe(0);

    // The sweep is now taken as lost; the next booking replaces it. It is due at once, as are the other 105:
    // the sweep marks 100, sees a full batch, and runs again for the rest.
    await sql(`update documents set data = jsonb_set(data, '{nextAt}', to_jsonb(${Date.now() - 3_600_000}::bigint)) where table_name = 'res_sweeps' and tenant_id = '${t}'`);
    await book(at(D, 0) + due * 5 * MIN, due + 1);
    await waitFor("all the due appointments to be reminded", async () => (await toRemind()) === due + 1, 60_000);
    expect(await toRemind()).toBe(due + 1);
    expect(await sweeps("done")).toBeGreaterThanOrEqual(2); // 100, then the rest
  }, 180_000);

  // (6)
  test("a change in tenant b does not wake or alter tenant a's calendar, and a cannot read or write b", async () => {
    const D = dayOf(Date.now()) + 5;
    const cutA = ((await must(query("member-a", "resServicesList", { tenantId: "a" }))) as { id: string; name: string }[]).find((s) => s.name === "Cut")!.id;
    const seenDay: Json[] = [];
    const seenSlots: Json[] = [];
    const seenB: Json[] = [];
    const a = client("member-a");
    const b = client("admin-b");
    const stopDay = a.subscribe("resDay", { tenantId: "a", day: D }, (r) => seenDay.push(r));
    const stopSlots = a.subscribe("resSlots", { tenantId: "a", serviceId: cutA, day: D }, (r) => seenSlots.push(r));
    // b's settings do not exist yet: its day is empty.
    const stopB = b.subscribe("resDay", { tenantId: "b", day: D }, (r) => seenB.push(r));
    try {
      await waitFor("the first results", () => seenDay.length >= 1 && seenSlots.length >= 1 && seenB.length >= 1);
      const openedDay = seenDay.length;
      const openedSlots = seenSlots.length;
      expect(seenDay.at(-1)).toEqual([]);

      await configure("admin-b", "b");
      const serviceB = await service("admin-b", "b", "Only in b", 30);
      const apptB = (await must(mutate("admin-b", "resBook", { tenantId: "b", serviceId: serviceB, startAt: at(D, 10), customerName: "Bea", customerContact: "bea" }))).id as string;
      await waitFor("b's own subscription to see its appointment", () => (seenB.at(-1) as { id: string }[]).some((x) => x.id === apptB));
      await must(mutate("admin-b", "resCancel", { tenantId: "b", appointmentId: apptB }));
      await Bun.sleep(300);
      // b has had its own updates, a has had none.
      expect(seenDay.length).toBe(openedDay);
      expect(seenSlots.length).toBe(openedSlots);

      // Control: a booking in a does reach a.
      const apptA = (await must(mutate("member-a", "resBook", { tenantId: "a", serviceId: cutA, startAt: at(D, 10), customerName: "Cy", customerContact: "cy" }))).id as string;
      await waitFor("a's subscription to see its appointment", () => (seenDay.at(-1) as { id: string }[]).some((x) => x.id === apptA));
      await waitFor("a's slots to lose the booked time", () => !(seenSlots.at(-1) as { slots: number[] }).slots.includes(at(D, 10)));

      // a's member cannot read or write b, and cannot reach b's rows by id through a.
      const apptB2 = (await must(mutate("admin-b", "resBook", { tenantId: "b", serviceId: serviceB, startAt: at(D, 11), customerName: "Bo", customerContact: "bo" }))).id as string;
      for (const reply of [
        query("member-a", "resDay", { tenantId: "b", day: D }),
        query("member-a", "resSlots", { tenantId: "b", serviceId: serviceB, day: D }),
        query("member-a", "resToRemind", { tenantId: "b" }),
        mutate("member-a", "resCancel", { tenantId: "b", appointmentId: apptB2 }),
        mutate("member-a", "resBook", { tenantId: "b", serviceId: serviceB, startAt: at(D, 12), customerName: "x", customerContact: "x" }),
      ]) {
        const r = await reply;
        expect({ ok: r.ok, error: r.error }).toEqual({ ok: false, error: "no access to this tenant" });
      }
      const viaA = await mutate("member-a", "resCancel", { tenantId: "a", appointmentId: apptB2 });
      expect({ ok: viaA.ok, error: viaA.error }).toEqual({ ok: false, error: "appointment not found" });
      expect((await query("member-a", "resAppointmentGet", { tenantId: "a", appointmentId: apptB2 })).value).toBeNull();
      const bookB = await mutate("member-a", "resBook", { tenantId: "a", serviceId: serviceB, startAt: at(D, 12), customerName: "x", customerContact: "x" });
      expect({ ok: bookB.ok, error: bookB.error }).toEqual({ ok: false, error: "service not found" });
      expect(await sql(`select data->>'status' from documents where table_name = 'res_appointments' and id = '${apptB2}'`)).toBe("booked");

      // A server key scoped to b cannot use the customer functions of a, nor a scoped to a those of b.
      const keyB = await scopedKey("b", "booking-test-b");
      const keyA = await scopedKey("a", "booking-test-a2");
      for (const reply of [
        query(keyB, "resCustomerServices", { tenantId: "a" }),
        query(keyB, "resCustomerSlots", { tenantId: "a", serviceId: cutA, day: D }),
        mutate(keyB, "resCustomerBook", { tenantId: "a", serviceId: cutA, startAt: at(D, 13), customerName: "x", customerContact: "x" }),
        mutate(keyA, "resCustomerBook", { tenantId: "b", serviceId: serviceB, startAt: at(D, 13), customerName: "x", customerContact: "x" }),
      ]) {
        const r = await reply;
        expect({ ok: r.ok, error: r.error }).toEqual({ ok: false, error: "no access" });
      }
      // The same time in two tenants is two appointments: the calendars are separate.
      await must(mutate("admin-b", "resBook", { tenantId: "b", serviceId: serviceB, startAt: at(D, 10), customerName: "Same time", customerContact: "s" }));
    } finally {
      stopDay();
      stopSlots();
      stopB();
    }
  }, 120_000);

  // (7)
  test("who may call what: admins set services and hours, members book, only server keys use the customer functions", async () => {
    const t = "a";
    const D = dayOf(Date.now()) + 7;
    const cutId = ((await must(query("member-a", "resServicesList", { tenantId: t }))) as { id: string; name: string }[]).find((s) => s.name === "Cut")!.id;
    const before = await sql(`select count(*) from documents where tenant_id = 'a' and table_name in ('res_services', 'res_settings')`);
    const settingsBefore = await sql(`select data::text from documents where tenant_id = 'a' and table_name = 'res_settings'`);
    const keyA = await scopedKey(t, "booking-test-a3");
    const adminOnly: [string, Record<string, unknown>][] = [
      ["resServiceCreate", { name: "Hijack", durationMin: 30 }],
      ["resServiceUpdate", { serviceId: cutId, durationMin: 5 }],
      ["resSettingsSet", { utcOffsetMin: 0, slotStepMin: 5, remindBeforeMin: 0, hours: ALL_DAY }],
    ];
    // A plain member, a user who is not a member, a key scoped to the team, and another team's admin.
    for (const who of ["member-a", "stranger", keyA, "admin-b"]) {
      for (const [fn, args] of adminOnly) {
        const r = await mutate(who, fn, { tenantId: t, ...args });
        expect({ who: who === keyA ? "scoped key" : who, fn, ok: r.ok }).toEqual({ who: who === keyA ? "scoped key" : who, fn, ok: false });
        expect(r.error).toMatch(/no access/);
      }
    }
    expect(await sql(`select count(*) from documents where tenant_id = 'a' and table_name in ('res_services', 'res_settings')`)).toBe(before);
    expect(await sql(`select data::text from documents where tenant_id = 'a' and table_name = 'res_settings'`)).toBe(settingsBefore);
    // The admin and the project key can.
    await must(mutate("admin-a", "resServiceUpdate", { tenantId: t, serviceId: cutId, name: "Cut" }));
    await must(mutate(projectKey, "resServiceUpdate", { tenantId: t, serviceId: cutId, name: "Cut" }));

    // Staff functions: members and the team's key, not strangers and not another team's admin.
    for (const who of ["stranger", "admin-b"]) {
      for (const reply of [
        query(who, "resDay", { tenantId: t, day: D }),
        query(who, "resSlots", { tenantId: t, serviceId: cutId, day: D }),
        mutate(who, "resBook", { tenantId: t, serviceId: cutId, startAt: at(D, 10), customerName: "x", customerContact: "x" }),
      ]) {
        const r = await reply;
        expect({ who, ok: r.ok }).toEqual({ who, ok: false });
        expect(r.error).toMatch(/no access/);
      }
    }
    // The customer functions are for server keys: a signed-in user, even an admin of the team, is refused.
    for (const who of ["admin-a", "member-a", "stranger"]) {
      for (const reply of [
        query(who, "resCustomerServices", { tenantId: t }),
        query(who, "resCustomerSlots", { tenantId: t, serviceId: cutId, day: D }),
        mutate(who, "resCustomerBook", { tenantId: t, serviceId: cutId, startAt: at(D, 10), customerName: "x", customerContact: "x" }),
      ]) {
        const r = await reply;
        expect({ who, ok: r.ok }).toEqual({ who, ok: false });
        expect(r.error).toMatch(/no access/);
      }
    }
    expect(await sql(`select count(*) from documents where tenant_id = 'a' and table_name = 'res_appointments' and (data->>'startAt')::bigint >= ${at(D, 0)} and (data->>'startAt')::bigint < ${at(D + 1, 0)}`)).toBe("0");
    // A key scoped to the team passes the member functions too (docs/operations/access.md): the README says so.
    expect(((await must(query(keyA, "resDay", { tenantId: t, day: D }))) as unknown[]).length).toBe(0);
    // No credential at all is not a way in.
    const bare = await fetch(`${server.httpUrl}/api/query`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ path: "resCustomerServices", args: { tenantId: t }, format: "json" }) });
    expect(bare.ok).toBe(false);
  }, 120_000);
});
