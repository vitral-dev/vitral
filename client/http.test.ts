import { expect, test } from "bun:test";
import { VitralHttpClient, VitralHttpError } from "./http";
import { REPLAY_CUSTOM } from "./vitral";

const source = await Bun.file(new URL("./http.ts", import.meta.url)).text();

test("the HTTP client warns that it is not for the browser", () => {
  expect(source.toLowerCase()).toContain("do not use it in the browser");
  expect(source).not.toContain("WebSocket");
  expect(source).not.toContain("document.");
  expect(source).not.toContain("window.");
});

test("query, mutation and action hit /api with Bearer and no Origin", async () => {
  const seen: { url: string; init: RequestInit }[] = [];
  const original = globalThis.fetch;
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    seen.push({ url: String(input), init: init ?? {} });
    const url = String(input);
    if (url.endsWith("/api/action")) {
      return new Response(
        JSON.stringify({
          status: "error",
          errorMessage:
            "an action can only be scheduled from a mutation with ctx.scheduler.runAt and idempotencyKey; /api/action does not run it",
          logLines: [],
        }),
        { status: 400, headers: { "content-type": "application/json" } },
      );
    }
    return new Response(
      JSON.stringify({
        status: "success",
        value: { id: "t1", kind: url.split("/").at(-1) },
        commit: 4,
        logLines: [],
      }),
      { status: 200, headers: { "content-type": "application/json" } },
    );
  }) as typeof fetch;

  try {
    const client = new VitralHttpClient("http://127.0.0.1:8787/", {
      apiKey: "vtk_testsecret",
    });
    const queried = await client.query("listTasks", { tenantId: "A" });
    const mutated = await client.mutation("addTask", { tenantId: "A", title: "x" });
    await expect(client.action("deliverPing", { tenantId: "A" })).rejects.toThrow(
      "scheduled from a mutation",
    );

    expect(queried).toEqual({ id: "t1", kind: "query" });
    expect(mutated).toEqual({ id: "t1", kind: "mutation" });
    expect(seen.map((call) => call.url)).toEqual([
      "http://127.0.0.1:8787/api/query",
      "http://127.0.0.1:8787/api/mutation",
      "http://127.0.0.1:8787/api/action",
    ]);
    for (const call of seen) {
      const headers = new Headers(call.init.headers);
      expect(headers.get("authorization")).toBe("Bearer vtk_testsecret");
      expect(headers.get("origin")).toBeNull();
      expect(headers.get("sec-fetch-mode")).toBeNull();
      expect(headers.get("sec-fetch-site")).toBeNull();
      expect(call.init.method).toBe("POST");
      const body = JSON.parse(String(call.init.body)) as {
        path: string;
        args: { tenantId: string };
        format: string;
      };
      expect(body.format).toBe("json");
      expect(body.args.tenantId).toBe("A");
      expect(body.path.length).toBeGreaterThan(0);
      expect("idempotencyKey" in body).toBe(false);
      expect(call.url).not.toContain("vtk_testsecret");
    }
  } finally {
    globalThis.fetch = original;
  }
});

test("mutation sends idempotencyKey only when one is passed", async () => {
  const seen: string[] = [];
  const original = globalThis.fetch;
  globalThis.fetch = (async (_input: RequestInfo | URL, init?: RequestInit) => {
    seen.push(String(init?.body ?? ""));
    return new Response(
      JSON.stringify({ status: "success", value: { id: "t1" }, commit: 1, logLines: [] }),
      { status: 200, headers: { "content-type": "application/json" } },
    );
  }) as typeof fetch;
  try {
    const client = new VitralHttpClient("http://127.0.0.1:8787/", { apiKey: "vtk_testsecret" });
    await client.mutation("addTask", { tenantId: "A", title: "x" }, { idempotencyKey: "k1" });
    const body = JSON.parse(seen[0]) as { idempotencyKey?: string; path: string; format: string };
    expect(body.idempotencyKey).toBe("k1");
    expect(body.path).toBe("addTask");
    expect(body.format).toBe("json");
  } finally {
    globalThis.fetch = original;
  }
});

test("an HTTP error keeps the message but not the key", async () => {
  const original = globalThis.fetch;
  globalThis.fetch = (async () =>
    new Response(
      JSON.stringify({
        status: "error",
        errorMessage: "invalid key",
        logLines: [],
      }),
      { status: 401, headers: { "content-type": "application/json" } },
    )) as typeof fetch;
  try {
    const client = new VitralHttpClient("ws://127.0.0.1:9", { apiKey: "vtk_invalid" });
    try {
      await client.query("listTasks", {});
      throw new Error("should have failed");
    } catch (err) {
      expect(err).toBeInstanceOf(VitralHttpError);
      const http = err as VitralHttpError;
      expect(http.statusCode).toBe(401);
      expect(http.message).toBe("invalid key");
      expect(http.message).not.toContain("vtk_invalid");
    }
  } finally {
    globalThis.fetch = original;
  }
});

test("the replay of a custom mutation is maybeApplied; any other error is not", async () => {
  const original = globalThis.fetch;
  const answer = (status: number, errorMessage: string) =>
    (async () =>
      new Response(JSON.stringify({ status: "error", errorMessage, logLines: [] }), {
        status,
        headers: { "content-type": "application/json" },
      })) as unknown as typeof fetch;
  try {
    const client = new VitralHttpClient("ws://127.0.0.1:9", { apiKey: "vtk_invalid" });
    const failure = async (status: number, message: string) => {
      globalThis.fetch = answer(status, message);
      return (await client.mutation("addTask", {}, { idempotencyKey: "k1" }).catch((e: unknown) => e)) as VitralHttpError;
    };
    const replay = await failure(400, REPLAY_CUSTOM);
    expect(replay).toBeInstanceOf(VitralHttpError);
    expect(replay.statusCode).toBe(400);
    expect(replay.maybeApplied).toBe(true);
    expect((await failure(400, "no access to this tenant")).maybeApplied).toBe(false);
    expect((await failure(500, REPLAY_CUSTOM)).maybeApplied).toBe(false);
    expect((await failure(401, "invalid key")).maybeApplied).toBe(false);
  } finally {
    globalThis.fetch = original;
  }
});
