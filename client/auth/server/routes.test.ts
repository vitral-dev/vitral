// Drift: the proxy's list must track `src/server.rs`. A new engine `/auth/*` route fails here
// until it is added to `PROXY_ROUTES` or `EXCLUDED_ROUTES`.
import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { EXCLUDED_ROUTES, PROXY_ROUTES } from "./routes";

const serverRs = readFileSync(resolve(import.meta.dir, "../../../src/server.rs"), "utf8");

/** Every `.route("/auth/…", …)` with its methods (excluding `options` and the `ignore_get` GETs). */
function engineAuthRoutes(): Map<string, { methods: string[]; ignoredGet: boolean }> {
  const out = new Map<string, { methods: string[]; ignoredGet: boolean }>();
  const chunks = serverRs.split(".route(").slice(1);
  for (const chunk of chunks) {
    const m = /^\s*"([^"]+)"\s*,([\s\S]*)$/.exec(chunk);
    if (!m || !m[1].startsWith("/auth/")) continue;
    // Up to the end of this call: the rest of the chunk may contain `.layer(...)` or other things.
    const body = m[2];
    const methods: string[] = [];
    let ignoredGet = false;
    for (const call of body.matchAll(/(?:^|[\s.(])(get|post|put|patch|delete|any)\(([^)]*)\)/g)) {
      if (call[1] === "get" && call[2].includes("ignore_get")) {
        ignoredGet = true;
        continue;
      }
      methods.push(call[1].toUpperCase());
    }
    out.set(m[1], { methods, ignoredGet });
  }
  return out;
}

test("PROXY_ROUTES plus the excluded routes is exactly the engine's /auth/* set", () => {
  const engine = engineAuthRoutes();
  expect(engine.size).toBeGreaterThan(20);
  const ours = new Set([...PROXY_ROUTES.keys(), ...EXCLUDED_ROUTES]);
  expect([...ours].sort()).toEqual([...engine.keys()].sort());
});

test("every forwarded route has the same method as in the engine", () => {
  const engine = engineAuthRoutes();
  for (const [path, route] of PROXY_ROUTES) {
    expect({ path, methods: engine.get(path)?.methods }).toEqual({ path, methods: [route.method] });
  }
  // The ignored GETs belong only to the email routes, and the proxy does not forward them.
  for (const [path, info] of engine) {
    if (info.ignoredGet) expect(path.startsWith("/auth/email/")).toBe(true);
  }
  expect(engine.get("/auth/.well-known/jwks.json")?.methods).toEqual(["GET"]);
});

test("route kinds: refresh, signout, and plain for the rest", () => {
  expect(PROXY_ROUTES.get("/auth/token/refresh")).toEqual({ method: "POST", kind: "refresh" });
  expect(PROXY_ROUTES.get("/auth/sign-out")).toEqual({ method: "POST", kind: "signout" });
  expect(PROXY_ROUTES.get("/auth/account")).toEqual({ method: "GET", kind: "plain" });
  expect(PROXY_ROUTES.get("/auth/sessions")).toEqual({ method: "GET", kind: "plain" });
  const kinds = [...PROXY_ROUTES.values()].map((r) => r.kind);
  expect(kinds.filter((k) => k !== "plain").length).toBe(2);
});
