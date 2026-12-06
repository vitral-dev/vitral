// templates/scenes-repo/web, the front end of a scenes repo, tested here because the template is copied
// to other repositories and has no test setup of its own:
//   - the file checks (no engine, no network): the client library under web/vendor/vitral-client/ is
//     byte for byte the engine's client/vitral.ts, client/react.tsx and client/LICENSE; no credential
//     name or shape is in browser code; the scripts the texts name exist; the functions the screen
//     calls exist in scenes/hello.ts with those arguments;
//   - the build checks: `tsc --noEmit` and `vite build` on web/, and a production bundle that does
//     not hold the development token. They need web/node_modules, which
//     `(cd templates/scenes-repo/web && bun install --frozen-lockfile)` installs, so they are skipped
//     without it; the workflow template-web.yml installs it and sets VITRAL_TEMPLATE_WEB=1, which
//     turns the skip into a failure;
//   - the engine part starts `target/debug/vitral` with the template's scenes and the auth config
//     that scripts/dev-identity.ts writes, and drives the vendored client the way the screen does:
//     a live query, a mutation, tenant isolation, the allowed origin. Without the engine binary or
//     VITRAL_TEST_PG it is skipped; template-checks.yml builds the binary and runs this file with
//     VITRAL_TEMPLATE_IT=1, which turns the skip into a failure.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { execFile } from "node:child_process";
import { cpSync, existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

import { startServer, type TestServer } from "../../client/auth/test/server.ts";
import { vitralDebugBin } from "../../client/test/spawn-engine.ts";
import { authConfig, generateKeyPair, signGuestToken, AUDIENCE, ISSUER } from "../../scripts/dev-identity.ts";
// The copy the app imports: this is the code that runs in the browser.
import { VitralClient, type Json } from "../../templates/scenes-repo/web/vendor/vitral-client/vitral.ts";

const repo = fileURLToPath(new URL("../..", import.meta.url));
const template = join(repo, "templates/scenes-repo");
const web = join(template, "web");
const vendor = join(web, "vendor/vitral-client");
const read = (path: string) => readFileSync(join(web, path), "utf8");

/** Runs a command and returns its exit code and output, whatever the code. */
function run(cmd: string, args: string[], cwd: string, env: Record<string, string> = {}): Promise<{ code: number; out: string; err: string }> {
  return new Promise((resolveDone) => {
    execFile(cmd, args, { cwd, env: { ...process.env, ...env }, timeout: 180_000, maxBuffer: 16 * 1024 * 1024 }, (error, stdout, stderr) => {
      const code = error === null ? 0 : typeof error.code === "number" ? error.code : 1;
      resolveDone({ code, out: String(stdout), err: String(stderr) });
    });
  });
}

function filesUnder(dir: string): string[] {
  const out: string[] = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === "node_modules" || entry.name === "dist") continue;
    const path = join(dir, entry.name);
    if (entry.isDirectory()) out.push(...filesUnder(path));
    else out.push(path);
  }
  return out;
}

/** The code a browser downloads or builds from, without the vendored library and the installed packages. */
const browserFiles = () => filesUnder(web).filter((f) => !f.startsWith(vendor) && !/\/(README\.md|bun\.lock|package\.json)$/.test(f));

// ---- the files (no engine) --------------------------------------------------------------------

describe("templates/scenes-repo/web files", () => {
  test("the front end has its project files", () => {
    for (const f of ["package.json", "bun.lock", "tsconfig.json", "vite.config.ts", "index.html", ".env.example", "README.md", "src/main.tsx", "src/App.tsx", "src/api.ts", "src/client.ts", "src/vite-env.d.ts"]) {
      expect({ f, exists: existsSync(join(web, f)) }).toEqual({ f, exists: true });
    }
  });

  test("the vendored client is byte for byte the engine's client/", () => {
    for (const [copy, original] of [
      ["vitral.ts", "client/vitral.ts"],
      ["react.tsx", "client/react.tsx"],
      ["LICENSE", "client/LICENSE"],
    ] as const) {
      expect({ copy, same: readFileSync(join(vendor, copy)).equals(readFileSync(join(repo, original))) }).toEqual({ copy, same: true });
    }
    // Nothing else: a file added here would be a second source of truth.
    expect(readdirSync(vendor).sort()).toEqual(["LICENSE", "SOURCE", "VERSION", "react.tsx", "vitral.ts"]);
  });

  test("VERSION is the engine version and SOURCE says where the copy comes from", () => {
    const cargo = /^version = "([^"]+)"/m.exec(readFileSync(join(repo, "Cargo.toml"), "utf8"))![1]!;
    expect(readFileSync(join(vendor, "VERSION"), "utf8").trim()).toBe(cargo);
    const source = readFileSync(join(vendor, "SOURCE"), "utf8");
    for (const needle of ["https://github.com/vitral-dev/vitral", "client/vitral.ts", "client/react.tsx", "client/LICENSE", `Engine version: ${cargo}`, "not on npm"]) {
      expect({ needle, present: source.includes(needle) }).toEqual({ needle, present: true });
    }
    expect(source).toMatch(/commit [0-9a-f]{12}\./);
  });

  test("the vendored files import only each other", () => {
    for (const file of ["vitral.ts", "react.tsx"]) {
      const imports = [...readFileSync(join(vendor, file), "utf8").matchAll(/^import[^;]*?from "([^"]+)";/gms)].map((m) => m[1]!);
      for (const target of imports.filter((t) => t.startsWith("."))) {
        expect({ file, target, ok: ["./vitral", "./react"].includes(target) }).toEqual({ file, target, ok: true });
      }
      for (const target of imports.filter((t) => !t.startsWith("."))) expect({ file, target, ok: target === "react" }).toEqual({ file, target, ok: true });
    }
  });

  test("the app imports the package names, and tsconfig.json and vite.config.ts map them to the copy", () => {
    const tsconfig = read("tsconfig.json");
    for (const [name, target] of [
      ["@vitral-dev/client", "./vendor/vitral-client/vitral.ts"],
      ["@vitral-dev/client/react", "./vendor/vitral-client/react.tsx"],
    ] as const) {
      expect({ name, mapped: tsconfig.includes(`"${name}": ["${target}"]`) }).toEqual({ name, mapped: true });
    }
    const vite = read("vite.config.ts");
    expect(vite).toContain('vendored("vitral.ts")');
    expect(vite).toContain('vendored("react.tsx")');
    expect(vite).toContain("./vendor/vitral-client/");
    for (const file of filesUnder(join(web, "src")).filter((f) => /\.tsx?$/.test(f))) {
      const imports = [...readFileSync(file, "utf8").matchAll(/^import[^;]*?from "([^"]+)";/gms)].map((m) => m[1]!);
      for (const target of imports) {
        const ok = target.startsWith("./") || ["react", "react-dom/client", "@vitral-dev/client", "@vitral-dev/client/react"].includes(target);
        expect({ file: file.slice(web.length + 1), target, ok }).toEqual({ file: file.slice(web.length + 1), target, ok: true });
      }
    }
  });

  test("package.json has the scripts the texts name, exact versions, and no package that is not on npm", () => {
    const pkg = JSON.parse(read("package.json")) as { private?: boolean; scripts: Record<string, string>; dependencies: Record<string, string>; devDependencies: Record<string, string> };
    expect(pkg.private).toBe(true);
    expect(Object.keys(pkg.scripts).sort()).toEqual(["build", "dev", "typecheck"]);
    expect(pkg.scripts.dev).toBe("vite");
    const all = { ...pkg.dependencies, ...pkg.devDependencies };
    for (const [name, version] of Object.entries(all)) {
      expect({ name, exact: /^\d+\.\d+\.\d+$/.test(version) }).toEqual({ name, exact: true });
    }
    // Only @vitral-dev/cli is on npm today: a dependency on another @vitral-dev package would not install.
    expect(Object.keys(all).filter((n) => n.startsWith("@vitral-dev/"))).toEqual([]);
    // The lockfile is committed and names no registry of its own.
    expect(read("bun.lock")).not.toMatch(/https?:\/\//);
    // Every `bun run X` / `npm run X` in the texts is a script.
    for (const file of ["AGENTS.md", "README.md", ".agents/skills/vitral-db/SKILL.md", "web/README.md"]) {
      const text = readFileSync(join(template, file), "utf8");
      const scripts = [...text.matchAll(/\b(?:bun|npm) run ([a-z][\w-]*)/g)].map((m) => m[1]!);
      if (file !== "README.md") expect({ file, named: scripts.length > 0 }).toEqual({ file, named: true });
      for (const script of scripts) expect({ file, script, known: script in pkg.scripts }).toEqual({ file, script, known: true });
    }
  });

  test("the functions the screen calls are in scenes/hello.ts with the same arguments", () => {
    const hello = readFileSync(join(template, "scenes/hello.ts"), "utf8");
    const api = read("src/api.ts");
    const app = read("src/App.tsx");
    for (const [kind, name, args] of [
      ["query", "listNotes", ["tenantId"]],
      ["mutation", "addNote", ["tenantId", "text"]],
    ] as const) {
      const start = hello.indexOf(`${kind}("${name}"`);
      expect({ name, found: start >= 0 }).toEqual({ name, found: true });
      const block = hello.slice(start, hello.indexOf("\n});", start));
      const declared = [...(/args: \{([^}]*)\}/.exec(block)?.[1] ?? "").matchAll(/(\w+):/g)].map((m) => m[1]!);
      expect(declared).toEqual([...args]);
      expect(api).toContain(`${name}: FunctionRef<"${kind}", { ${args.map((a) => `${a}: string`).join("; ")} }`);
      expect(app).toContain(`api.${name}`);
    }
    // The row the screen shows is the row hello.ts inserts.
    expect(hello).toContain("{ id, tenantId: args.tenantId, text: args.text, at: ctx.now() }");
    expect(api).toMatch(/interface Note \{\s*id: string;\s*tenantId: string;\s*text: string;\s*at: number;\s*\}/);
  });

  test("no server key or admin token is in browser code, and nothing that is not a VITE_ variable is read", () => {
    // Comments may name what must not be here (the .env.example and client.ts do); code and values may not.
    const code = (file: string) =>
      readFileSync(file, "utf8")
        .replace(/\/\*[\s\S]*?\*\//g, "")
        .split("\n")
        .filter((l) => !/^\s*(\/\/|#)/.test(l))
        .join("\n");
    const FORBIDDEN = [/\bvtk_/, /\bvak_/, /VITRAL_ADMIN_TOKEN/, /VITRAL_KEY\b/, /VITRAL_MASTER_KEY/, /VITRAL_METRICS_TOKEN/, /VITE_VITRAL_(ADMIN|KEY|MASTER|SECRET|METRICS)/, /\beyJ[\w-]{8,}\.[\w-]{8,}\./, /process\.env/];
    for (const file of browserFiles()) {
      const text = code(file);
      for (const re of FORBIDDEN) expect({ file: file.slice(web.length + 1), re: String(re), hit: re.test(text) }).toEqual({ file: file.slice(web.length + 1), re: String(re), hit: false });
    }
    // The vendored library does not read credentials from the environment either.
    for (const file of ["vitral.ts", "react.tsx"]) expect(readFileSync(join(vendor, file), "utf8")).not.toMatch(/process\.env|VITRAL_ADMIN_TOKEN|VITRAL_KEY\b/);
  });

  test(".env.example lists exactly the variables the code reads, all VITE_, with no value that is a secret", () => {
    const lines = read(".env.example").split("\n").filter((l) => /^[A-Z_]+=/.test(l));
    const values = Object.fromEntries(lines.map((l) => [l.slice(0, l.indexOf("=")), l.slice(l.indexOf("=") + 1)]));
    const names = Object.keys(values).sort();
    expect(names).toEqual(["VITE_VITRAL_DEV_TOKEN", "VITE_VITRAL_TENANT_ID", "VITE_VITRAL_URL"]);
    // The token is empty: a guest token is minted per developer and lives in the ignored .env.local.
    expect(values.VITE_VITRAL_DEV_TOKEN).toBe("");
    expect(values.VITE_VITRAL_URL).toMatch(/^ws:\/\/(127\.0\.0\.1|localhost)(:\d+)?$/);
    const read_ = new Set(filesUnder(join(web, "src")).flatMap((f) => [...readFileSync(f, "utf8").matchAll(/import\.meta\.env\.(VITE_\w+)/g)].map((m) => m[1]!)));
    expect([...read_].sort()).toEqual(names);
    const declared = [...read("src/vite-env.d.ts").matchAll(/readonly (VITE_\w+)\?:/g)].map((m) => m[1]!).sort();
    expect(declared).toEqual(names);
    // `.env.local` is ignored and `.env.example` is not.
    const ignore = readFileSync(join(template, ".gitignore"), "utf8").split("\n").map((l) => l.trim());
    for (const l of [".env.*", "!.env.example", "dist/", "node_modules/"]) expect(ignore).toContain(l);
    expect(ignore.indexOf("!.env.example")).toBeGreaterThan(ignore.indexOf(".env.*"));
  });

  test("the development token is read only in development mode", () => {
    const client = read("src/client.ts");
    const guard = client.indexOf('if (import.meta.env.MODE === "development") {');
    expect(guard).toBeGreaterThan(0);
    const uses = [...client.matchAll(/import\.meta\.env\.VITE_VITRAL_DEV_TOKEN/g)].map((m) => m.index!);
    expect(uses.length).toBe(1);
    expect(uses[0]).toBeGreaterThan(guard);
    for (const file of ["src/App.tsx", "src/main.tsx", "src/api.ts"]) expect(read(file)).not.toContain("import.meta.env.VITE_VITRAL_DEV_TOKEN");
  });

  test("the dev server uses the origin the development identity script allows, and the engine refuses a server key from a browser", () => {
    expect(read("vite.config.ts")).toMatch(/port: 5173, strictPort: true/);
    expect(readFileSync(join(repo, "scripts/dev-identity.ts"), "utf8")).toContain('const DEFAULT_ORIGINS = ["http://localhost:5173", "http://127.0.0.1:5173"]');
    expect(readFileSync(join(repo, "src/server.rs"), "utf8")).toContain("a server key cannot be used from a browser");
  });

  test("AGENTS.md, the skill and the front end README carry the rule about keys in browser code", () => {
    for (const file of ["AGENTS.md", ".agents/skills/vitral-db/SKILL.md", "web/README.md"]) {
      const text = readFileSync(join(template, file), "utf8").replace(/\s+/g, " ");
      expect({ file, rule: /never put a server key/i.test(text) && text.includes("VITRAL_ADMIN_TOKEN") }).toEqual({ file, rule: true });
    }
    for (const file of ["AGENTS.md", ".agents/skills/vitral-db/SKILL.md", "README.md"]) {
      expect({ file, names: readFileSync(join(template, file), "utf8").includes("web/") }).toEqual({ file, names: true });
    }
  });
});

// ---- tsc and vite build -----------------------------------------------------------------------

const INSTALLED = existsSync(join(web, "node_modules/.bin/tsc")) && existsSync(join(web, "node_modules/.bin/vite"));
const WEB_REQUIRED = process.env.VITRAL_TEMPLATE_WEB === "1";

test.skipIf(!(WEB_REQUIRED && !INSTALLED))("VITRAL_TEMPLATE_WEB=1 needs web/node_modules", () => {
  throw new Error("VITRAL_TEMPLATE_WEB=1 but web/node_modules is not installed: run `bun install --frozen-lockfile` in templates/scenes-repo/web");
});

describe.skipIf(!INSTALLED)("templates/scenes-repo/web builds", () => {
  const bin = (name: string) => join(web, "node_modules/.bin", name);
  let out: string;
  beforeAll(() => {
    out = mkdtempSync(join(tmpdir(), "vitral-web-build-"));
  });
  afterAll(() => {
    rmSync(out, { recursive: true, force: true });
  });

  test("tsc --noEmit passes, vendored sources included", async () => {
    const r = await run(bin("tsc"), ["--noEmit", "-p", "tsconfig.json"], web);
    expect({ code: r.code, out: r.out, err: r.err }).toEqual({ code: 0, out: "", err: "" });
  }, 180_000);

  test("vite build passes, and the production bundle holds the app but not the development token", async () => {
    // Sentinels: the tenant variable is inlined (the build read the environment), the token is not.
    const token = "sentinel-dev-token-for-the-bundle-check";
    const r = await run(bin("vite"), ["build", "--outDir", join(out, "dist"), "--emptyOutDir"], web, {
      VITE_VITRAL_TENANT_ID: "sentinel-tenant",
      VITE_VITRAL_DEV_TOKEN: token,
    });
    expect({ code: r.code, err: r.err }).toEqual({ code: 0, err: "" });
    const files = filesUnder(join(out, "dist"));
    expect(files.some((f) => f.endsWith("index.html"))).toBe(true);
    const js = files.filter((f) => f.endsWith(".js")).map((f) => readFileSync(f, "utf8")).join("\n");
    expect(js.length).toBeGreaterThan(1000);
    expect(js).toContain("sentinel-tenant");
    expect(js).toContain("listNotes");
    expect(js).toContain("addNote");
    expect(files.map((f) => readFileSync(f, "utf8")).join("\n")).not.toContain(token);
    for (const re of [/\bvtk_/, /VITRAL_ADMIN_TOKEN/, /VITRAL_KEY\b/]) expect({ re: String(re), hit: re.test(js) }).toEqual({ re: String(re), hit: false });
  }, 180_000);
});

// ---- against a real engine --------------------------------------------------------------------

const SKIP = vitralDebugBin() === null || process.env.VITRAL_TEST_PG === undefined;
const REQUIRED = process.env.VITRAL_TEMPLATE_IT === "1";

test.skipIf(!(REQUIRED && SKIP))("VITRAL_TEMPLATE_IT=1 needs the engine binary and VITRAL_TEST_PG", () => {
  throw new Error(
    `VITRAL_TEMPLATE_IT=1 but ${vitralDebugBin() === null ? "target/debug/vitral was not built" : "VITRAL_TEST_PG is not set"}: refusing to skip the template engine tests`,
  );
});

// A dummy token for this test's own engine. Not a secret.
const ADMIN_TOKEN = "admin-token-for-template-web-0123456789";
const ORIGIN = "http://localhost:5173";
/** The `tokenIdentifier` the engine builds for a development guest token. */
const uid = (sub: string) => `${ISSUER}|${sub}`;

interface Note {
  id: string;
  tenantId: string;
  text: string;
  at: number;
}

describe.skipIf(SKIP)("templates/scenes-repo/web against a real engine", () => {
  let root: string;
  let server: TestServer;
  let projectKey: string;
  let identity: Awaited<ReturnType<typeof newIdentity>>;
  const clients: VitralClient[] = [];

  async function newIdentity() {
    const { privateJwk } = await generateKeyPair();
    return { issuer: ISSUER, audience: AUDIENCE, privateJwk };
  }

  /** A client as src/client.ts makes it: a guest token and `setAuth`. */
  async function appClient(sub: string): Promise<VitralClient> {
    const { token } = await signGuestToken(identity, { sub });
    const client = new VitralClient(server.wsUrl);
    client.setAuth(() => token);
    clients.push(client);
    return client;
  }

  const waitFor = async (what: string, check: () => boolean, ms = 15_000) => {
    const end = Date.now() + ms;
    while (Date.now() < end) {
      if (check()) return;
      await Bun.sleep(50);
    }
    throw new Error(`timed out waiting for ${what}`);
  };

  /** Subscribes like `useQuery` does and keeps what the engine pushes. */
  function watch(client: VitralClient, tenantId: string) {
    const seen: Note[][] = [];
    const errors: string[] = [];
    const stop = client.subscribe("listNotes", { tenantId }, (r) => seen.push(r as unknown as Note[]), (m) => errors.push(m));
    return { seen, errors, stop };
  }

  const post = async (route: string, token: string, path: string, args: Record<string, Json>) => {
    const res = await fetch(`${server.httpUrl}${route}`, {
      method: "POST",
      headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
      body: JSON.stringify({ path, args, format: "json" }),
    });
    return { status: res.status, body: (await res.json()) as { status?: string; value?: unknown; errorMessage?: string } };
  };

  /** One WebSocket from a browser origin, as the page opens it (Bun lets a client set the header). */
  function browserSocket(origin: string, send: unknown[]): Promise<{ opened: boolean; replies: any[] }> {
    return new Promise((resolveDone) => {
      const WS = WebSocket as unknown as new (url: string, opts: { headers: Record<string, string> }) => WebSocket;
      const ws = new WS(server.wsUrl, { headers: { Origin: origin } });
      const replies: any[] = [];
      let opened = false;
      const finish = () => {
        try {
          ws.close();
        } catch {
          // already closed
        }
        resolveDone({ opened, replies });
      };
      const timer = setTimeout(finish, 3000);
      ws.onopen = () => {
        opened = true;
        for (const message of send) ws.send(JSON.stringify(message));
      };
      ws.onmessage = (event) => {
        replies.push(JSON.parse(String(event.data)));
        if (replies.length >= send.length) {
          clearTimeout(timer);
          finish();
        }
      };
      ws.onerror = () => {
        clearTimeout(timer);
        finish();
      };
      ws.onclose = () => {
        clearTimeout(timer);
        finish();
      };
    });
  }

  beforeAll(async () => {
    root = mkdtempSync(join(tmpdir(), "vitral-template-web-"));
    // What the developer's engine has: the scenes of the template, and the auth.config.json that
    // `bun scripts/dev-identity.ts init` writes (its own code builds it here).
    const scenes = join(root, "scenes");
    cpSync(join(template, "scenes"), scenes, { recursive: true });
    identity = await newIdentity();
    writeFileSync(join(scenes, "auth.config.json"), JSON.stringify(authConfig(identity, [ORIGIN, "http://127.0.0.1:5173"])));
    server = await startServer({ dbPrefix: "vitral_web_", env: { SCENES_DIR: scenes, VITRAL_ADMIN_TOKEN: ADMIN_TOKEN } });

    const issued = await fetch(`${server.httpUrl}/admin/keys`, {
      method: "POST",
      headers: { authorization: `Bearer ${ADMIN_TOKEN}`, "content-type": "application/json" },
      body: JSON.stringify({ name: "web-test-project" }),
    });
    expect(issued.status).toBe(201);
    projectKey = ((await issued.json()) as { key: string }).key;
    // The first admin of a tenant comes from a project key (README: `run memberAdd`).
    for (const [tenantId, sub] of [["acme", "dev-user"], ["other", "other-user"]] as const) {
      const r = await post("/api/mutation", projectKey, "memberAdd", { tenantId, userId: uid(sub), role: "admin" });
      expect({ status: r.status, body: r.body.status, error: r.body.errorMessage }).toEqual({ status: 200, body: "success", error: undefined });
    }
  }, 240_000);

  afterAll(async () => {
    for (const c of clients) c.clearAuth();
    await server?.stop();
    if (root) rmSync(root, { recursive: true, force: true });
  }, 60_000);

  test("a live query lists the notes, and a note added through the mutation arrives in it", async () => {
    const client = await appClient("dev-user");
    const list = watch(client, "acme");
    await waitFor("the first result", () => list.seen.length > 0);
    expect(list.errors).toEqual([]);
    expect(list.seen.at(-1)).toEqual([]);

    const added = (await client.mutation("addNote", { tenantId: "acme", text: "first note" })) as { id: string };
    expect(typeof added.id).toBe("string");
    await waitFor("the note in the live result", () => (list.seen.at(-1)?.length ?? 0) === 1);
    const [row] = list.seen.at(-1)!;
    // The row of src/api.ts's `Note`.
    expect(Object.keys(row!).sort()).toEqual(["at", "id", "tenantId", "text"]);
    expect(row).toMatchObject({ id: added.id, tenantId: "acme", text: "first note" });
    expect(typeof row!.at).toBe("number");

    // Another client of the same tenant sees it too, and its own write reaches the first.
    const other = await appClient("dev-user");
    const second = watch(other, "acme");
    await waitFor("the second client's result", () => second.seen.length > 0);
    expect(second.seen.at(-1)!.map((n) => n.text)).toEqual(["first note"]);
    await other.mutation("addNote", { tenantId: "acme", text: "second note" });
    await waitFor("both notes in the first client", () => (list.seen.at(-1)?.length ?? 0) === 2);
    expect(list.seen.at(-1)!.map((n) => n.text).sort()).toEqual(["first note", "second note"]);
    list.stop();
    second.stop();
  }, 60_000);

  test("a write in another tenant does not wake the query, and a user who is not a member is refused", async () => {
    const client = await appClient("dev-user");
    const list = watch(client, "acme");
    await waitFor("the first result", () => list.seen.length > 0);
    const before = list.seen.length;

    const neighbor = await appClient("other-user");
    await neighbor.mutation("addNote", { tenantId: "other", text: "not for acme" });
    await Bun.sleep(1000);
    expect(list.seen.length).toBe(before);
    expect(JSON.stringify(list.seen.at(-1))).not.toContain("not for acme");

    // The error boundary of src/App.tsx is for this: `useQuery` throws what the engine answers.
    const spy = watch(neighbor, "acme");
    await waitFor("the refusal", () => spy.errors.length > 0);
    expect(spy.errors[0]).toContain("no access to this tenant");
    expect(spy.seen).toEqual([]);
    list.stop();
    spy.stop();
  }, 60_000);

  test("the engine accepts the guest token from the allowed origin, refuses another origin, and refuses a server key from a browser", async () => {
    const { token } = await signGuestToken(identity, { sub: "dev-user" });
    const good = await browserSocket(ORIGIN, [{ type: "authenticate", id: "a1", token }]);
    expect(good.opened).toBe(true);
    expect(good.replies[0]).toMatchObject({ type: "authenticated", id: "a1" });

    const bad = await browserSocket("http://localhost:5199", [{ type: "authenticate", id: "a1", token }]);
    expect(bad.opened).toBe(false);

    const key = await browserSocket(ORIGIN, [{ type: "authenticate", id: "a2", token: projectKey }]);
    expect(key.replies[0]).toMatchObject({ type: "error", id: "a2", message: expect.stringContaining("a server key cannot be used from a browser") });
  }, 60_000);
});
