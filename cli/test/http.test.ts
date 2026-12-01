import { afterEach, describe, expect, test } from "bun:test";
import http from "node:http";
import type { AddressInfo } from "node:net";

import { EngineClient, EngineError, errorFrom, type HttpRequest, requestHeaders } from "../src/http.ts";
import { engineBody } from "./helpers.ts";

const TOKEN = "admin-token-for-cli-tests-0123456789";

interface Seen {
  method: string;
  url: string;
  headers: http.IncomingHttpHeaders;
  body: string;
}

const servers: http.Server[] = [];
afterEach(() => {
  while (servers.length > 0) servers.pop()!.close();
});

/** A local HTTP server that records requests and answers with `status` and `body`. */
async function engine(status: number, body: unknown): Promise<{ url: string; seen: Seen[] }> {
  const seen: Seen[] = [];
  const server = http.createServer((req, res) => {
    const chunks: Buffer[] = [];
    req.on("data", (c: Buffer) => chunks.push(c));
    req.on("end", () => {
      seen.push({ method: req.method ?? "", url: req.url ?? "", headers: req.headers, body: Buffer.concat(chunks).toString() });
      res.writeHead(status, { "content-type": "application/json" });
      res.end(typeof body === "string" ? body : JSON.stringify(body));
    });
  });
  servers.push(server);
  await new Promise<void>((resolvePromise) => server.listen(0, "127.0.0.1", resolvePromise));
  const { port } = server.address() as AddressInfo;
  return { url: `http://127.0.0.1:${port}`, seen };
}

describe("EngineClient over node:http", () => {
  test("deploy sends the bearer token and the app unit, and nothing a browser would send", async () => {
    const { url, seen } = await engine(200, engineBody());
    const client = new EngineClient(url, TOKEN);
    const js = '(() => { query("listNotes", {}); })();\n';
    const result = await client.deploy(js);
    expect(result.sha256).toBe("ab".repeat(32));
    expect(result.functions).toHaveLength(1);
    expect(seen).toHaveLength(1);
    const [req] = seen;
    expect(req!.method).toBe("POST");
    expect(req!.url).toBe("/admin/deploy");
    expect(req!.headers.authorization).toBe(`Bearer ${TOKEN}`);
    expect(req!.headers["content-type"]).toBe("application/json");
    expect(req!.headers["user-agent"]).toMatch(/^vitral-cli\/0\.0\.0 (node|bun)\//);
    const sent = JSON.parse(req!.body) as { units: { name: string; js: string }[]; js?: unknown };
    expect(sent.units).toHaveLength(1);
    expect(sent.units[0]!.name).toBe("app");
    expect(sent.units[0]!.js).toBe(js);
    // A top-level `js` body is refused: no top-level `js`.
    expect(sent).toEqual({ units: [{ name: "app", js }] });
    expect("js" in sent).toBe(false);
    for (const header of ["origin", "cookie", "referer", "sec-fetch-mode", "sec-fetch-site", "sec-fetch-dest"]) {
      expect(req!.headers[header]).toBeUndefined();
    }
  });

  test("codegen posts to /admin/codegen and a null appliedAt is kept", async () => {
    const { url, seen } = await engine(200, engineBody({ appliedAt: undefined }));
    const result = await new EngineClient(url, TOKEN).codegen("x();");
    expect(seen[0]!.url).toBe("/admin/codegen");
    expect(JSON.parse(seen[0]!.body)).toEqual({ units: [{ name: "app", js: "x();" }] });
    expect(result.functions[0]!.unit).toBe("app");
    expect(result.appliedAt).toBeNull();
    expect(result.api).toContain("listNotes");
  });

  test("an engine error keeps the HTTP status, the code and the message", async () => {
    const { url } = await engine(400, { error: "registro: ReferenceError: nope is not defined", code: "invalid_bundle" });
    const err = await new EngineClient(url, TOKEN).deploy("nope();").catch((e: unknown) => e);
    expect(err).toBeInstanceOf(EngineError);
    expect(err).toMatchObject({ status: 400, code: "invalid_bundle" });
    expect((err as EngineError).message).toContain("ReferenceError: nope is not defined");
  });

  test("an unreachable engine is a clear error", async () => {
    const { url } = await engine(200, {});
    servers.pop()!.close();
    await new Promise((r) => setTimeout(r, 20));
    const err = await new EngineClient(url, TOKEN).deploy("x();").catch((e: unknown) => e);
    expect(err).toMatchObject({ status: 0, code: "unreachable" });
    expect((err as Error).message).toContain(`cannot reach the engine at ${url}`);
  });

  test("an answer without types is refused", async () => {
    const { url } = await engine(200, { sha256: "x" });
    const err = await new EngineClient(url, TOKEN).deploy("x();").catch((e: unknown) => e);
    expect(err).toMatchObject({ code: "bad_response" });
  });

  test("an injected transport sees the same request", async () => {
    const sent: HttpRequest[] = [];
    const client = new EngineClient("https://dev.example.com/base", TOKEN, async (req) => {
      sent.push(req);
      return { status: 200, text: JSON.stringify(engineBody()) };
    });
    await client.deploy("a();");
    expect(sent[0]!.url).toBe("https://dev.example.com/base/admin/deploy");
    expect(sent[0]!.headers).toEqual(requestHeaders(TOKEN, sent[0]!.body));
    expect(Object.keys(sent[0]!.headers).sort()).toEqual(["accept", "authorization", "content-length", "content-type", "user-agent"]);
  });
});

describe("errorFrom", () => {
  test("uses message, then error, and adds a hint for known cases", () => {
    expect(errorFrom(409, JSON.stringify({ error: "deploy requires push mode", code: "push_mode_required" }), "/admin/deploy").message).toBe(
      "deploy requires push mode\nstart the development engine with VITRAL_SCENES_SOURCE=push",
    );
    expect(errorFrom(400, JSON.stringify({ error: "e", message: "m", code: "c" }), "/admin/deploy").message).toBe("m");
    const unauthorized = errorFrom(401, "", "/admin/deploy");
    expect(unauthorized.code).toBe("http_401");
    expect(unauthorized.message).toContain("rejected the admin token");
    expect(unauthorized.message).not.toContain(TOKEN);
    expect(errorFrom(404, "", "/admin/codegen").message).toContain("/admin/codegen not found");
    expect(errorFrom(502, "<html>bad gateway</html>", "/admin/deploy").message).toBe("<html>bad gateway</html>");
  });
});
