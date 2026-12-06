// templates/crm, tested here because the template is copied to other repositories and has no test
// setup of its own:
//   - the file checks (no engine): every function and file-level name has the `crm` prefix, the scene
//     uses no clock or randomness and does not import, the README names files that exist, the
//     LICENSE is the scenes-repo one;
//   - the engine part starts `target/debug/vitral` with `templates/scenes-repo/scenes/members.ts` and
//     `templates/crm/scenes/*` in one folder, on its own database (like template-neighbor.test.ts):
//     the engine's strict access check, the scenes-repo neighbor test, a flow through companies,
//     contacts, deals, notes and tasks (an overdue task through the real job worker), tenant
//     isolation of a live subscription, and the roles of the admin-only functions.
// Without the engine binary or VITRAL_TEST_PG the engine tests are skipped. The workflow
// template-checks.yml builds the binary and runs this file with VITRAL_TEMPLATE_IT=1, which turns
// the skip into a failure.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { execFile } from "node:child_process";
import { cpSync, existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { es256Key, jwksOf, signJwt, type TestKey } from "../../client/auth/test/es256.ts";
import { psql, startServer, type TestServer } from "../../client/auth/test/server.ts";
import { vitralDebugBin } from "../../client/test/spawn-engine.ts";
import { VitralClient, type Json } from "../../client/vitral.ts";

const repo = fileURLToPath(new URL("../..", import.meta.url));
const crm = join(repo, "templates/crm");
const scenesRepo = join(repo, "templates/scenes-repo");
const NEIGHBOR = join(scenesRepo, "scripts/neighbor-test.mjs");

// A dummy token for this test's own engine. Not a secret.
const ADMIN_TOKEN = "admin-token-for-template-crm-0123456789";

const sceneFiles = readdirSync(join(crm, "scenes")).filter((f) => f.endsWith(".ts"));
const source = (file: string) => readFileSync(join(crm, "scenes", file), "utf8");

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

// ---- the files (no engine) --------------------------------------------------------------------

describe("templates/crm files", () => {
  test("it has scenes, a README and the scenes-repo LICENSE", () => {
    expect(sceneFiles.length).toBeGreaterThan(0);
    expect(existsSync(join(crm, "README.md"))).toBe(true);
    expect(readFileSync(join(crm, "LICENSE"), "utf8")).toBe(readFileSync(join(scenesRepo, "LICENSE"), "utf8"));
  });

  test("every function name and every file-level name has the crm prefix", () => {
    for (const file of sceneFiles) {
      const text = source(file);
      const names = functionNames(text);
      expect(names.length).toBeGreaterThan(5);
      expect({ file, loose: names.filter((n) => !n.name.startsWith("crm")) }).toEqual({ file, loose: [] });
      const code = codeOnly(text);
      const topLevel = [...code.matchAll(/^(?:async\s+)?(?:function\*?|const|let|var|class)\s+([A-Za-z_$][\w$]*)/gm)].map((m) => m[1]!);
      expect(topLevel.length).toBeGreaterThan(5);
      const loose = topLevel.filter((n) => !n.startsWith("crm") && !n.startsWith("CRM_"));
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

  test("a scene file has no clock, no randomness, no network and no import", () => {
    for (const file of sceneFiles) {
      const code = codeOnly(source(file));
      expect({ file, hit: /\bDate\b|Math\.random|\bcrypto\b|\bfetch\b|^\s*import\b|\brequire\(/m.exec(code)?.[0] ?? null }).toEqual({ file, hit: null });
    }
  });

  test("every public function declares access: member, or a role", () => {
    for (const file of sceneFiles) {
      const text = source(file);
      const publicFns = functionNames(text).filter((n) => !n.kind.startsWith("internal"));
      expect(publicFns.length).toBeGreaterThan(5);
      for (const { name } of publicFns) {
        const start = text.indexOf(`("${name}"`);
        const next = text.indexOf("\n});", start);
        const block = text.slice(start, next);
        expect({ name, access: /\n  access: ("member"|\{ role: \["admin"\] \}),\n/.test(block) }).toEqual({ name, access: true });
      }
    }
  });

  test("the README names files and functions that exist", () => {
    const readme = readFileSync(join(crm, "README.md"), "utf8");
    const known = new Set(sceneFiles.flatMap((f) => functionNames(source(f)).map((n) => n.name)));
    for (const span of [...readme.matchAll(/`([^`\n]+)`/g)].map((m) => m[1]!.trim())) {
      if (/^crm[A-Z]\w*$/.test(span)) expect({ span, known: known.has(span) }).toEqual({ span, known: true });
      if (/^[A-Za-z0-9_.][A-Za-z0-9_./-]*\.(ts|md)$/.test(span) && !span.includes("*")) {
        const found = [crm, join(crm, "scenes"), scenesRepo, join(scenesRepo, "scenes"), repo].some((dir) => existsSync(resolve(dir, span)));
        expect({ span, found }).toEqual({ span, found: true });
      }
    }
    for (const link of [...readme.matchAll(/\]\(([^)\s]+)\)/g)].map((m) => m[1]!).filter((t) => !/^([a-z][a-z0-9+.-]*:|#)/i.test(t))) {
      expect({ link, found: existsSync(resolve(crm, link.replace(/#.*$/, ""))) }).toEqual({ link, found: true });
    }
    // The README says what the scenes-repo agent files say it says.
    expect(readme).toContain("members.ts");
    expect(readme).toContain("LICENSE");
  });

  test("the scenes-repo texts point at the template by its public URL", () => {
    for (const file of ["AGENTS.md", ".agents/skills/vitral-db/SKILL.md"]) {
      expect({ file, url: readFileSync(join(scenesRepo, file), "utf8").includes("https://github.com/vitral-dev/vitral/tree/main/templates/crm") }).toEqual({ file, url: true });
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
const AUDIENCE = "vitral-crm-test";
/** The `tokenIdentifier` the engine builds for the JWT of `sub`. */
const uid = (sub: string) => `${ISSUER}|${sub}`;

interface Reply {
  status: number;
  ok: boolean;
  value: any;
  error: string;
}

describe.skipIf(SKIP)("templates/crm against a real engine", () => {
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

  beforeAll(async () => {
    root = mkdtempSync(join(tmpdir(), "vitral-template-crm-"));
    // What a developer's scenes folder has after following the README: members.ts and the CRM scenes.
    scenesDir = join(root, "scenes");
    cpSync(join(scenesRepo, "scenes/members.ts"), join(scenesDir, "members.ts"));
    cpSync(join(crm, "scenes"), scenesDir, { recursive: true });
    key = await es256Key("crm-test");
    writeFileSync(
      join(scenesDir, "auth.config.json"),
      JSON.stringify({ providers: [{ issuer: ISSUER, applicationID: AUDIENCE, jwksJson: jwksOf(key) }] }),
    );
    // startServer appends 32 hex chars to the prefix and the engine rejects database names over 48 bytes.
    server = await startServer({ dbPrefix: "vitral_crm_", env: { SCENES_DIR: scenesDir, VITRAL_ADMIN_TOKEN: ADMIN_TOKEN } });

    const issued = await fetch(`${server.httpUrl}/admin/keys`, {
      method: "POST",
      headers: { authorization: `Bearer ${ADMIN_TOKEN}`, "content-type": "application/json" },
      body: JSON.stringify({ name: "crm-test-project" }),
    });
    expect(issued.status).toBe(201);
    projectKey = ((await issued.json()) as { key: string }).key;

    const now = Math.floor(Date.now() / 1000);
    for (const sub of ["admin-a", "member-a", "stranger", "admin-b"]) {
      tokens.set(sub, await signJwt(key, { iss: ISSUER, aud: AUDIENCE, sub, iat: now, exp: now + 3600 }));
    }
    // The first admin of each tenant comes from a project key, as in docs/operations/members.md.
    const seed = [
      ["a", "admin-a", "admin"],
      ["a", "member-a", "member"],
      ["b", "admin-b", "admin"],
    ] as const;
    for (const [tenantId, sub, role] of seed) await must(mutate(projectKey, "memberAdd", { tenantId, userId: uid(sub), role }));
  }, 240_000);

  afterAll(async () => {
    for (const c of clients) c.clearAuth();
    await server?.stop();
    if (root) rmSync(root, { recursive: true, force: true });
  }, 60_000);

  // (1)
  test("the engine's strict access check passes: reads and writes are member, deletes and reassigns are admin", async () => {
    const bin = vitralDebugBin()!;
    const r = await run(bin, ["access", "check", scenesDir, "--strict"], { DATABASE_URL: server.dbUrl });
    expect({ code: r.code, err: r.err }).toEqual({ code: 0, err: "" });
    expect(r.out).not.toContain("MISSING");
    expect(r.out).toContain("without access=0");
    const modes = new Map(r.out.split("\n").map((l) => l.split("\t")).filter((c) => c.length >= 3).map((c) => [c[0]!, c[2]!]));
    const expected = new Map<string, string>();
    for (const { name, kind } of functionNames(source("crm.ts"))) {
      if (kind.startsWith("internal")) continue;
      expected.set(name, /^crm(Company|Contact|Deal)(Delete|Reassign)$/.test(name) ? "role" : "member");
    }
    expect(expected.size).toBeGreaterThan(15);
    for (const [name, mode] of expected) expect({ name, mode: modes.get(name) }).toEqual({ name, mode });
    // Jobs only: not listed as public functions.
    expect(modes.has("crmTaskSweep")).toBe(false);
    expect(modes.has("crmPurge")).toBe(false);
  }, 120_000);

  // (2)
  test("the scenes-repo neighbor test passes: tenant b is refused in every member function", async () => {
    const r = await run("node", [NEIGHBOR, "--url", server.httpUrl], { VITRAL_ADMIN_TOKEN: ADMIN_TOKEN });
    expect({ code: r.code, err: r.err }).toEqual({ code: 0, err: "" });
    const refused = functionNames(source("crm.ts")).filter((n) => !n.kind.startsWith("internal") && !/^crm(Company|Contact|Deal)(Delete|Reassign)$/.test(n.name));
    for (const { name } of refused) expect(r.out).toMatch(new RegExp(`REFUSED +${name} .*no access to this tenant`));
    for (const name of ["crmCompanyDelete", "crmContactDelete", "crmDealDelete", "crmContactReassign", "crmDealReassign"]) {
      expect(r.out).toMatch(new RegExp(`NOT COVERED +${name} .*needs a user identity`));
    }
    expect(r.out).toContain(`summary: ${refused.length + 1} refused, 0 leak, 0 allowed, 8 not covered`); // + membersList; 5 here and 3 of members.ts
  }, 120_000);

  // (3)
  test("a flow: company, contact, deal, stage move, notes, and a task that becomes overdue by the job worker", async () => {
    const t = "a";
    const me = "member-a";
    const company = (await must(mutate(me, "crmCompanyCreate", { tenantId: t, name: "Acme", website: "https://acme.test" }))).id as string;
    const contact = (await must(mutate(me, "crmContactCreate", { tenantId: t, name: "Ada", email: "ada@acme.test", companyId: company }))).id as string;
    const deal = (await must(mutate(me, "crmDealCreate", { tenantId: t, title: "Annual plan", contactId: contact, amountCents: 120000 }))).id as string;

    const column = async (stage: string) => (await must(query(me, "crmDealsByStage", { tenantId: t, stage }))) as { id: string; stage: string }[];
    expect((await column("lead")).map((d) => d.id)).toEqual([deal]);
    expect(await column("qualified")).toEqual([]);

    expect(await must(mutate(me, "crmDealMove", { tenantId: t, dealId: deal, stage: "qualified" }))).toEqual({ moved: true });
    expect(await must(mutate(me, "crmDealMove", { tenantId: t, dealId: deal, stage: "qualified" }))).toEqual({ moved: false });
    expect(await column("lead")).toEqual([]);
    expect((await column("qualified")).map((d) => d.id)).toEqual([deal]);
    // The stage list is fixed: anything else is refused and nothing moves.
    const bad = await mutate(me, "crmDealMove", { tenantId: t, dealId: deal, stage: "closed-ish" });
    expect(bad.ok).toBe(false);
    expect(bad.error).toContain("stage must be one of");

    await must(mutate(me, "crmNoteAdd", { tenantId: t, contactId: contact, text: "Met at the conference" }));
    await must(mutate(me, "crmNoteAdd", { tenantId: t, dealId: deal, text: "Asked for a discount" }));
    const dealNotes = (await must(query(me, "crmDealNotes", { tenantId: t, dealId: deal }))) as { text: string }[];
    expect(dealNotes.map((n) => n.text)).toEqual(["Asked for a discount"]);
    expect((await mutate(me, "crmNoteAdd", { tenantId: t, text: "orphan" })).ok).toBe(false);

    // A task due in about two seconds becomes overdue through the sweep scheduled in the same mutation.
    const soon = (await must(mutate(me, "crmTaskCreate", { tenantId: t, title: "Send the quote", dueAt: Date.now() + 2500, dealId: deal }))).id as string;
    const later = (await must(mutate(me, "crmTaskCreate", { tenantId: t, title: "Renewal call", dueAt: Date.now() + 365 * 86_400_000, contactId: contact }))).id as string;
    const done = (await must(mutate(me, "crmTaskCreate", { tenantId: t, title: "Done at once", dueAt: Date.now() + 2500, contactId: contact }))).id as string;
    expect(await must(mutate(me, "crmTaskComplete", { tenantId: t, taskId: done }))).toEqual({ done: true });
    // One sweep for the three tasks: the other two fall due after the first, so they schedule nothing.
    const sweeps = (status: string) => sql(`select count(*) from jobs where name = 'crmTaskSweep' and status = '${status}' and args->>'tenantId' = 'a'`);
    expect(await sweeps("pending")).toBe("1");
    // A job's idempotency key is kept for actions only: the template sets none.
    expect(await sql(`select count(*) from jobs where name = 'crmTaskSweep' and idempotency_key is not null`)).toBe("0");

    const due = async () => (await must(query(me, "crmTasksDue", { tenantId: t }))) as { overdue: { id: string }[]; open: { id: string }[] };
    const first = await due();
    expect(first.open.map((x) => x.id).sort()).toEqual([soon, later].sort());
    expect(first.overdue).toEqual([]);
    await waitFor("the task to become overdue", async () => (await due()).overdue.some((x) => x.id === soon));
    const after = await due();
    expect(after.overdue.map((x) => x.id)).toEqual([soon]);
    expect(after.open.map((x) => x.id)).toEqual([later]);
    // The sweep ran once and scheduled itself for the renewal call, at most a day away. The task completed
    // before its time stays done.
    await waitFor("the sweep to finish", async () => (await sweeps("done")) === "1" && (await sweeps("pending")) === "1");

    // A task due before the pending sweep schedules another one, and the old one stays queued.
    const sooner = (await must(mutate(me, "crmTaskCreate", { tenantId: t, title: "Call back", dueAt: Date.now() + 1500, contactId: contact }))).id as string;
    expect(await sweeps("pending")).toBe("2");
    await waitFor("the earlier task to become overdue", async () => (await due()).overdue.some((x) => x.id === sooner));
    await waitFor("the second sweep to finish", async () => (await sweeps("done")) === "2");
    expect((await due()).open.map((x) => x.id)).toEqual([later]);
    // Two jobs wait for the renewal call; the second to run finds the first's work done.
    expect(await sweeps("pending")).toBe("2");
    expect(await sql(`select count(*) from jobs where name = 'crmTaskSweep' and status = 'failed'`)).toBe("0");
    const doneRow = (await must(query(me, "crmContactTimeline", { tenantId: t, contactId: contact }))) as { kind: string; id: string; status?: string; text?: string }[];
    expect(doneRow.find((i) => i.id === done)?.status).toBe("done");
    expect(doneRow.find((i) => i.id === sooner)?.status).toBe("overdue");

    // A due time that is not a sane time is refused, and nothing is stored or scheduled.
    for (const dueAt of [1e300, Date.now() + 50 * 365 * 86_400_000]) {
      const wild = await mutate(me, "crmTaskCreate", { tenantId: t, title: "wild", dueAt });
      expect({ ok: wild.ok, error: wild.error }).toEqual({ ok: false, error: "dueAt must be a time in milliseconds, within ten years of now" });
    }
    expect(await sql(`select count(*) from documents where table_name = 'crm_tasks' and data->>'title' = 'wild'`)).toBe("0");

    // The timeline holds the notes (the deal's too) and the tasks of the contact, newest first.
    expect(doneRow.map((i) => i.kind).sort()).toEqual(["note", "note", "task", "task", "task", "task"]);
    const times = (await must(query(me, "crmContactTimeline", { tenantId: t, contactId: contact, limit: 2 }))) as unknown[];
    expect(times.length).toBe(2);

    const list = (await must(query(me, "crmContactsList", { tenantId: t, companyId: company }))) as { id: string }[];
    expect(list.map((c) => c.id)).toEqual([contact]);
    expect((await must(query(me, "crmContactGet", { tenantId: t, contactId: contact }))).name).toBe("Ada");
    expect(((await must(query(me, "crmCompaniesList", { tenantId: t }))) as unknown[]).length).toBe(1);

    // `companyId: null` clears the company, and a company id sets it again.
    await must(mutate(me, "crmContactUpdate", { tenantId: t, contactId: contact, companyId: null }));
    expect((await must(query(me, "crmContactGet", { tenantId: t, contactId: contact }))).companyId).toBeNull();
    expect(await must(query(me, "crmContactsList", { tenantId: t, companyId: company }))).toEqual([]);
    await must(mutate(me, "crmContactUpdate", { tenantId: t, contactId: contact, companyId: company }));
    expect((await must(query(me, "crmContactGet", { tenantId: t, contactId: contact }))).companyId).toBe(company);

    // A contact that is not in this tenant is not found, whatever the id.
    expect((await mutate(me, "crmDealCreate", { tenantId: t, title: "x", contactId: "nope" })).error).toContain("contact not found");
  }, 120_000);

  // (3b)
  test("the sweep queue stays bounded, and a sweep that failed for good is replaced", async () => {
    const t = "c";
    const me = "member-a";
    await must(mutate(projectKey, "memberAdd", { tenantId: t, userId: uid(me), role: "member" }));
    const pendingRows = async () =>
      (await sql(`select count(*), coalesce(max(extract(epoch from run_at) * 1000), 0)::bigint from jobs where name = 'crmTaskSweep' and status = 'pending' and args->>'tenantId' = '${t}'`)).split("|");
    const count = (status: string) => sql(`select count(*) from jobs where name = 'crmTaskSweep' and status = '${status}' and args->>'tenantId' = '${t}'`);
    const due = async () => (await must(query(me, "crmTasksDue", { tenantId: t }))) as { overdue: { id: string }[]; open: { id: string }[] };
    const day = 86_400_000;

    // A task due in a year: its sweep is scheduled a day from now, not a year.
    await must(mutate(me, "crmTaskCreate", { tenantId: t, title: "Renewal", dueAt: Date.now() + 365 * day }));
    let [pending, latest] = await pendingRows();
    expect(pending).toBe("1");
    expect(Number(latest)).toBeLessThanOrEqual(Date.now() + day + 60_000);

    // Near tasks one after another: each earlier sweep leaves a job behind, but none is further than a day.
    for (let i = 1; i <= 3; i++) {
      const id = (await must(mutate(me, "crmTaskCreate", { tenantId: t, title: `Near ${i}`, dueAt: Date.now() + 1200 }))).id as string;
      await waitFor("the near task to become overdue", async () => (await due()).overdue.some((x) => x.id === id));
      await waitFor("its sweep to finish", async () => (await count("done")) === String(i));
      [pending, latest] = await pendingRows();
      expect(Number(pending)).toBeLessThanOrEqual(i + 1);
      expect(Number(latest)).toBeLessThanOrEqual(Date.now() + day + 60_000);
    }
    expect(await count("failed")).toBe("0");

    // Every sweep job fails for good: the recorded time is in the past and no job is left.
    await sql(`update jobs set status = 'failed' where name = 'crmTaskSweep' and status = 'pending' and args->>'tenantId' = '${t}'`);
    await sql(`update documents set data = jsonb_set(data, '{nextAt}', to_jsonb(${Date.now() - 3_600_000}::bigint)) where table_name = 'crm_sweeps' and tenant_id = '${t}'`);
    expect(await sql(`select (data->>'nextAt')::bigint < ${Date.now() - 1_800_000} from documents where table_name = 'crm_sweeps' and tenant_id = '${t}'`)).toBe("t");
    expect((await pendingRows())[0]).toBe("0");

    // The next task replaces the lost sweep and becomes overdue.
    const id = (await must(mutate(me, "crmTaskCreate", { tenantId: t, title: "After the loss", dueAt: Date.now() + 1500 }))).id as string;
    await waitFor("the task to become overdue after the lost sweep", async () => (await due()).overdue.some((x) => x.id === id));
  }, 120_000);

  // (4)
  test("a change in tenant b does not wake or alter tenant a's deals query, and a cannot read b", async () => {
    // Start from an empty lead column in a, whatever the tests before left there.
    const leadA = (await must(query("member-a", "crmDealsByStage", { tenantId: "a", stage: "lead" }))) as { id: string }[];
    for (const d of leadA) await must(mutate("member-a", "crmDealMove", { tenantId: "a", dealId: d.id, stage: "lost" }));
    const seenA: Json[] = [];
    const seenB: Json[] = [];
    const a = client("member-a");
    const b = client("admin-b");
    const stopA = a.subscribe("crmDealsByStage", { tenantId: "a", stage: "lead" }, (r) => seenA.push(r));
    const stopB = b.subscribe("crmDealsByStage", { tenantId: "b", stage: "lead" }, (r) => seenB.push(r));
    try {
      await waitFor("both first results", () => seenA.length >= 1 && seenB.length >= 1);
      const opened = seenA.length;
      expect(seenA.at(-1)).toEqual([]);

      const contactB = (await must(mutate("admin-b", "crmContactCreate", { tenantId: "b", name: "Bea" }))).id as string;
      const dealB = (await must(mutate("admin-b", "crmDealCreate", { tenantId: "b", title: "Only in b", contactId: contactB }))).id as string;
      await waitFor("b's own subscription to see its deal", () => (seenB.at(-1) as { id: string }[]).some((d) => d.id === dealB));
      await must(mutate("admin-b", "crmDealMove", { tenantId: "b", dealId: dealB, stage: "proposal" }));
      await waitFor("b's lead column to empty", () => (seenB.at(-1) as unknown[]).length === 0);
      await Bun.sleep(300);
      // b has had its own updates, a has had none.
      expect(seenA.length).toBe(opened);
      expect(seenA.at(-1)).toEqual([]);

      // Control: a change in a does reach a.
      const contactA = (await must(mutate("member-a", "crmContactCreate", { tenantId: "a", name: "Cy" }))).id as string;
      const dealA = (await must(mutate("member-a", "crmDealCreate", { tenantId: "a", title: "Only in a", contactId: contactA }))).id as string;
      await waitFor("a's subscription to see its deal", () => (seenA.at(-1) as { id: string }[]).some((d) => d.id === dealA));
      expect((seenA.at(-1) as { title: string }[]).map((d) => d.title)).toEqual(["Only in a"]);

      // a's member cannot read or write b, and cannot reach b's rows by id through a.
      for (const reply of [
        query("member-a", "crmDealsByStage", { tenantId: "b", stage: "proposal" }),
        query("member-a", "crmDealNotes", { tenantId: "b", dealId: dealB }),
        mutate("member-a", "crmDealMove", { tenantId: "b", dealId: dealB, stage: "won" }),
      ]) {
        const r = await reply;
        expect({ ok: r.ok, error: r.error }).toEqual({ ok: false, error: "no access to this tenant" });
      }
      const viaA = await mutate("member-a", "crmDealMove", { tenantId: "a", dealId: dealB, stage: "won" });
      expect({ ok: viaA.ok, error: viaA.error }).toEqual({ ok: false, error: "deal not found" });
      const noteViaA = await mutate("member-a", "crmNoteAdd", { tenantId: "a", dealId: dealB, text: "cross" });
      expect(noteViaA.error).toBe("deal not found");
      expect(await sql(`select data->>'stage' from documents where table_name = 'crm_deals' and id = '${dealB}'`)).toBe("proposal");
    } finally {
      stopA();
      stopB();
    }
  }, 120_000);

  // (5)
  test("a non-admin member cannot delete or reassign; an admin can, and the team's members only", async () => {
    const t = "a";
    const company = (await must(mutate("admin-a", "crmCompanyCreate", { tenantId: t, name: "Globex" }))).id as string;
    const contact = (await must(mutate("admin-a", "crmContactCreate", { tenantId: t, name: "Dee", companyId: company }))).id as string;
    const deal = (await must(mutate("admin-a", "crmDealCreate", { tenantId: t, title: "Pilot", contactId: contact }))).id as string;
    await must(mutate("admin-a", "crmNoteAdd", { tenantId: t, dealId: deal, text: "to be purged" }));
    await must(mutate("admin-a", "crmTaskCreate", { tenantId: t, title: "to be purged", dueAt: Date.now() + 365 * 86_400_000, dealId: deal }));

    const tries: [string, Record<string, unknown>][] = [
      ["crmCompanyDelete", { companyId: company }],
      ["crmContactDelete", { contactId: contact }],
      ["crmDealDelete", { dealId: deal }],
      ["crmContactReassign", { contactId: contact, ownerId: uid("member-a") }],
      ["crmDealReassign", { dealId: deal, ownerId: uid("member-a") }],
    ];
    const scoped = await fetch(`${server.httpUrl}/admin/keys`, {
      method: "POST",
      headers: { authorization: `Bearer ${ADMIN_TOKEN}`, "content-type": "application/json" },
      body: JSON.stringify({ name: "crm-test-scoped-a", tenant: "a" }),
    });
    const scopedKey = ((await scoped.json()) as { key: string }).key;
    // A plain member, a user who is not a member, a key scoped to the tenant, and another tenant's admin.
    for (const who of ["member-a", "stranger", scopedKey, "admin-b"]) {
      for (const [fn, args] of tries) {
        const r = await mutate(who, fn, { tenantId: t, ...args });
        expect({ who: who === scopedKey ? "scoped key" : who, fn, ok: r.ok }).toEqual({ who: who === scopedKey ? "scoped key" : who, fn, ok: false });
        expect(r.error).toMatch(/no access/);
      }
    }
    const count = async (table: string) => Number(await sql(`select count(*) from documents where tenant_id = 'a' and table_name = '${table}' and id in ('${company}', '${contact}', '${deal}')`));
    expect((await count("crm_companies")) + (await count("crm_contacts")) + (await count("crm_deals"))).toBe(3);
    expect(await sql(`select data->>'ownerId' from documents where table_name = 'crm_deals' and id = '${deal}'`)).toBe(uid("admin-a"));

    // The admin: reassigns to a member of the team only.
    await must(mutate("admin-a", "crmDealReassign", { tenantId: t, dealId: deal, ownerId: uid("member-a") }));
    expect(await sql(`select data->>'ownerId' from documents where table_name = 'crm_deals' and id = '${deal}'`)).toBe(uid("member-a"));
    const outsider = await mutate("admin-a", "crmDealReassign", { tenantId: t, dealId: deal, ownerId: uid("admin-b") });
    expect(outsider.error).toContain("not a member of this team");
    await must(mutate("admin-a", "crmContactReassign", { tenantId: t, contactId: contact, ownerId: uid("member-a") }));

    // Deleting goes from the leaves up: a company with contacts and a contact with deals are refused.
    expect((await mutate("admin-a", "crmCompanyDelete", { tenantId: t, companyId: company })).error).toContain("still has contacts");
    expect((await mutate("admin-a", "crmContactDelete", { tenantId: t, contactId: contact })).error).toContain("still has deals");
    await must(mutate("admin-a", "crmDealDelete", { tenantId: t, dealId: deal }));
    // crmPurge, a job, deletes what hung from the deal.
    const hanging = () => sql(`select count(*) from documents where tenant_id = 'a' and table_name in ('crm_notes', 'crm_tasks') and data->>'dealId' = '${deal}'`);
    await waitFor("the purge", async () => (await hanging()) === "0");
    await must(mutate("admin-a", "crmContactDelete", { tenantId: t, contactId: contact }));
    await must(mutate("admin-a", "crmCompanyDelete", { tenantId: t, companyId: company }));
    expect((await query("admin-a", "crmContactGet", { tenantId: t, contactId: contact })).value).toBeNull();
    expect(await sql(`select count(*) from jobs where name = 'crmPurge' and status = 'failed'`)).toBe("0");
  }, 120_000);
});
