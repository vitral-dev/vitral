/**
 * The self-host entry as a process: `bun src/host/main.ts` against a fake
 * engine on a real socket. The same checks as scripts/console-compose-smoke.sh,
 * without Docker.
 */

import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { join } from "node:path";
import type { Subprocess } from "bun";
import { CLOUD_UPSELL_META, DEV_SESSION_SECRET } from "../src/server";
import { ADMIN_TOKEN, SESSION_SECRET, UI_HEADERS } from "./helpers";

const root = join(import.meta.dir, "..");
const MANAGED_ONLY = [/\bbilling\b/i, /\bstripe\b/i, /app\s*sumo/i];

function freePort(): number {
  const probe = Bun.serve({ hostname: "127.0.0.1", port: 0, fetch: () => new Response() });
  const port = probe.port ?? 0;
  probe.stop(true);
  return port;
}

/** Only what the host needs: no secret from this process's environment leaks into the child. */
function hostEnv(extra: Record<string, string>): Record<string, string> {
  return { PATH: process.env.PATH ?? "/usr/bin:/bin", HOME: process.env.HOME ?? "/tmp", NO_COLOR: "1", ...extra };
}

function startHost(env: Record<string, string>): Subprocess<"ignore", "pipe", "pipe"> {
  return Bun.spawn([process.execPath, "src/host/main.ts"], { cwd: root, env: hostEnv(env), stdin: "ignore", stdout: "pipe", stderr: "pipe" });
}

async function waitFor(url: string, timeoutMs: number): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    try {
      const response = await fetch(url);
      if (response.ok) return;
    } catch {
      // Not listening yet.
    }
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${url}`);
    await Bun.sleep(50);
  }
}

describe("console host process", () => {
  let engine: ReturnType<typeof Bun.serve>;
  let host: Subprocess<"ignore", "pipe", "pipe">;
  let base: string;

  beforeAll(async () => {
    engine = Bun.serve({
      hostname: "127.0.0.1",
      port: 0,
      fetch(request) {
        const path = new URL(request.url).pathname;
        if (path === "/health") return new Response("ok");
        if (request.headers.get("authorization") !== `Bearer ${ADMIN_TOKEN}`) {
          return new Response(null, { status: 401, headers: { "www-authenticate": "Bearer" } });
        }
        return Response.json({ tables: [], skipped: [], serverTime: "2026-12-01T00:00:00Z" });
      },
    });
    const port = freePort();
    base = `http://127.0.0.1:${port}`;
    host = startHost({
      CONSOLE_SESSION_SECRET: SESSION_SECRET,
      VITRAL_URL: `http://127.0.0.1:${engine.port}`,
      CONSOLE_HOST: "127.0.0.1",
      CONSOLE_PORT: String(port),
      CONSOLE_COOKIE_SECURE: "false",
    });
    await waitFor(`${base}/healthz`, 15_000);
  });

  afterAll(async () => {
    host?.kill();
    await host?.exited;
    engine?.stop(true);
  });

  test("/healthz and /login answer; /login is English and names no managed-only product", async () => {
    expect(await (await fetch(`${base}/healthz`)).text()).toBe("ok");
    const login = await fetch(`${base}/login`);
    expect(login.status).toBe(200);
    expect(login.headers.get("content-type")).toContain("text/html");
    const html = await login.text();
    expect(html).toContain('<html lang="en"');
    expect(html).toContain('<div id="root"></div>');
    // The self-host page turns the Vitral Cloud links on by default.
    expect(html).toContain(`<meta name="${CLOUD_UPSELL_META}" content="on">`);
    for (const pattern of MANAGED_ONLY) expect(html).not.toMatch(pattern);
    // Without a session the panel sends the browser to /login.
    const home = await fetch(`${base}/data`, { redirect: "manual" });
    expect(home.status).toBe(302);
    expect(home.headers.get("location")).toBe(`/login?next=${encodeURIComponent("/data")}`);
  });

  test("sign-in over the socket, and a forged X-Forwarded-For does not dodge the limiter", async () => {
    const signIn = (token: string, forwardedFor: string) =>
      fetch(`${base}/api/session`, {
        method: "POST",
        headers: { ...UI_HEADERS, "content-type": "application/json", "x-forwarded-for": forwardedFor },
        body: JSON.stringify({ token }),
      });
    const ok = await signIn(ADMIN_TOKEN, "198.51.100.200");
    expect(ok.status).toBe(200);
    expect(ok.headers.get("set-cookie")).toContain("HttpOnly");
    for (let i = 0; i < 10; i += 1) expect((await signIn("wrong-token-0123456789", `198.51.100.${i}`)).status).toBe(401);
    expect((await signIn(ADMIN_TOKEN, "198.51.100.77")).status).toBe(429);
  });
});

describe("console host with VITRAL_METRICS_TOKEN", () => {
  const METRICS_TOKEN = "metrics-test-token-not-real-0123456789";
  let engine: ReturnType<typeof Bun.serve>;
  let host: Subprocess<"ignore", "pipe", "pipe">;
  let base: string;
  const seen: { path: string; method: string; authorization: string | null }[] = [];

  beforeAll(async () => {
    engine = Bun.serve({
      hostname: "127.0.0.1",
      port: 0,
      fetch(request) {
        const path = new URL(request.url).pathname;
        const authorization = request.headers.get("authorization");
        seen.push({ path, method: request.method, authorization });
        if (path === "/metrics") {
          if (authorization !== `Bearer ${METRICS_TOKEN}`) return new Response(null, { status: 401 });
          return Response.json({ extra: { jobs_pending: 1, jobs_due: 0, jobs_running: 0, oldest_due_job_ms: 0 } });
        }
        if (authorization !== `Bearer ${ADMIN_TOKEN}`) return new Response(null, { status: 401, headers: { "www-authenticate": "Bearer" } });
        return Response.json({ tables: [], skipped: [], serverTime: "2026-12-01T00:00:00Z" });
      },
    });
    const port = freePort();
    base = `http://127.0.0.1:${port}`;
    host = startHost({
      CONSOLE_SESSION_SECRET: SESSION_SECRET,
      VITRAL_URL: `http://127.0.0.1:${engine.port}`,
      CONSOLE_HOST: "127.0.0.1",
      CONSOLE_PORT: String(port),
      CONSOLE_COOKIE_SECURE: "false",
      VITRAL_METRICS_TOKEN: METRICS_TOKEN,
      VITRAL_CONSOLE_CLOUD_UPSELL: "0",
    });
    await waitFor(`${base}/healthz`, 15_000);
  });

  afterAll(async () => {
    host?.kill();
    await host?.exited;
    engine?.stop(true);
  });

  test("VITRAL_CONSOLE_CLOUD_UPSELL=0 leaves the Vitral Cloud links off", async () => {
    const html = await (await fetch(`${base}/login`)).text();
    expect(html).toContain('<div id="root"></div>');
    expect(html).not.toContain(CLOUD_UPSELL_META);
  });

  test("the host sends its metrics token to GET /metrics only, and never prints it", async () => {
    const signIn = await fetch(`${base}/api/session`, {
      method: "POST",
      headers: { ...UI_HEADERS, "content-type": "application/json" },
      body: JSON.stringify({ token: ADMIN_TOKEN }),
    });
    expect(signIn.status).toBe(200);
    const cookie = (signIn.headers.get("set-cookie") ?? "").split(";")[0] ?? "";
    const response = await fetch(`${base}/api/engine/metrics`, { headers: { ...UI_HEADERS, cookie } });
    expect(response.status).toBe(200);
    expect(await response.json()).toEqual({ extra: { jobs_pending: 1, jobs_due: 0, jobs_running: 0, oldest_due_job_ms: 0 } });
    const reset = await fetch(`${base}/api/engine/metrics`, { method: "POST", headers: { ...UI_HEADERS, cookie } });
    expect(reset.status).toBe(405);

    expect(seen.filter((item) => item.path === "/metrics")).toEqual([{ path: "/metrics", method: "GET", authorization: `Bearer ${METRICS_TOKEN}` }]);
    for (const item of seen.filter((entry) => entry.path !== "/metrics")) expect(item.authorization).toBe(`Bearer ${ADMIN_TOKEN}`);

    host.kill();
    await host.exited;
    const output = `${await new Response(host.stdout).text()}\n${await new Response(host.stderr).text()}`;
    expect(output).toContain("listening on");
    expect(output).not.toContain(METRICS_TOKEN);
    expect(output).not.toContain(ADMIN_TOKEN);
    expect(output).not.toContain("Metrics screen is off");
  });
});

describe("console host refuses the public development secret off loopback", () => {
  for (const [label, env] of [
    ["CONSOLE_DEV=1 on 0.0.0.0", { CONSOLE_DEV: "1", CONSOLE_HOST: "0.0.0.0" }],
    ["the public secret supplied on ::", { CONSOLE_SESSION_SECRET: DEV_SESSION_SECRET, CONSOLE_HOST: "::" }],
  ] as const) {
    test(label, async () => {
      const host = startHost({ ...env, CONSOLE_PORT: String(freePort()), VITRAL_URL: "http://127.0.0.1:9" });
      const code = await host.exited;
      const stderr = await new Response(host.stderr).text();
      expect(code).toBe(1);
      expect(stderr).toContain("loopback");
      expect(stderr).not.toContain(DEV_SESSION_SECRET);
    });
  }
});
