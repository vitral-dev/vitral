// The Resend app without an engine and without a network: the manifest and the package files, the
// descriptor the factory builds, the CLI bundling server.ts (and the action and lib files it
// imports), and the `resend:sendEmail` action run against a fake ctx whose `fetch` is a recording
// mock. The key is a fake built at run time. The engine-backed test is resend.integration.test.ts.
import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

import { bundleEntry } from "../../../cli/src/bundle.ts";
import { defineComponent, defineProject } from "../../../cli/src/define.ts";
import { resolveComponent } from "../../../cli/src/project.ts";
import { LAST_ATTEMPT } from "../lib/attempts.ts";

const PACKAGE_DIR = fileURLToPath(new URL("..", import.meta.url));
const SERVER = `${PACKAGE_DIR}server.ts`;
const read = (name: string): string => readFileSync(`${PACKAGE_DIR}${name}`, "utf8");
/** Every TypeScript file of the app's server code: server.ts, actions/*.ts and lib/*.ts. */
const SOURCES = ["server.ts", ...["actions", "lib"].flatMap((dir) => readdirSync(`${PACKAGE_DIR}${dir}`).sort().map((file) => `${dir}/${file}`))];
const ACTION_FILES = readdirSync(`${PACKAGE_DIR}actions`).sort();
const pkg = JSON.parse(read("package.json")) as Record<string, unknown>;
const manifest = JSON.parse(read("vitral.component.json")) as Record<string, unknown>;

/** Obviously fake, and built at run time so no key-shaped literal sits in the source. */
const KEY = ["re", "fake", "for", "unit", "tests"].join("_");
const HOOK = "mail:onResult";

/** The same descriptor component.js builds, with `@vitral-dev/cli/config` taken from the sources. */
const resend = defineComponent({
  manifest: new URL("../vitral.component.json", import.meta.url),
  entry: new URL("../server.ts", import.meta.url),
  optionKeys: ["hooks"],
});

// ---------------------------------------------------------------------------------------------
// Running the bundled server code with stub globals.

type Validator = Record<string, unknown>;
type Handler = (ctx: FakeCtx, args: Record<string, unknown>) => Promise<unknown>;
interface Registered {
  args: Record<string, Validator>;
  handler: Handler;
}

/** `v` as the engine's runtime builds it: plain descriptions of each validator. */
const stubV = {
  string: () => ({ t: "string" }),
  number: () => ({ t: "number" }),
  boolean: () => ({ t: "boolean" }),
  any: () => ({ t: "any" }),
  array: (inner: Validator) => ({ t: "array", inner }),
  optional: (inner: Validator) => ({ t: "optional", inner }),
  record: (inner: Validator) => ({ t: "record", inner }),
  object: (fields: Record<string, Validator>) => ({ t: "object", fields }),
  union: (...members: Validator[]) => ({ t: "union", members }),
};

interface FetchCall {
  url: string;
  method: string | undefined;
  headers: Record<string, string>;
  body: string | undefined;
}
interface FakeResponse {
  status: number;
  headers?: Record<string, string>;
  body: string;
  bodyTooLarge?: boolean;
}
interface FakeCtx {
  attempt: number;
  fetch(url: string, init?: { method?: string; headers?: Record<string, string>; body?: string }): Promise<FakeResponse>;
  runMutation(name: string, args: Record<string, unknown>): Promise<unknown>;
}

async function load(options: Record<string, unknown>, env: Record<string, string | undefined>): Promise<Map<string, Registered>> {
  const bundle = await bundleEntry(SERVER, PACKAGE_DIR, 'resend: ', JSON.stringify(options));
  const registered = new Map<string, Registered>();
  const internalAction = (name: string, def: Registered): void => {
    registered.set(name, def);
  };
  // `process.env` is read at call time: the tests change `env` between calls.
  new Function("internalAction", "v", "process", bundle.js)(internalAction, stubV, { env });
  return registered;
}

interface Setup {
  hooks?: string | null;
  env?: Record<string, string | undefined>;
}

/** Loads the app and returns a runner for `resend:sendEmail`. */
async function setup(opts: Setup = {}) {
  const env: Record<string, string | undefined> = { RESEND_API_KEY: KEY, ...(opts.env ?? {}) };
  const options = opts.hooks === null ? {} : { hooks: { onResult: opts.hooks ?? HOOK } };
  const registered = await load(options, env);
  const action = registered.get("resend:sendEmail");
  if (action === undefined) throw new Error("resend:sendEmail is not registered");

  async function run(
    args: Record<string, unknown>,
    behaviour: { responses?: (FakeResponse | Error)[]; attempt?: number; hookFails?: boolean } = {},
  ) {
    const fetches: FetchCall[] = [];
    const hookCalls: { name: string; args: Record<string, unknown> }[] = [];
    const queue = [...(behaviour.responses ?? [])];
    const ctx: FakeCtx = {
      attempt: behaviour.attempt ?? 0,
      async fetch(url, init) {
        fetches.push({ url, method: init?.method, headers: { ...(init?.headers ?? {}) }, body: init?.body });
        const next = queue.shift();
        if (next === undefined) throw new Error("unexpected fetch: no canned response left");
        if (next instanceof Error) throw next;
        return { headers: {}, ...next };
      },
      async runMutation(name, hookArgs) {
        hookCalls.push({ name, args: hookArgs });
        if (behaviour.hookFails) throw new Error("hook failed");
        return null;
      },
    };
    let result: unknown;
    let thrown: Error | undefined;
    try {
      result = await action!.handler(ctx, args);
    } catch (err) {
      thrown = err as Error;
    }
    return { result, thrown, fetches, hookCalls };
  }
  return { env, action, run };
}

const ARGS = {
  requestId: "req_1",
  from: "Acme <hello@example.com>",
  to: "ada@example.com",
  subject: "Welcome",
  html: "<p>Hello</p>",
};
const OK: FakeResponse = { status: 200, body: JSON.stringify({ id: "49a3999c-0ce1-4ea6-ab68-afcd6dc2e794" }) };
const ID = "49a3999c-0ce1-4ea6-ab68-afcd6dc2e794";

/** True when `value`, serialized, holds the key. A boolean so a failure never prints the key. */
const leaks = (value: unknown): boolean => JSON.stringify(value, (_k, x) => (x instanceof Error ? x.message : x)).includes(KEY);

describe("resend:sendEmail arguments", () => {
  test("the schema the engine reads", async () => {
    const { action } = await setup();
    expect(Object.keys(action.args)).toEqual([
      "requestId",
      "from",
      "to",
      "subject",
      "html",
      "text",
      "cc",
      "bcc",
      "replyTo",
      "headers",
      "tags",
      "idempotencyKey",
    ]);
    const recipients = { t: "union", members: [{ t: "string" }, { t: "array", inner: { t: "string" } }] };
    expect(action.args.requestId).toEqual({ t: "string" });
    expect(action.args.to).toEqual(recipients);
    expect(action.args.cc).toEqual({ t: "optional", inner: recipients });
    expect(action.args.replyTo).toEqual({ t: "optional", inner: recipients });
    expect(action.args.headers).toEqual({ t: "optional", inner: { t: "record", inner: { t: "string" } } });
    expect(action.args.tags).toEqual({
      t: "optional",
      inner: { t: "array", inner: { t: "object", fields: { name: { t: "string" }, value: { t: "string" } } } },
    });
    // requestId, from, to and subject are the only required ones.
    const required = Object.entries(action.args).filter(([, validator]) => validator.t !== "optional").map(([name]) => name);
    expect(required).toEqual(["requestId", "from", "to", "subject"]);
  });

  test("only sendEmail is registered", async () => {
    const registered = await load({}, {});
    expect([...registered.keys()]).toEqual(["resend:sendEmail"]);
  });
});

describe("a successful send", () => {
  test("calls the official endpoint once, with a bearer key and a JSON body", async () => {
    const { run } = await setup();
    const { result, thrown, fetches } = await run(ARGS, { responses: [OK] });
    expect(thrown).toBeUndefined();
    expect(result).toEqual({ ok: true, result: { id: ID } });
    expect(fetches).toHaveLength(1);
    const call = fetches[0]!;
    expect(call.url).toBe("https://api.resend.com/emails");
    expect(call.method).toBe("POST");
    expect(call.headers.Authorization === `Bearer ${KEY}`).toBe(true);
    expect(call.headers["Content-Type"]).toBe("application/json");
    expect(Object.keys(call.headers).sort()).toEqual(["Authorization", "Content-Type", "User-Agent"]);
    expect(call.headers["User-Agent"]).toBe("vitral-resend");
    expect(JSON.parse(call.body!)).toEqual({
      from: "Acme <hello@example.com>",
      to: ["ada@example.com"],
      subject: "Welcome",
      html: "<p>Hello</p>",
    });
    // The key is a header, never part of the body.
    expect(call.body!.includes(KEY)).toBe(false);
  });

  test("sets no Idempotency-Key itself: the engine adds <jobKey>:<n>", async () => {
    const { run } = await setup();
    const { fetches } = await run(ARGS, { responses: [OK] });
    expect(Object.keys(fetches[0]!.headers).map((h) => h.toLowerCase())).not.toContain("idempotency-key");
  });

  test("a caller's idempotencyKey becomes the header", async () => {
    const { run } = await setup();
    const { fetches } = await run({ ...ARGS, idempotencyKey: "welcome/ada-1" }, { responses: [OK] });
    expect(fetches[0]!.headers["Idempotency-Key"]).toBe("welcome/ada-1");
    expect(fetches[0]!.body!.includes("welcome/ada-1")).toBe(false);
  });

  test("every optional field reaches Resend under its API name", async () => {
    const { run } = await setup();
    const { fetches } = await run(
      {
        ...ARGS,
        to: ["a@example.com", "b@example.com"],
        text: "Hello",
        cc: "c@example.com",
        bcc: ["d@example.com"],
        replyTo: "support@example.com",
        headers: { "X-Entity-Ref-ID": "123" },
        tags: [{ name: "category", value: "welcome" }],
      },
      { responses: [OK] },
    );
    expect(JSON.parse(fetches[0]!.body!)).toEqual({
      from: "Acme <hello@example.com>",
      to: ["a@example.com", "b@example.com"],
      subject: "Welcome",
      html: "<p>Hello</p>",
      text: "Hello",
      cc: ["c@example.com"],
      bcc: ["d@example.com"],
      reply_to: ["support@example.com"],
      headers: { "X-Entity-Ref-ID": "123" },
      tags: [{ name: "category", value: "welcome" }],
    });
  });

  test("text alone is enough", async () => {
    const { run } = await setup();
    const { result, fetches } = await run({ requestId: "r", from: "a@example.com", to: "b@example.com", subject: "s", text: "t" }, { responses: [OK] });
    expect((result as { ok: boolean }).ok).toBe(true);
    expect(Object.keys(JSON.parse(fetches[0]!.body!)).sort()).toEqual(["from", "subject", "text", "to"]);
  });

  test("reports to the bound hook with { requestId, operation, ok, result }", async () => {
    const { run } = await setup();
    const { hookCalls, result } = await run(ARGS, { responses: [OK] });
    expect(hookCalls).toEqual([{ name: HOOK, args: { requestId: "req_1", operation: "sendEmail", ok: true, result: { id: ID } } }]);
    expect(Object.keys(hookCalls[0]!.args)).not.toContain("error");
    expect(leaks([hookCalls, result])).toBe(false);
  });

  test("with no hook bound the action still sends and calls nothing else", async () => {
    const { run } = await setup({ hooks: null });
    const { hookCalls, result, thrown, fetches } = await run(ARGS, { responses: [OK] });
    expect(thrown).toBeUndefined();
    expect(fetches).toHaveLength(1);
    expect(hookCalls).toEqual([]);
    expect(result).toEqual({ ok: true, result: { id: ID } });
  });

  test("a hook that fails fails the action (the job retries the step, not the send)", async () => {
    const { run } = await setup();
    const { thrown } = await run(ARGS, { responses: [OK], hookFails: true });
    expect(thrown?.message).toBe("hook failed");
  });

  test("a 2xx without an id is reported, not trusted", async () => {
    const { run } = await setup();
    const { result, hookCalls } = await run(ARGS, { responses: [{ status: 200, body: "{}" }] });
    expect(result).toEqual({ ok: false, error: { status: 200, code: "unexpected_response", message: "Resend answered without an email id" } });
    expect(hookCalls[0]!.args.ok).toBe(false);
  });
});

describe("arguments checked before any request", () => {
  const IDEMPOTENCY_ASCII = "idempotencyKey must be printable ASCII without leading or trailing spaces";
  const TAG_MESSAGE = "each tag name and value must be 1 to 256 ASCII letters, digits, underscores or dashes";
  const cases: [string, Record<string, unknown>, string][] = [
    ["neither html nor text", { ...ARGS, html: undefined }, "html or text is required"],
    ["blank html and no text", { ...ARGS, html: "  " }, "html or text is required"],
    ["no recipient", { ...ARGS, to: [] }, "to must have 1 to 50 recipients"],
    ["51 recipients", { ...ARGS, to: Array.from({ length: 51 }, (_, i) => `u${i}@example.com`) }, "to must have 1 to 50 recipients"],
    ["an empty address", { ...ARGS, to: ["a@example.com", " "] }, "to must not hold an empty address"],
    ["an empty from", { ...ARGS, from: "" }, "from must not be empty"],
    ["an empty subject", { ...ARGS, subject: "" }, "subject must not be empty"],
    ["an empty requestId", { ...ARGS, requestId: "" }, "requestId must not be empty"],
    ["an empty idempotencyKey", { ...ARGS, idempotencyKey: "" }, "idempotencyKey must be 1 to 256 characters"],
    ["a 257-character idempotencyKey", { ...ARGS, idempotencyKey: "k".repeat(257) }, "idempotencyKey must be 1 to 256 characters"],
    ["a leading space in idempotencyKey", { ...ARGS, idempotencyKey: " a" }, IDEMPOTENCY_ASCII],
    ["a trailing space in idempotencyKey", { ...ARGS, idempotencyKey: "a " }, IDEMPOTENCY_ASCII],
    ["a non-ASCII idempotencyKey", { ...ARGS, idempotencyKey: "clé" }, IDEMPOTENCY_ASCII],
    ["a control character in idempotencyKey", { ...ARGS, idempotencyKey: "a\r\nX: 1" }, IDEMPOTENCY_ASCII],
    ["a tag name with a space", { ...ARGS, tags: [{ name: "a b", value: "ok" }] }, TAG_MESSAGE],
    ["a tag value with a dot", { ...ARGS, tags: [{ name: "category", value: "a.b" }] }, TAG_MESSAGE],
    ["a non-ASCII tag", { ...ARGS, tags: [{ name: "category", value: "café" }] }, TAG_MESSAGE],
    ["an empty tag value", { ...ARGS, tags: [{ name: "category", value: "" }] }, TAG_MESSAGE],
    ["a 257-character tag name", { ...ARGS, tags: [{ name: "n".repeat(257), value: "ok" }] }, TAG_MESSAGE],
  ];
  for (const [name, args, message] of cases) {
    test(`${name} is ok:false, status 0, nothing sent`, async () => {
      const { run } = await setup();
      const { result, thrown, fetches, hookCalls } = await run(args);
      expect(thrown).toBeUndefined();
      expect(fetches).toEqual([]);
      expect(result).toEqual({ ok: false, error: { status: 0, code: "invalid_request", message } });
      expect(hookCalls).toEqual([{ name: HOOK, args: { requestId: args.requestId, operation: "sendEmail", ok: false, error: { status: 0, code: "invalid_request", message } } }]);
    });
  }

  test("50 recipients and a 256-character idempotencyKey are accepted", async () => {
    const { run } = await setup();
    const to = Array.from({ length: 50 }, (_, i) => `u${i}@example.com`);
    const { result, fetches } = await run({ ...ARGS, to, idempotencyKey: "k".repeat(256) }, { responses: [OK] });
    expect((result as { ok: boolean }).ok).toBe(true);
    expect(JSON.parse(fetches[0]!.body!).to).toHaveLength(50);
  });

  const OPTIONAL = ["html", "text", "cc", "bcc", "replyTo", "headers", "tags", "idempotencyKey"];

  test("a null optional argument counts as absent: no throw, no null in the body, no Idempotency-Key header", async () => {
    for (const name of OPTIONAL) {
      const { run } = await setup();
      const args = { ...ARGS, text: "plain", [name]: null };
      const { result, thrown, fetches, hookCalls } = await run(args, { responses: [OK] });
      expect(thrown).toBeUndefined();
      expect((result as { ok: boolean }).ok).toBe(true);
      expect(fetches).toHaveLength(1);
      const body = JSON.parse(fetches[0]!.body!) as Record<string, unknown>;
      expect(Object.values(body)).not.toContain(null);
      expect(Object.keys(body)).not.toContain(name === "replyTo" ? "reply_to" : name);
      expect(Object.keys(fetches[0]!.headers)).not.toContain("Idempotency-Key");
      expect(hookCalls).toHaveLength(1);
    }
  });

  test("empty cc, bcc and replyTo lists are left out of the body, not sent as []", async () => {
    const { run } = await setup();
    const { result, fetches } = await run({ ...ARGS, cc: [], bcc: [], replyTo: [] }, { responses: [OK] });
    expect((result as { ok: boolean }).ok).toBe(true);
    expect(JSON.parse(fetches[0]!.body!)).toEqual({ from: ARGS.from, to: [ARGS.to], subject: ARGS.subject, html: ARGS.html });
  });

  test("every optional argument null at once sends the required ones only", async () => {
    const { run } = await setup();
    // Every optional one except html, which this body needs (html or text is required).
    const nulls = Object.fromEntries(OPTIONAL.filter((name) => name !== "html").map((name) => [name, null]));
    const { result, thrown, fetches } = await run({ ...ARGS, ...nulls }, { responses: [OK] });
    expect(thrown).toBeUndefined();
    expect((result as { ok: boolean }).ok).toBe(true);
    expect(JSON.parse(fetches[0]!.body!)).toEqual({ from: ARGS.from, to: [ARGS.to], subject: ARGS.subject, html: ARGS.html });
  });

  test("html null and text null is the usual invalid_request, not a crash", async () => {
    const { run } = await setup();
    const { result, thrown, fetches, hookCalls } = await run({ ...ARGS, html: null, text: null, idempotencyKey: null });
    expect(thrown).toBeUndefined();
    expect(fetches).toEqual([]);
    const error = { status: 0, code: "invalid_request", message: "html or text is required" };
    expect(result).toEqual({ ok: false, error });
    expect(hookCalls).toEqual([{ name: HOOK, args: { requestId: "req_1", operation: "sendEmail", ok: false, error } }]);
  });

  test("a bad value still fails next to a null one", async () => {
    const { run } = await setup();
    const { result, thrown, fetches } = await run({ ...ARGS, idempotencyKey: null, tags: [{ name: "a b", value: "x" }] });
    expect(thrown).toBeUndefined();
    expect(fetches).toEqual([]);
    expect((result as { error: { code: string } }).error.code).toBe("invalid_request");
  });

  test("tags of letters, digits, underscores and dashes up to 256 characters, and a key with inner spaces, are accepted", async () => {
    const { run } = await setup();
    const tags = [{ name: "n".repeat(256), value: "A-z_09" }];
    const { result, fetches } = await run({ ...ARGS, tags, idempotencyKey: "welcome 1: ada" }, { responses: [OK] });
    expect((result as { ok: boolean }).ok).toBe(true);
    expect(JSON.parse(fetches[0]!.body!).tags).toEqual(tags);
    expect(fetches[0]!.headers["Idempotency-Key"]).toBe("welcome 1: ada");
  });
});

describe("the API key", () => {
  test("is read at call time, not when the module loads", async () => {
    const { run, env } = await setup({ env: { RESEND_API_KEY: undefined } });
    const missing = await run(ARGS);
    expect((missing.result as { ok: boolean }).ok).toBe(false);
    env.RESEND_API_KEY = KEY;
    const set = await run(ARGS, { responses: [OK] });
    expect((set.result as { ok: boolean }).ok).toBe(true);
    expect(set.fetches[0]!.headers.Authorization === `Bearer ${KEY}`).toBe(true);
  });

  test("a missing key is ok:false with a clear message, and nothing is sent or thrown", async () => {
    for (const value of [undefined, ""]) {
      const { run } = await setup({ env: { RESEND_API_KEY: value } });
      const { result, thrown, fetches, hookCalls } = await run(ARGS, { attempt: 0 });
      expect(thrown).toBeUndefined();
      expect(fetches).toEqual([]);
      expect(result).toEqual({
        ok: false,
        error: { status: 0, code: "api_key_not_set", message: "RESEND_API_KEY is not set (vitral env set RESEND_API_KEY)" },
      });
      expect(hookCalls).toHaveLength(1);
      expect(hookCalls[0]!.args.ok).toBe(false);
    }
  });

  test("a key that cannot be a header value is refused without echoing it", async () => {
    const bad = `${KEY}\r\nX-Evil: 1`;
    const { run } = await setup({ env: { RESEND_API_KEY: bad } });
    const { result, fetches, hookCalls } = await run(ARGS);
    expect(fetches).toEqual([]);
    expect((result as { error: { code: string } }).error.code).toBe("api_key_not_header_safe");
    expect(leaks([result, hookCalls])).toBe(false);
  });

  test("an error message that echoes the key is scrubbed", async () => {
    const { run } = await setup();
    const body = JSON.stringify({ statusCode: 401, name: "restricted_api_key", message: `The key ${KEY} is restricted` });
    const { result, hookCalls } = await run(ARGS, { responses: [{ status: 401, body }] });
    expect(result).toEqual({ ok: false, error: { status: 401, code: "restricted_api_key", message: "The key [redacted] is restricted" } });
    expect(leaks([result, hookCalls])).toBe(false);
  });

  test("the key is in no result, hook payload or thrown message, for any outcome", async () => {
    const outcomes: (FakeResponse | Error)[] = [
      OK,
      { status: 422, body: JSON.stringify({ statusCode: 422, name: "validation_error", message: `bad ${KEY}` }) },
      { status: 429, body: JSON.stringify({ statusCode: 429, name: "rate_limit_exceeded", message: `slow ${KEY}` }) },
      { status: 500, body: `oops ${KEY}` },
      new Error(`connect failed with Authorization: Bearer ${KEY}`),
    ];
    for (const attempt of [0, 3]) {
      for (const outcome of outcomes) {
        const { run } = await setup();
        const { result, thrown, hookCalls } = await run(ARGS, { responses: [outcome], attempt });
        expect(leaks([result, hookCalls, thrown ?? null])).toBe(false);
      }
    }
  });
});

describe("errors", () => {
  test("a 4xx other than 429 is ok:false through the hook, with no throw and no retry", async () => {
    for (const status of [400, 401, 403, 404, 409, 422]) {
      const { run } = await setup();
      const body = JSON.stringify({ statusCode: status, name: "validation_error", message: "The `from` address is not allowed" });
      const { result, thrown, fetches, hookCalls } = await run(ARGS, { responses: [{ status, body }] });
      expect(thrown).toBeUndefined();
      expect(fetches).toHaveLength(1);
      const error = { status, code: "validation_error", message: "The `from` address is not allowed" };
      expect(result).toEqual({ ok: false, error });
      expect(hookCalls).toEqual([{ name: HOOK, args: { requestId: "req_1", operation: "sendEmail", ok: false, error } }]);
      expect(Object.keys(hookCalls[0]!.args)).not.toContain("result");
    }
  });

  test("a 4xx with a body that is not JSON gets a generic message, not the body", async () => {
    const { run } = await setup();
    const { result } = await run(ARGS, { responses: [{ status: 400, body: "<html>Bad Request</html>" }] });
    expect(result).toEqual({ ok: false, error: { status: 400, message: "Resend answered HTTP 400" } });
  });

  test("a 4xx whose body was too large to read", async () => {
    const { run } = await setup();
    const { result } = await run(ARGS, { responses: [{ status: 400, body: "", bodyTooLarge: true }] });
    expect(result).toEqual({ ok: false, error: { status: 400, message: "the response was too large to read" } });
  });

  test("a long message is cut", async () => {
    const { run } = await setup();
    const body = JSON.stringify({ statusCode: 422, name: "validation_error", message: "x".repeat(2000) });
    const { result } = await run(ARGS, { responses: [{ status: 422, body }] });
    const message = (result as { error: { message: string } }).error.message;
    expect(message.length).toBe(501);
  });

  const transient: [string, FakeResponse | Error][] = [
    ["429", { status: 429, body: JSON.stringify({ statusCode: 429, name: "rate_limit_exceeded", message: "Too many requests" }) }],
    ["500", { status: 500, body: JSON.stringify({ statusCode: 500, name: "internal_server_error", message: "Something went wrong" }) }],
    ["503 with an HTML body", { status: 503, body: "<html>unavailable</html>" }],
    ["a network failure", new Error("error sending request for url (https://api.resend.com/emails)")],
  ];
  for (const [name, outcome] of transient) {
    test(`${name} throws on attempts 0 to 2, so the job retries, and tells the hook nothing`, async () => {
      for (const attempt of [0, 1, 2]) {
        const { run } = await setup();
        const { thrown, result, hookCalls, fetches } = await run(ARGS, { responses: [outcome], attempt });
        expect(thrown?.message.startsWith("resend:sendEmail: transient failure (HTTP ")).toBe(true);
        expect(result).toBeUndefined();
        expect(hookCalls).toEqual([]);
        expect(fetches).toHaveLength(1);
      }
    });

    test(`${name} on the last attempt returns normally and reports retries_exhausted when a hook is bound`, async () => {
      const { run } = await setup();
      const { thrown, result, hookCalls, fetches } = await run(ARGS, { responses: [outcome], attempt: LAST_ATTEMPT });
      expect(thrown).toBeUndefined();
      expect(fetches).toHaveLength(1);
      const status = outcome instanceof Error ? 0 : outcome.status;
      const message = outcome instanceof Error ? outcome.message : outcome.body.startsWith("{") ? (JSON.parse(outcome.body) as { message: string }).message : `Resend answered HTTP ${status}`;
      const error = { status, code: "retries_exhausted", message };
      expect(result).toEqual({ ok: false, error });
      expect(hookCalls).toEqual([{ name: HOOK, args: { requestId: "req_1", operation: "sendEmail", ok: false, error } }]);
      expect(Object.keys(hookCalls[0]!.args)).not.toContain("result");
    });

    test(`${name} on the last attempt with no hook still throws, so the job ends up failed`, async () => {
      const { run } = await setup({ hooks: null });
      const { thrown, hookCalls } = await run(ARGS, { responses: [outcome], attempt: LAST_ATTEMPT });
      expect(thrown).toBeDefined();
      expect(hookCalls).toEqual([]);
    });
  }

  test("a 409 from the idempotency key is permanent (the engine would replay the stored 409): ok:false, no throw", async () => {
    for (const name of ["concurrent_idempotent_requests", "invalid_idempotent_request"]) {
      const { run } = await setup();
      const body = JSON.stringify({ statusCode: 409, name, message: "idempotency conflict" });
      const { result, thrown, fetches } = await run({ ...ARGS, idempotencyKey: "welcome-1" }, { responses: [{ status: 409, body }], attempt: 0 });
      expect(thrown).toBeUndefined();
      expect(fetches).toHaveLength(1);
      expect(result).toEqual({ ok: false, error: { status: 409, code: name, message: "idempotency conflict" } });
    }
  });

  test("the last attempt is the one before the engine fails the job (JOB_FAIL_AT in src/limits.rs)", () => {
    const limits = readFileSync(new URL("../../../src/limits.rs", import.meta.url), "utf8");
    const failAt = limits.match(/^pub const JOB_FAIL_AT: i32 = (\d+);/m);
    expect(failAt?.[1]).toBe("4");
    expect(LAST_ATTEMPT).toBe(Number(failAt![1]) - 1);
    expect(LAST_ATTEMPT).toBe(3);
  });

  test("the thrown message carries the status and Resend's code and message, nothing of the request", async () => {
    const { run } = await setup();
    const body = JSON.stringify({ statusCode: 429, name: "rate_limit_exceeded", message: "Too many requests" });
    const { thrown } = await run({ ...ARGS, html: "<p>secret body text</p>" }, { responses: [{ status: 429, body }] });
    expect(thrown?.message).toBe("resend:sendEmail: transient failure (HTTP 429 rate_limit_exceeded): Too many requests");
  });
});

describe("the bundle", () => {
  test("the CLI bundles server.ts, with the action and lib files it imports, as the app's own unit", async () => {
    const bundle = await bundleEntry(SERVER, PACKAGE_DIR, "resend: ", JSON.stringify({ hooks: { onResult: HOOK } }));
    expect(bundle.js).toContain('"resend:sendEmail"');
    expect(bundle.js).toContain(`"${HOOK}"`);
    // The relative imports were followed: the action's own code and every lib file are in it.
    expect(bundle.js).toContain("https://api.resend.com");
    expect(bundle.js).toContain("transient failure");
    // (lib/types.ts is only imported with `import type`: erased, so not a bundle input.)
    expect(bundle.inputs.map((path) => path.slice(PACKAGE_DIR.length)).sort()).toEqual(SOURCES.filter((file) => file !== "lib/types.ts").sort());
    // esbuild leaves a `// <define:__VITRAL_OPTIONS__>` comment; no code reads the identifier.
    expect(bundle.js.replace(/^\s*\/\/.*$/gm, "")).not.toContain("__VITRAL_OPTIONS__");
    expect(bundle.js).not.toMatch(/^\s*(import|export)\b/m);
    expect(bundle.js).not.toMatch(/\brequire\(/);
  });

  test("without options nothing is bound", async () => {
    const bundle = await bundleEntry(SERVER, PACKAGE_DIR, "resend: ", "{}");
    expect(bundle.js).not.toContain(HOOK);
  });

  test("the sources hold no key-shaped literal, no other host, no logging", () => {
    const all = SOURCES.map((file) => read(file)).join("\n");
    expect(all).not.toMatch(/re_[A-Za-z0-9]{8,}/);
    expect([...all.matchAll(/https?:\/\/[^\s"'`)]+/g)].map((m) => m[0]).filter((u) => !u.startsWith("https://api.resend.com"))).toEqual([]);
    expect(all).not.toMatch(/\bconsole\./);
    expect(all).toContain("process.env.RESEND_API_KEY");
    // Read inside a function, never at module top level.
    expect(all).not.toMatch(/^(const|let|var)[^\n]*process\.env/m);
  });
});

describe("manifest", () => {
  test("names the package and its version", () => {
    expect(manifest.name).toBe("resend");
    expect(manifest.package).toBe(pkg.name);
    expect(manifest.version).toBe(pkg.version);
    expect(manifest.mode).toBe("library");
    expect(manifest.schemaVersion).toBe(1);
    expect(manifest.engine).toEqual({ requires: ["components-v1"] });
    expect(manifest.tables).toEqual({});
  });

  test("declares the key as a secret, not required (a deploy without it still loads)", () => {
    expect(manifest.env).toEqual([{ name: "RESEND_API_KEY", secret: true }]);
  });

  test("declares one optional internalMutation hook, onResult, with the args the action sends", () => {
    expect(manifest.hooks).toEqual([
      {
        name: "onResult",
        kind: "internalMutation",
        optional: true,
        args: { requestId: "string", operation: "string", ok: "boolean", result: "any?", error: "any?" },
      },
    ]);
  });

  test("the functions the action files register are exactly the namespace's one action", () => {
    const sources = SOURCES.map((file) => read(file)).join("\n");
    const registered = [...sources.matchAll(/^(?:query|mutation|action|internalQuery|internalMutation|internalAction)\("([^"]+)"/gm)].map((m) => m[1]);
    expect(registered).toEqual(["resend:sendEmail"]);
    expect(sources).not.toMatch(/^\s*(defineTable|index|httpAction|cronJobs|migration|searchIndex|vectorIndex)\(/m);
    expect(manifest.legacyNames).toBeUndefined();
  });

  test("one file per action, named after it in kebab case; server.ts imports exactly those", () => {
    expect(ACTION_FILES).toEqual(["send-email.ts"]);
    for (const file of ACTION_FILES) {
      const names = [...read(`actions/${file}`).matchAll(/^internalAction\("resend:([^"]+)"/gm)].map((m) => m[1]!);
      expect(names).toHaveLength(1);
      expect(`${names[0]!.replace(/[A-Z]/g, (c) => `-${c.toLowerCase()}`)}.ts`).toBe(file);
    }
    const imports = [...read("server.ts").matchAll(/^import "([^"]+)";/gm)].map((m) => m[1]);
    expect(imports).toEqual(ACTION_FILES.map((file) => `./actions/${file.replace(/\.ts$/, "")}`));
    // Nothing else runs in server.ts.
    expect(read("server.ts").replace(/^\/\/.*$/gm, "").replace(/^import "[^"]+";$/gm, "").trim()).toBe("");
  });

  test("the action reports the operation under its action name", () => {
    expect(read("actions/send-email.ts")).toContain('resendFinish(ctx, args.requestId, "sendEmail", sent)');
  });

  test("the app sends exactly the keys the hook declares", () => {
    const source = read("lib/report.ts");
    const declared = Object.keys((manifest.hooks as { args: Record<string, string> }[])[0]!.args).sort();
    expect(declared).toEqual(["error", "ok", "operation", "requestId", "result"]);
    const payload = source.match(/const payload[^\n]*\{ ([^}]*) \}/)?.[1] ?? "";
    expect(payload.split(",").map((s) => s.trim().split(":")[0]).sort()).toEqual(["ok", "operation", "requestId"]);
    expect(source).toContain("payload.result = ");
    expect(source).toContain("payload.error = ");
  });
});

describe("package", () => {
  test("is private, 0.0.0, MIT, and ships the descriptor, its types, the manifest, the server code (server.ts, actions, lib) and the license", () => {
    expect(pkg.name).toBe("@vitral-dev/resend");
    expect(pkg.private).toBe(true);
    expect(pkg.version).toBe("0.0.0");
    expect(pkg.license).toBe("MIT");
    expect(pkg.files).toEqual(["component.js", "component.d.ts", "vitral.component.json", "server.ts", "actions", "lib", "LICENSE", "README.md"]);
    expect(pkg.exports).toEqual({
      "./component": { types: "./component.d.ts", default: "./component.js" },
      "./package.json": "./package.json",
    });
    expect(pkg.peerDependencies).toEqual({ "@vitral-dev/cli": "*" });
    expect(pkg.dependencies).toBeUndefined();
  });

  test("the LICENSE is the members one, byte for byte", () => {
    expect(read("LICENSE")).toBe(readFileSync(`${PACKAGE_DIR}../../components/members/LICENSE`, "utf8"));
  });

  test("component.js points at server.ts and the manifest and accepts only `hooks`", () => {
    const js = read("component.js");
    expect(js).toContain('new URL("./server.ts", import.meta.url)');
    expect(js).toContain('new URL("./vitral.component.json", import.meta.url)');
    expect(js).toContain('optionKeys: ["hooks"]');
  });

  test("the README says it is not published and never tells the reader to install from npm", () => {
    const readme = read("README.md");
    // The only npm install it may mention is the scoped CLI as a complete project-dev command.
    const allowed = /`npm i -D @vitral-dev\/cli`/g;
    const withoutCli = (text: string) => text.replaceAll(allowed, "");
    expect(withoutCli(readme)).not.toMatch(/npm (install|i|add)\b|npx\b|bun add\b|pnpm add\b|yarn add\b/);
    expect(readme).toContain("not published");
    // Prefix removal would let these through; the allowance is the whole backticked command.
    expect(withoutCli("`npm i -D @vitral-dev/cli @vitral-dev/resend`")).toMatch(/npm (install|i|add)\b/);
    expect(withoutCli("`npm i -D @vitral-dev/cli vitral`")).toMatch(/npm (install|i|add)\b/);
    expect(withoutCli("`npm i -D @vitral-dev/cli -g`")).toMatch(/npm (install|i|add)\b/);
    expect(withoutCli("`npm i -D @vitral-dev/client`")).toMatch(/npm (install|i|add)\b/);
  });
});

describe("descriptor", () => {
  test("the CLI reads it, with no options by default", () => {
    const resolved = resolveComponent(resend());
    expect(resolved.name).toBe("resend");
    expect(resolved.package).toBe("@vitral-dev/resend");
    expect(resolved.options).toBeUndefined();
    expect(resend().options).toEqual({});
  });

  test("with the hook bound, the options carry it as the engine reads it", () => {
    const resolved = resolveComponent(resend({ hooks: { onResult: HOOK } }));
    expect(resolved.options).toEqual({ hooks: { onResult: HOOK } });
    expect(defineProject({ components: [resend({ hooks: { onResult: HOOK } })] }).components).toHaveLength(1);
  });

  test("any other option is an error", () => {
    expect(() => resend({ apiKey: "never" } as never)).toThrow('unknown component option "apiKey" (accepted: hooks');
    expect(() => resend({ baseUrl: "https://example.com" } as never)).toThrow("unknown component option");
  });
});
