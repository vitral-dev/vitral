import { describe, expect, test } from "bun:test";
import { readConsoleConfig, DEV_SESSION_SECRET, type AssetSource } from "../src/server";
import { ADMIN_TOKEN, mockEngine, pageRequest, signIn, testServer } from "./helpers";

const assets: AssetSource = {
  asset: async (name) => (name === "main.js" ? new Response("console.log(1)", { headers: { "content-type": "text/javascript" } }) : null),
  favicon: async () => new Response("<svg/>", { headers: { "content-type": "image/svg+xml" } }),
};

describe("pages", () => {
  test("console pages redirect to /login without a session", async () => {
    const { app } = testServer();
    const data = await app.fetch(pageRequest("/data?table=deals"));
    expect(data.status).toBe(302);
    expect(data.headers.get("location")).toBe(`/login?next=${encodeURIComponent("/data?table=deals")}`);
    const root = await app.fetch(pageRequest("/"));
    expect(root.headers.get("location")).toBe("/login");
  });

  test("/login is public and holds no session data", async () => {
    const { app } = testServer();
    const response = await app.fetch(pageRequest("/login"));
    expect(response.status).toBe(200);
    expect(response.headers.get("content-type")).toContain("text/html");
    expect(response.headers.get("content-security-policy")).toContain("script-src 'self'");
    expect(response.headers.get("content-security-policy")).toContain("frame-ancestors 'none'");
    expect(response.headers.get("x-content-type-options")).toBe("nosniff");
    expect(response.headers.get("cache-control")).toBe("no-store");
    const html = await response.text();
    expect(html).toContain('<div id="root"></div>');
    expect(html).toContain('data-theme="dark"');
    expect(html).not.toMatch(/<script>/);
  });

  test("a signed-in page never contains the admin token", async () => {
    const { app } = testServer();
    const cookie = await signIn(app);
    const response = await app.fetch(pageRequest("/data", cookie));
    expect(response.status).toBe(200);
    const html = await response.text();
    expect(html).not.toContain(ADMIN_TOKEN);
    expect(html).not.toContain(cookie.split("=")[1] ?? "--");
    // Signed in, /login goes home.
    const login = await app.fetch(pageRequest("/login", cookie));
    expect(login.status).toBe(302);
    expect(login.headers.get("location")).toBe("/");
  });

  test("the theme cookie picks the first-paint theme", async () => {
    const { app } = testServer();
    const response = await app.fetch(new Request("http://console.test/login", { headers: { cookie: "vitral_console_theme=light" } }));
    expect(await response.text()).toContain('data-theme="light"');
    const odd = await app.fetch(new Request("http://console.test/login", { headers: { cookie: 'vitral_console_theme="><script>' } }));
    expect(await odd.text()).toContain('data-theme="dark"');
  });

  test("assets are plain file names only", async () => {
    const { app } = testServer(mockEngine(), { assets });
    expect((await app.fetch(pageRequest("/assets/main.js"))).status).toBe(200);
    expect((await app.fetch(pageRequest("/assets/missing.js"))).status).toBe(404);
    expect((await app.fetch(pageRequest("/assets/.env"))).status).toBe(404);
    expect((await app.fetch(pageRequest("/assets/%2e%2e%2fpackage.json"))).status).toBe(404);
    expect((await app.fetch(pageRequest("/assets/main.ts"))).status).toBe(404);
    expect((await app.fetch(pageRequest("/favicon.svg"))).status).toBe(200);
  });

  test("health and methods", async () => {
    const { app } = testServer();
    expect(await (await app.fetch(pageRequest("/healthz"))).text()).toBe("ok");
    expect((await app.fetch(new Request("http://console.test/data", { method: "POST" }))).status).toBe(405);
  });
});

describe("config", () => {
  test("a session secret is required outside development", () => {
    expect(() => readConsoleConfig({})).toThrow(/CONSOLE_SESSION_SECRET/);
    expect(() => readConsoleConfig({ CONSOLE_SESSION_SECRET: "short" })).toThrow(/32/);
  });

  test("development falls back to the public secret with a warning and plain-HTTP cookies", () => {
    const config = readConsoleConfig({ CONSOLE_DEV: "1" });
    expect(config.sessionSecret).toBe(DEV_SESSION_SECRET);
    expect(config.secureCookies).toBe(false);
    expect(config.warnings.join("\n")).toContain("development secret");
  });

  test("production defaults", () => {
    const secret = "a".repeat(64);
    const config = readConsoleConfig({ CONSOLE_SESSION_SECRET: secret, VITRAL_URL: "http://vitral:8787" });
    expect(config.secureCookies).toBe(true);
    expect(config.engineUrl).toBe("http://vitral:8787");
    expect(config.sessionTtlSeconds).toBe(8 * 3600);
    expect(config.warnings.join("\n")).not.toContain(secret);
    expect(() => readConsoleConfig({ CONSOLE_SESSION_SECRET: secret, CONSOLE_SESSION_TTL_HOURS: "48" })).toThrow();
  });
});
