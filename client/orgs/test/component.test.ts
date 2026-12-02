// The "./component" entry of @vitral-dev/orgs without an engine: the generated server entry is
// scenes/orgs/orgs.ts byte for byte, the manifest matches the package and the scene (its hook
// declares exactly what the scene schedules), the factory builds a descriptor the CLI accepts, and
// the invitation job takes the bound name once bundled with options, the fixed one without. The
// engine-backed test is component.integration.test.ts.
import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

import { bundleEntry } from "../../../cli/src/bundle.ts";
import { defineComponent, defineProject } from "../../../cli/src/define.ts";
import { resolveComponent } from "../../../cli/src/project.ts";
import { buildServerEntry, SERVER_ENTRY, SOURCE } from "../build-component.ts";
import { ORGS_SEND_INVITATION } from "../core.ts";

const PACKAGE_DIR = fileURLToPath(new URL("..", import.meta.url));
const pkg = JSON.parse(readFileSync(`${PACKAGE_DIR}package.json`, "utf8")) as Record<string, unknown>;
const manifest = JSON.parse(readFileSync(`${PACKAGE_DIR}vitral.component.json`, "utf8")) as Record<string, unknown>;
const HOOK = "mail:sendInvitation";
/** What the scene sends to the invitation hook, with the manifest's types. */
const HOOK_ARGS = {
  tenantId: "string",
  invitationId: "string",
  token: "string",
  email: "string",
  orgName: "string",
  inviterName: "string",
  role: "string",
  expiresAt: "number",
  resend: "boolean",
};

/** The same descriptor component.js builds, with `@vitral-dev/cli/config` taken from the sources. */
const orgs = defineComponent<{ hooks: { sendInvitation: string } }>({
  manifest: new URL("../vitral.component.json", import.meta.url),
  entry: new URL("../server.ts", import.meta.url),
  optionKeys: ["hooks"],
});

interface Scheduled {
  name: string;
  args: Record<string, unknown>;
}

/**
 * Evaluates a scene script (the raw file, or a bundle) with stub globals, then runs `orgs:invite`
 * as a project-wide key against a fake ctx. Returns what it scheduled. The script sees no
 * `__VITRAL_OPTIONS__` unless the bundle defines it.
 */
async function inviteWith(js: string): Promise<Scheduled[]> {
  const handlers = new Map<string, (ctx: unknown, args: unknown) => Promise<unknown>>();
  const register = (name: string, spec: { handler: (ctx: unknown, args: unknown) => Promise<unknown> }) => {
    handlers.set(name, spec.handler);
  };
  const validator = (): unknown => ({});
  const v = new Proxy({}, { get: () => validator });
  new Function("defineTable", "index", "query", "mutation", "v", js)(() => {}, () => {}, register, register, v);

  let ids = 0;
  const scheduled: Scheduled[] = [];
  const chain: Record<string, unknown> = {};
  for (const step of ["withIndex", "filter", "take", "order"]) chain[step] = () => chain;
  chain.first = async () => null;
  chain.list = async () => [];
  const ctx = {
    auth: { serverKey: () => ({ tenantId: null }), requireMember: async () => ({}), getUserIdentity: async () => null },
    db: {
      get: async () => ({ id: "org_1", name: "Acme" }),
      query: () => chain,
      insert: async () => {},
      patch: async () => {},
    },
    newId: () => `01ARZ3NDEKTSV4RRFFQ69G${String(++ids).padStart(4, "0")}`,
    now: () => 1_000,
    crypto: { hmacSha256: () => "hash" },
    scheduler: {
      runAt: async (_at: number, name: string, args: Record<string, unknown>) => {
        scheduled.push({ name, args });
      },
    },
  };
  const invite = handlers.get("orgs:invite");
  if (invite === undefined) throw new Error("orgs:invite is not registered");
  await invite(ctx, { tenantId: "org_1", email: "Ana@Example.test", role: "member" });
  return scheduled;
}

describe("generated server entry", () => {
  test("is byte-identical to scenes/orgs/orgs.ts", () => {
    buildServerEntry();
    expect(SERVER_ENTRY).toBe(`${PACKAGE_DIR}server.ts`);
    const source = readFileSync(SOURCE);
    const entry = readFileSync(SERVER_ENTRY);
    expect(entry.length).toBe(source.length);
    expect(entry.equals(source)).toBe(true);
  });

  test("component.js points at it and at the manifest", () => {
    const js = readFileSync(`${PACKAGE_DIR}component.js`, "utf8");
    expect(js).toContain('new URL("./server.ts", import.meta.url)');
    expect(js).toContain('new URL("./vitral.component.json", import.meta.url)');
    expect(js).toContain('optionKeys: ["hooks"]');
  });
});

describe("manifest", () => {
  test("names the package and its version", () => {
    expect(manifest.name).toBe("orgs");
    expect(manifest.package).toBe(pkg.name);
    expect(manifest.version).toBe(pkg.version);
    expect(manifest.mode).toBe("library");
    expect(manifest.schemaVersion).toBe(1);
    expect(manifest.engine).toEqual({ requires: ["components-v1"] });
    expect(manifest.conflicts).toEqual(["members"]);
  });

  test("tables and legacyNames cover exactly what the scene declares", () => {
    const scene = readFileSync(SOURCE, "utf8");
    const registered = [...scene.matchAll(/^(?:query|mutation|action|internalQuery|internalMutation|internalAction)\("([^"]+)"/gm)].map(
      (m) => m[1],
    );
    expect(registered.length).toBe(20);
    // Every function is in the namespace: no legacy names.
    expect(registered.filter((name) => !name.startsWith("orgs:"))).toEqual([]);
    expect(manifest.legacyNames).toEqual([]);
    // Its own tables are `orgs` and `orgs_*`; `members` is outside the prefix, so it is shared.
    const tables = [...scene.matchAll(/^defineTable\(\s*"([^"]+)"/gm)].map((m) => m[1]);
    expect(tables).toEqual(["orgs", "members", "orgs_invitations", "orgs_audit"]);
    expect(manifest.tables).toEqual({ members: "shared" });
    const indexed = new Set([...scene.matchAll(/^index\("([^"]+)"/gm)].map((m) => m[1]));
    expect([...indexed].sort()).toEqual([...tables].sort());
    expect(scene).not.toMatch(/^\s*(httpAction|cronJobs|migration|searchIndex|vectorIndex)\(/m);
  });

  test("declares the sendInvitation hook with what the scene schedules", () => {
    expect(manifest.hooks).toEqual([{ name: "sendInvitation", kind: "internalAction", optional: false, args: HOOK_ARGS }]);
    // The object literal orgsInviteJob passes: the same fields, in the same order.
    const scene = readFileSync(SOURCE, "utf8");
    const job = scene.slice(scene.indexOf("function orgsInviteJob("), scene.indexOf("{ idempotencyKey:", scene.indexOf("function orgsInviteJob(")));
    const sent = [...job.matchAll(/^\s+([A-Za-z]+)(?::|,)/gm)].map((m) => m[1]);
    expect(sent).toEqual(Object.keys(HOOK_ARGS));
  });

  test("the CLI reads it", () => {
    const resolved = resolveComponent(orgs({ hooks: { sendInvitation: HOOK } }));
    expect(resolved.name).toBe("orgs");
    expect(resolved.package).toBe("@vitral-dev/orgs");
    expect(resolved.options).toEqual({ hooks: { sendInvitation: HOOK } });
  });
});

describe("package", () => {
  test("ships the client, the descriptor, its types, the manifest, the generated entry and the license", () => {
    expect(pkg.private).toBe(true);
    expect(pkg.version).toBe("0.0.0");
    expect(pkg.license).toBe("MIT");
    expect(pkg.files).toEqual(["dist", "component.js", "component.d.ts", "vitral.component.json", "server.ts", "LICENSE", "README.md"]);
    expect(pkg.exports).toEqual({
      ".": { types: "./dist/index.d.ts", default: "./dist/index.js" },
      "./component": { types: "./component.d.ts", default: "./component.js" },
      "./package.json": "./package.json",
    });
    // The client helpers do not need the CLI: it is an optional peer.
    expect(pkg.peerDependenciesMeta).toEqual({ "@vitral-dev/cli": { optional: true } });
  });

  test("the factory takes hooks and nothing else", () => {
    expect(orgs({ hooks: { sendInvitation: HOOK } }).options).toEqual({ hooks: { sendInvitation: HOOK } });
    expect(() => orgs({ hooks: { sendInvitation: HOOK }, mail: "x" } as never)).toThrow('unknown component option "mail" (accepted: hooks');
    expect(defineProject({ components: [orgs({ hooks: { sendInvitation: HOOK } })] }).components).toHaveLength(1);
  });

  test("the server entry bundles as the component's own unit", async () => {
    buildServerEntry();
    const options = JSON.stringify({ hooks: { sendInvitation: HOOK } });
    const bundle = await bundleEntry(SERVER_ENTRY, PACKAGE_DIR, 'component "orgs": ', options);
    expect(bundle.js).toContain('"orgs:invite"');
    expect(bundle.js).not.toMatch(/^\s*(import|export)\b/m);
  });
});

describe("the invitation job's name", () => {
  test("installed with options, it is the app function bound to the hook", async () => {
    buildServerEntry();
    const options = JSON.stringify({ hooks: { sendInvitation: HOOK } });
    const bundle = await bundleEntry(SERVER_ENTRY, PACKAGE_DIR, 'component "orgs": ', options);
    const scheduled = await inviteWith(bundle.js);
    expect(scheduled.map((job) => job.name)).toEqual([HOOK]);
    // Every field the manifest declares, of its type, and nothing else.
    const args = scheduled[0]!.args;
    expect(Object.keys(args).sort()).toEqual(Object.keys(HOOK_ARGS).sort());
    for (const [field, type] of Object.entries(HOOK_ARGS)) expect(typeof args[field]).toBe(type);
    expect(args).toMatchObject({ tenantId: "org_1", email: "ana@example.test", orgName: "Acme", inviterName: "", role: "member", resend: false });
  });

  test("bundled without a binding, or copied into SCENES_DIR, it is orgs:sendInvitation", async () => {
    buildServerEntry();
    const bare = await bundleEntry(SERVER_ENTRY, PACKAGE_DIR, 'component "orgs": ', "{}");
    expect((await inviteWith(bare.js)).map((job) => job.name)).toEqual([ORGS_SEND_INVITATION]);
    // The raw file, as the engine evaluates it from SCENES_DIR: `__VITRAL_OPTIONS__` is not defined.
    expect("__VITRAL_OPTIONS__" in globalThis).toBe(false);
    expect((await inviteWith(readFileSync(SOURCE, "utf8"))).map((job) => job.name)).toEqual(["orgs:sendInvitation"]);
  });
});
