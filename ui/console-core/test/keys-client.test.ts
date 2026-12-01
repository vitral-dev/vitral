import { describe, expect, test } from "bun:test";
import {
  apiKeysPath,
  createKeysClient,
  DATA_BROWSER_KEY_SCOPES,
  dataBrowserKeysPath,
  isKeyReference,
  keyPath,
  KeysRequestError,
  parseApiKeyList,
  parseDataBrowserKeyList,
  type FetchLike,
} from "../src/client";
import { fakeId, fakeKeyText, initialApiKeys, initialDataBrowserKeys } from "./keys-engine";

interface Call {
  input: string;
  init: RequestInit;
}

function recorder(respond: (call: Call) => Response | Promise<Response>) {
  const calls: Call[] = [];
  const fetch: FetchLike = async (input, init = {}) => {
    const call = { input, init };
    calls.push(call);
    return respond(call);
  };
  return { calls, fetch };
}

function json(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
}

async function rejection(promise: Promise<unknown>): Promise<KeysRequestError> {
  try {
    await promise;
  } catch (error) {
    if (error instanceof KeysRequestError) return error;
    throw error;
  }
  throw new Error("expected a rejection");
}

const NEW_API_KEY = fakeKeyText("vtk", 0xaa);
const NEW_DATA_BROWSER_KEY = fakeKeyText("vak", 0xbb);

describe("keys client", () => {
  test("listApiKeys calls the same-origin proxy and keeps only the documented fields", async () => {
    // An engine that (wrongly) sent the key text and its hash: the client drops them.
    const leaky = initialApiKeys().map((row) => ({ ...row, key: NEW_API_KEY, hash: "ab".repeat(32), keyHash: "cd".repeat(32) }));
    const { calls, fetch } = recorder(() => json(200, { keys: leaky }));
    const rows = await createKeysClient({ fetch }).listApiKeys();
    expect(calls).toHaveLength(1);
    expect(calls[0]?.input).toBe("/api/engine/admin/keys");
    expect(calls[0]?.init.method).toBe("GET");
    expect(calls[0]?.init.body).toBeUndefined();
    expect(calls[0]?.init.cache).toBe("no-store");
    const headers = new Headers(calls[0]?.init.headers);
    expect(headers.get("x-vitral-console")).toBe("1");
    expect(headers.get("accept")).toBe("application/json");
    expect(headers.get("authorization")).toBeNull();
    expect(rows).toEqual(initialApiKeys());
    for (const row of rows) {
      expect(Object.keys(row)).toEqual(["id", "project", "name", "prefix", "tenant", "createdAt", "revokedAt", "lastUsedAt"]);
    }
    expect(JSON.stringify(rows)).not.toContain(NEW_API_KEY);
    expect(JSON.stringify(rows)).not.toContain("ab".repeat(32));
  });

  test("listDataBrowserKeys keeps only the documented fields", async () => {
    const leaky = initialDataBrowserKeys().map((row) => ({ ...row, key: NEW_DATA_BROWSER_KEY, hash: "ab".repeat(32) }));
    const { calls, fetch } = recorder(() => json(200, { adminKeys: leaky }));
    const rows = await createKeysClient({ fetch }).listDataBrowserKeys();
    expect(calls[0]?.input).toBe("/api/engine/admin/admin-keys");
    expect(calls[0]?.init.method).toBe("GET");
    expect(rows).toEqual(initialDataBrowserKeys());
    for (const row of rows) expect(Object.keys(row)).toEqual(["id", "name", "prefix", "scopes", "createdAt", "revokedAt"]);
    expect(JSON.stringify(rows)).not.toContain(NEW_DATA_BROWSER_KEY);
  });

  test("absent nullable fields read as null; anything else malformed is refused", () => {
    const [row] = parseApiKeyList({ keys: [{ id: "a", project: "p", name: "n", prefix: "vtk_0", createdAt: "t" }] });
    expect(row).toEqual({ id: "a", project: "p", name: "n", prefix: "vtk_0", tenant: null, createdAt: "t", revokedAt: null, lastUsedAt: null });
    const bad: unknown[] = [
      null,
      [],
      { keys: null },
      { keys: [null] },
      { keys: [{ id: 1, project: "p", name: "n", prefix: "x", createdAt: "t" }] },
      { keys: [{ id: "a", project: "p", name: "n", prefix: "x", createdAt: "t", tenant: 3 }] },
      { adminKeys: [] },
    ];
    for (const value of bad) expect(() => parseApiKeyList(value)).toThrow(KeysRequestError);
    expect(() => parseDataBrowserKeyList({ adminKeys: [{ id: "a", name: "n", prefix: "x", scopes: "data:read", createdAt: "t" }] })).toThrow(KeysRequestError);
    expect(() => parseDataBrowserKeyList({ keys: [] })).toThrow(KeysRequestError);
  });

  test("createApiKey posts the name (and a tenant only when given) and returns the plaintext to the caller", async () => {
    const { calls, fetch } = recorder(() => json(201, { id: fakeId("A", 9), name: "ci", prefix: NEW_API_KEY.slice(0, 12), key: NEW_API_KEY }));
    const client = createKeysClient({ fetch });

    const created = await client.createApiKey({ name: "ci" });
    expect(created).toEqual({ id: fakeId("A", 9), name: "ci", prefix: NEW_API_KEY.slice(0, 12), key: NEW_API_KEY });
    expect(calls[0]?.input).toBe("/api/engine/admin/keys");
    expect(calls[0]?.init.method).toBe("POST");
    expect(calls[0]?.init.body).toBe(JSON.stringify({ name: "ci" }));
    expect(new Headers(calls[0]?.init.headers).get("content-type")).toBe("application/json");

    await client.createApiKey({ name: "ci", tenant: "" });
    expect(calls[1]?.init.body).toBe(JSON.stringify({ name: "ci" }));
    await client.createApiKey({ name: "ci", tenant: "acme" });
    expect(calls[2]?.init.body).toBe(JSON.stringify({ name: "ci", tenant: "acme" }));

    for (const call of calls) expect(call.input).not.toContain(NEW_API_KEY);
  });

  test("createDataBrowserKey posts the name and the scope and returns the plaintext", async () => {
    const { calls, fetch } = recorder(() =>
      json(201, { id: fakeId("B", 9), name: "desk", prefix: NEW_DATA_BROWSER_KEY.slice(0, 12), scopes: ["auth:admin"], key: NEW_DATA_BROWSER_KEY }),
    );
    const created = await createKeysClient({ fetch }).createDataBrowserKey({ name: "desk", scope: "auth:admin" });
    expect(created.key).toBe(NEW_DATA_BROWSER_KEY);
    expect(created.scopes).toEqual(["auth:admin"]);
    expect(calls[0]?.input).toBe("/api/engine/admin/admin-keys");
    expect(calls[0]?.init.method).toBe("POST");
    expect(calls[0]?.init.body).toBe(JSON.stringify({ name: "desk", scope: "auth:admin" }));
    expect([...DATA_BROWSER_KEY_SCOPES]).toEqual(["data:read", "data:write", "auth:admin"]);
  });

  test("a 201 without a key text is malformed", async () => {
    const { fetch } = recorder(() => json(201, { id: "a", name: "ci", prefix: "vtk_0" }));
    expect((await rejection(createKeysClient({ fetch }).createApiKey({ name: "ci" }))).kind).toBe("malformed");
  });

  test("revoke sends DELETE to the encoded id and returns the row without a key", async () => {
    const revokedRow = { ...initialApiKeys()[0], revokedAt: "2026-12-01T12:00:00+00:00", key: NEW_API_KEY };
    const { calls, fetch } = recorder((call) =>
      call.input.includes("/admin-keys/") ? json(200, { ...initialDataBrowserKeys()[0], revokedAt: "2026-12-01T12:00:00+00:00" }) : json(200, revokedRow),
    );
    const client = createKeysClient({ fetch });
    const row = await client.revokeApiKey(fakeId("A", 1));
    expect(calls[0]?.input).toBe(`/api/engine/admin/keys/${fakeId("A", 1)}`);
    expect(calls[0]?.init.method).toBe("DELETE");
    expect(calls[0]?.init.body).toBeUndefined();
    expect(row.revokedAt).toBe("2026-12-01T12:00:00+00:00");
    expect(JSON.stringify(row)).not.toContain(NEW_API_KEY);

    const other = await client.revokeDataBrowserKey("browser-read");
    expect(calls[1]?.input).toBe("/api/engine/admin/admin-keys/browser-read");
    expect(other.scopes).toEqual(["data:read"]);
  });

  test("a key text, a path, or an empty reference never reaches a URL", async () => {
    const { calls, fetch } = recorder(() => json(200, {}));
    const client = createKeysClient({ fetch });
    for (const reference of [NEW_API_KEY, NEW_DATA_BROWSER_KEY, "", "..", "a/b", "a b", "x".repeat(65), "a%2Fb"]) {
      expect((await rejection(client.revokeApiKey(reference))).kind).toBe("invalid_reference");
      expect((await rejection(client.revokeDataBrowserKey(reference))).kind).toBe("invalid_reference");
    }
    expect(calls).toHaveLength(0);
    expect(isKeyReference(fakeId("A", 1))).toBe(true);
    expect(isKeyReference("my.key-name_1")).toBe(true);
    expect(isKeyReference(NEW_API_KEY)).toBe(false);
    expect(() => keyPath("/api/engine/admin/keys", NEW_API_KEY)).toThrow(KeysRequestError);
    expect(keyPath(apiKeysPath("/api/engine"), "backend")).toBe("/api/engine/admin/keys/backend");
    expect(keyPath(dataBrowserKeysPath("/x"), "a.b")).toBe("/x/admin/admin-keys/a.b");
  });

  test("errors keep the engine's text and map to a kind", async () => {
    const cases: [number, unknown, string, string | null][] = [
      [400, { error: "invalid name" }, "bad_request", "invalid name"],
      [400, { error: "invalid tenant" }, "bad_request", "invalid tenant"],
      [400, { error: "invalid scope" }, "bad_request", "invalid scope"],
      [409, { error: "an active key with that name already exists" }, "conflict", "an active key with that name already exists"],
      [409, { error: "matches one key's id and another key's name" }, "conflict", "matches one key's id and another key's name"],
      [404, { error: "does not exist" }, "not_found", "does not exist"],
      [413, { error: "body too large" }, "too_large", "body too large"],
      [400, { error: { code: "invalid_request", message: "Request body is too large." } }, "bad_request", "Request body is too large."],
      [502, { error: { code: "internal", message: "The console cannot reach the engine." } }, "unreachable", "The console cannot reach the engine."],
      [500, { error: "internal error" }, "engine", "internal error"],
      [503, "plain text", "engine", "plain text"],
    ];
    for (const [status, body, kind, detail] of cases) {
      const { fetch } = recorder(() =>
        typeof body === "string" ? new Response(body, { status }) : json(status, body),
      );
      const error = await rejection(createKeysClient({ fetch }).createApiKey({ name: "x" }));
      expect(error.kind).toBe(kind as KeysRequestError["kind"]);
      expect(error.status).toBe(status);
      expect(error.detail).toBe(detail);
    }
  });

  test("a 401 calls onUnauthorized; a failed fetch is a network error; an abort is passed on", async () => {
    let ended = 0;
    const unauthorized = recorder(() => json(401, { error: { code: "unauthorized", message: "The session ended. Sign in again." } }));
    const error = await rejection(createKeysClient({ fetch: unauthorized.fetch, onUnauthorized: () => (ended += 1) }).listApiKeys());
    expect(error.kind).toBe("unauthorized");
    expect(ended).toBe(1);

    const down: FetchLike = async () => {
      throw new TypeError("connection refused");
    };
    expect((await rejection(createKeysClient({ fetch: down }).listDataBrowserKeys())).kind).toBe("network");

    const controller = new AbortController();
    controller.abort();
    const aborting: FetchLike = async (_input, init) => {
      throw init?.signal?.reason ?? new DOMException("aborted", "AbortError");
    };
    let caught: unknown;
    try {
      await createKeysClient({ fetch: aborting }).listApiKeys(controller.signal);
    } catch (thrown) {
      caught = thrown;
    }
    expect(caught).not.toBeInstanceOf(KeysRequestError);
  });

  test("the base prefix is configurable and a trailing slash is dropped", async () => {
    const { calls, fetch } = recorder(() => json(200, { keys: [] }));
    await createKeysClient({ fetch, base: "/api/other/" }).listApiKeys();
    expect(calls[0]?.input).toBe("/api/other/admin/keys");
  });
});
