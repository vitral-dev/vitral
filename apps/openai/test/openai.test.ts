// The OpenAI app without an engine: the CLI bundles server.ts (and the files in actions/ and lib/ it
// imports), the bundle is evaluated with stub globals (what the engine's isolate provides) and each
// action is driven with a fake ctx whose
// `fetch` is a recording mock. No network, no engine, no real key: the keys below are made up
// at run time. The engine-backed test is openai.integration.test.ts.
import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

import { bundleEntry } from "../../../cli/src/bundle.ts";
import { defineComponent, defineProject } from "../../../cli/src/define.ts";
import { resolveComponent } from "../../../cli/src/project.ts";
import { LAST_ATTEMPT } from "../lib/last-attempt.ts";

const PACKAGE_DIR = fileURLToPath(new URL("..", import.meta.url));
const SERVER = `${PACKAGE_DIR}server.ts`;
const text = (file: string): string => readFileSync(`${PACKAGE_DIR}${file}`, "utf8");
const pkg = JSON.parse(text("package.json")) as Record<string, unknown>;
const manifest = JSON.parse(text("vitral.component.json")) as Record<string, any>;

// Fake keys, built at run time. FAKE_KEY has the shape of an OpenAI key (the app also strips
// anything of that shape); PLAIN_KEY does not, so it proves the exact-match removal on its own.
const FAKE_KEY = ["sk", "fake", "for", "unit", "tests"].join("-");
const PLAIN_KEY = ["fake", "plain", "key", "for", "unit", "tests"].join("_");

const HOOK = "ai:onResult";

/** The same descriptor component.js builds, with `@vitral-dev/cli/config` taken from the sources. */
const openai = defineComponent({
  manifest: new URL("../vitral.component.json", import.meta.url),
  entry: new URL("../server.ts", import.meta.url),
  optionKeys: ["hooks"],
});

// ---------------------------------------------------------------------------------------------
// The scene runtime, as far as server.ts uses it.

type Validator = { t: string; [key: string]: unknown };

const V = {
  string: () => ({ t: "string" }),
  number: () => ({ t: "number" }),
  boolean: () => ({ t: "boolean" }),
  int64: () => ({ t: "int64" }),
  any: () => ({ t: "any" }),
  array: (inner: Validator) => ({ t: "array", inner }),
  object: (fields: Record<string, Validator>) => ({ t: "object", fields }),
  optional: (inner: Validator) => ({ t: "optional", inner }),
  union: (...members: Validator[]) => ({ t: "union", members }),
  literal: (value: unknown) => ({ t: "literal", value }),
};

function accepts(validator: any, value: unknown): boolean {
  switch (validator.t) {
    case "string":
      return typeof value === "string";
    case "number":
      return typeof value === "number";
    case "boolean":
      return typeof value === "boolean";
    case "int64":
      return Number.isInteger(value) && Math.abs(value as number) <= Number.MAX_SAFE_INTEGER;
    case "any":
      return true;
    case "array":
      return Array.isArray(value) && value.every((item) => accepts(validator.inner, item));
    case "object":
      return typeof value === "object" && value !== null && argsAccepted(validator.fields, value as Record<string, unknown>);
    case "optional":
      return value === null || value === undefined || accepts(validator.inner, value);
    case "union":
      return validator.members.some((member: Validator) => accepts(member, value));
    case "literal":
      return value === validator.value;
    default:
      throw new Error(`the test runtime has no validator ${validator.t}`);
  }
}

/** The engine's `validate_args`: no unknown field, no missing required one. */
function argsAccepted(schema: Record<string, Validator>, args: Record<string, unknown>): boolean {
  if (Object.keys(args).some((key) => !(key in schema))) return false;
  return Object.entries(schema).every(([key, validator]) => accepts(validator, args[key]));
}

interface Registered {
  args: Record<string, Validator>;
  handler: (ctx: any, args: any) => Promise<unknown>;
}

interface Loaded {
  actions: Map<string, Registered>;
  env: Record<string, string | undefined>;
  logs: string[];
  js: string;
}

/** Bundles server.ts the way the CLI does (options inlined) and evaluates it with stub globals. */
async function load(options: Record<string, unknown> = {}): Promise<Loaded> {
  const bundle = await bundleEntry(SERVER, PACKAGE_DIR, 'component "openai": ', JSON.stringify(options));
  const actions = new Map<string, Registered>();
  const env: Record<string, string | undefined> = {};
  const logs: string[] = [];
  const noop = () => {};
  const console = { log: (...data: unknown[]) => logs.push(data.map(String).join(" ")), info: noop, warn: noop, error: noop, debug: noop };
  new Function("internalAction", "internalMutation", "v", "process", "console", bundle.js)(
    (name: string, def: Registered) => actions.set(name, def),
    noop,
    V,
    { env },
    console,
  );
  return { actions, env, logs, js: bundle.js };
}

const WITH_HOOK = { hooks: { onResult: HOOK } };

// ---------------------------------------------------------------------------------------------
// A fake action ctx.

interface FetchCall {
  url: string;
  method?: string;
  headers: Record<string, string>;
  body?: string;
}

type Reply = { status: number; headers: Record<string, string>; body: string; bodyTooLarge?: boolean } | Error;

function reply(status: number, body: unknown, extra: Partial<Reply> = {}): Reply {
  return { status, headers: { "content-type": "application/json" }, body: typeof body === "string" ? body : JSON.stringify(body), ...extra } as Reply;
}

/** Whether a hook call carries what the manifest says the app sends, and nothing else. */
function fitsManifestHook(args: Record<string, unknown>): boolean {
  const declared = manifest.hooks[0].args as Record<string, string>;
  if (Object.keys(args).some((key) => !(key in declared))) return false;
  return Object.entries(declared).every(([key, type]) => {
    const optional = type.endsWith("?");
    const base = optional ? type.slice(0, -1) : type;
    const value = args[key];
    if (value === undefined || value === null) return optional;
    return base === "any" || typeof value === base;
  });
}

function makeCtx(replies: Reply[], hookError?: Error, attempt = 0) {
  const fetches: FetchCall[] = [];
  const mutations: { name: string; args: Record<string, unknown> }[] = [];
  const queue = [...replies];
  const ctx = {
    attempt,
    auth: null,
    async fetch(url: string, init: Omit<FetchCall, "url"> = { headers: {} }) {
      fetches.push({ url, ...init, headers: { ...init.headers } });
      const next = queue.shift();
      if (next === undefined) throw new Error("the test queued no reply for this fetch");
      if (next instanceof Error) throw next;
      return next;
    },
    async runMutation(name: string, args: Record<string, unknown>) {
      if (!fitsManifestHook(args)) throw new Error(`the hook call does not fit the manifest: ${Object.keys(args)}`);
      mutations.push({ name, args: JSON.parse(JSON.stringify(args)) });
      if (hookError !== undefined) throw hookError;
      return null;
    },
  };
  return { ctx, fetches, mutations };
}

const header = (call: FetchCall, name: string): string | undefined => {
  const found = Object.keys(call.headers).find((key) => key.toLowerCase() === name);
  return found === undefined ? undefined : call.headers[found];
};

/** Everything an app, a log or a stack could see, as one string. */
const everything = (...parts: unknown[]): string => parts.map((part) => (typeof part === "string" ? part : JSON.stringify(part))).join("\n");

async function run(loaded: Loaded, name: string, args: Record<string, unknown>, replies: Reply[], hookError?: Error, attempt = 0) {
  const action = loaded.actions.get(name)!;
  expect(argsAccepted(action.args, args)).toBe(true);
  const fake = makeCtx(replies, hookError, attempt);
  const value = await action.handler(fake.ctx, args);
  return { ...fake, value };
}

// OpenAI-shaped bodies.
const chatBody = (extra: Record<string, unknown> = {}) => ({
  id: "chatcmpl-1",
  object: "chat.completion",
  model: "gpt-fake-2026",
  choices: [{ index: 0, message: { role: "assistant", content: "Hello!" }, finish_reason: "stop" }],
  usage: { prompt_tokens: 11, completion_tokens: 3, total_tokens: 14 },
  ...extra,
});

const float32Base64 = (numbers: number[]): string => Buffer.from(new Float32Array(numbers).buffer).toString("base64");

function embeddingsBody(vectors: number[][], extra: Record<string, unknown> = {}, order?: number[]) {
  const items = vectors.map((vector, index) => ({ object: "embedding", index, embedding: float32Base64(vector) }));
  return {
    object: "list",
    data: order === undefined ? items : order.map((at) => items[at]),
    model: "text-embedding-3-small",
    usage: { prompt_tokens: 7, total_tokens: 7 },
    ...extra,
  };
}

const CHAT_ARGS = { requestId: "req-1", model: "gpt-fake", messages: [{ role: "user", content: "Say hi" }] };
const EMBED_ARGS = { requestId: "req-2", input: ["alpha", "beta"] };

// ---------------------------------------------------------------------------------------------

const SOURCE_FILES = [
  "server.ts",
  "actions/create-chat-completion.ts",
  "actions/create-embedding.ts",
  "lib/base64.ts",
  "lib/errors.ts",
  "lib/http.ts",
  "lib/last-attempt.ts",
  "lib/report.ts",
  "lib/result.ts",
];
/** The code of every source file, without its `//` comment lines. */
const sourceCode = (): string =>
  SOURCE_FILES.map((file) =>
    text(file)
      .split("\n")
      .filter((line) => !line.trimStart().startsWith("//"))
      .join("\n"),
  ).join("\n");

describe("the server entry", () => {
  test("bundles with the CLI's own bundler (relative imports, no bare ones) and registers the two actions", async () => {
    const loaded = await load();
    expect(loaded.js).not.toMatch(/^\s*(import|export)\b/m);
    expect([...loaded.actions.keys()].sort()).toEqual(["openai:createChatCompletion", "openai:createEmbedding"]);
    expect(Object.keys(loaded.actions.get("openai:createChatCompletion")!.args)).toEqual([
      "requestId",
      "model",
      "messages",
      "temperature",
      "maxCompletionTokens",
      "responseFormat",
    ]);
    expect(Object.keys(loaded.actions.get("openai:createEmbedding")!.args)).toEqual(["requestId", "model", "input", "dimensions"]);
  });

  test("server.ts only imports the action files, and every import in the app is relative", () => {
    const imports = (file: string) => [...text(file).matchAll(/^import\s+(?:[^"']*\sfrom\s+)?["']([^"']+)["']/gm)].map((m) => m[1]!);
    expect(imports("server.ts")).toEqual(["./actions/create-chat-completion", "./actions/create-embedding"]);
    for (const file of SOURCE_FILES) for (const path of imports(file)) expect(path.startsWith("./") || path.startsWith("../")).toBe(true);
  });

  test("one file per action, named after it, and nothing declared outside the app's namespace", () => {
    const declared = (file: string) => [...text(file).matchAll(/^const OPERATION = "([^"]+)";/gm)].map((m) => m[1]);
    expect(declared("actions/create-chat-completion.ts")).toEqual(["openai:createChatCompletion"]);
    expect(declared("actions/create-embedding.ts")).toEqual(["openai:createEmbedding"]);
    for (const file of SOURCE_FILES) {
      const calls = [...text(file).matchAll(/^(?:query|mutation|action|internalQuery|internalMutation|internalAction)\(/gm)];
      expect(calls).toHaveLength(file.startsWith("actions/") ? 1 : 0);
    }
    expect(sourceCode()).not.toMatch(/^\s*(defineTable|index|searchIndex|vectorIndex|httpAction|cronJobs|migration)\(/m);
    // The API host is fixed, and no request carries a base URL from the outside.
    const hosts = SOURCE_FILES.flatMap((file) => [...text(file).matchAll(/https?:\/\/[^\s"'`)]+/g)].map((m) => m[0]));
    expect(hosts).toEqual(["https://api.openai.com"]);
  });

  test("reads the key when it is called, not when it loads", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY; // set before the call, after the load
    const first = await run(loaded, "openai:createChatCompletion", CHAT_ARGS, [reply(200, chatBody())]);
    expect(first.fetches).toHaveLength(1);
    delete loaded.env.OPENAI_API_KEY; // gone again
    const second = await run(loaded, "openai:createChatCompletion", CHAT_ARGS, []);
    expect(second.fetches).toHaveLength(0);
    expect(second.mutations[0]!.args.ok).toBe(false);
  });
});

describe("openai:createChatCompletion", () => {
  test("calls the chat completions endpoint and reports the result through the hook", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    const args = {
      ...CHAT_ARGS,
      messages: [
        { role: "developer", content: "Answer in JSON" },
        { role: "user", content: "Say hi" },
      ],
      temperature: 0.2,
      maxCompletionTokens: 50,
      responseFormat: "json_object",
    };
    const { fetches, mutations, value } = await run(loaded, "openai:createChatCompletion", args, [reply(200, chatBody())]);

    expect(fetches).toHaveLength(1);
    const call = fetches[0]!;
    expect(call.url).toBe("https://api.openai.com/v1/chat/completions");
    expect(call.method).toBe("POST");
    expect(header(call, "authorization") === `Bearer ${FAKE_KEY}`).toBe(true);
    expect(header(call, "content-type")).toBe("application/json");
    // Only the two headers the app sets: the engine adds Idempotency-Key itself.
    expect(Object.keys(call.headers).map((k) => k.toLowerCase()).sort()).toEqual(["authorization", "content-type"]);
    expect(JSON.parse(call.body!)).toEqual({
      model: "gpt-fake",
      messages: args.messages,
      temperature: 0.2,
      max_completion_tokens: 50,
      response_format: { type: "json_object" },
    });

    expect(mutations).toStrictEqual([
      {
        name: HOOK,
        args: {
          requestId: "req-1",
          operation: "openai:createChatCompletion",
          ok: true,
          result: {
            content: "Hello!",
            finishReason: "stop",
            model: "gpt-fake-2026",
            usage: { promptTokens: 11, completionTokens: 3, totalTokens: 14 },
          },
        },
      },
    ]);
    expect(value).toBeNull();
    expect(everything(mutations, loaded.logs).includes(FAKE_KEY)).toBe(false);
  });

  test("sends only model and messages when nothing else is given", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    const { fetches } = await run(loaded, "openai:createChatCompletion", CHAT_ARGS, [reply(200, chatBody())]);
    expect(JSON.parse(fetches[0]!.body!)).toEqual({ model: "gpt-fake", messages: CHAT_ARGS.messages });
    const text = await run(loaded, "openai:createChatCompletion", { ...CHAT_ARGS, responseFormat: "text" }, [reply(200, chatBody())]);
    expect(JSON.parse(text.fetches[0]!.body!).response_format).toEqual({ type: "text" });
  });

  test("passes a truncated answer and a refusal through as results, not as errors", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    const cut = await run(loaded, "openai:createChatCompletion", CHAT_ARGS, [
      reply(200, chatBody({ choices: [{ index: 0, message: { role: "assistant", content: "Hel" }, finish_reason: "length" }] })),
    ]);
    expect(cut.mutations[0]!.args).toMatchObject({ ok: true, result: { content: "Hel", finishReason: "length" } });
    const refused = await run(loaded, "openai:createChatCompletion", CHAT_ARGS, [
      reply(200, chatBody({ choices: [{ index: 0, message: { role: "assistant", content: null, refusal: "I can't help with that." }, finish_reason: "stop" }] })),
    ]);
    expect(refused.mutations[0]!.args.result).toEqual({
      content: "",
      finishReason: "stop",
      model: "gpt-fake-2026",
      usage: { promptTokens: 11, completionTokens: 3, totalTokens: 14 },
      refusal: "I can't help with that.",
    });
  });

  test("still runs when no hook is bound, and says nothing to the app", async () => {
    for (const options of [{}, { hooks: {} }, { hooks: { onResult: null } }, { hooks: null }]) {
      const loaded = await load(options);
      loaded.env.OPENAI_API_KEY = FAKE_KEY;
      const { fetches, mutations, value } = await run(loaded, "openai:createChatCompletion", CHAT_ARGS, [reply(200, chatBody())]);
      expect(fetches).toHaveLength(1);
      expect(mutations).toEqual([]);
      expect(value).toBeNull();
    }
  });

  test("an invalid call is reported, not sent", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    const cases: [Record<string, unknown>, string][] = [
      [{ ...CHAT_ARGS, requestId: "" }, "requestId"],
      [{ ...CHAT_ARGS, model: "  " }, "model"],
      [{ ...CHAT_ARGS, messages: [] }, "messages"],
      [{ ...CHAT_ARGS, temperature: 2.5 }, "temperature"],
      [{ ...CHAT_ARGS, temperature: -0.1 }, "temperature"],
      [{ ...CHAT_ARGS, maxCompletionTokens: 0 }, "maxCompletionTokens"],
    ];
    for (const [args, field] of cases) {
      const { fetches, mutations } = await run(loaded, "openai:createChatCompletion", args, []);
      expect(fetches).toHaveLength(0);
      expect(mutations).toHaveLength(1);
      expect(mutations[0]!.args).toMatchObject({ ok: false, operation: "openai:createChatCompletion", error: { status: 0, code: "invalid_args" } });
      expect(JSON.stringify(mutations[0]!.args.error)).toContain(field);
      expect(mutations[0]!.args).not.toHaveProperty("result");
    }
  });

  test("the validators refuse what the app does not take", async () => {
    const { args } = (await load()).actions.get("openai:createChatCompletion")!;
    expect(argsAccepted(args, CHAT_ARGS)).toBe(true);
    expect(argsAccepted(args, { ...CHAT_ARGS, messages: [{ role: "tool", content: "x" }] })).toBe(false);
    expect(argsAccepted(args, { ...CHAT_ARGS, messages: [{ role: "user" }] })).toBe(false);
    expect(argsAccepted(args, { ...CHAT_ARGS, responseFormat: "json_schema" })).toBe(false);
    expect(argsAccepted(args, { ...CHAT_ARGS, stream: true })).toBe(false);
    expect(argsAccepted(args, { ...CHAT_ARGS, maxCompletionTokens: 1.5 })).toBe(false);
    for (const role of ["system", "user", "assistant", "developer"]) {
      expect(argsAccepted(args, { ...CHAT_ARGS, messages: [{ role, content: "x" }] })).toBe(true);
    }
  });
});

describe("the key", () => {
  test("a missing or blank key is reported once, with no request and no retry loop", async () => {
    for (const value of [undefined, "", "   \n"]) {
      const loaded = await load(WITH_HOOK);
      loaded.env.OPENAI_API_KEY = value;
      for (const [name, args] of [
        ["openai:createChatCompletion", CHAT_ARGS],
        ["openai:createEmbedding", EMBED_ARGS],
      ] as const) {
        const { fetches, mutations } = await run(loaded, name, args, []);
        expect(fetches).toHaveLength(0);
        expect(mutations).toStrictEqual([
          {
            name: HOOK,
            args: {
              requestId: args.requestId,
              operation: name,
              ok: false,
              error: { status: 0, code: "missing_api_key", message: "OPENAI_API_KEY is not set (vitral env set OPENAI_API_KEY)" },
            },
          },
        ]);
      }
    }
  });

  test("whitespace around the key (a pasted newline) is not sent", async () => {
    const loaded = await load();
    loaded.env.OPENAI_API_KEY = `  ${FAKE_KEY}\n`;
    const { fetches } = await run(loaded, "openai:createChatCompletion", CHAT_ARGS, [reply(200, chatBody())]);
    expect(header(fetches[0]!, "authorization") === `Bearer ${FAKE_KEY}`).toBe(true);
  });
});

describe("errors", () => {
  test("a 4xx is reported as { status, type, code, message }, without retrying and without `param`", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    const body = { error: { message: "Invalid value for 'model'.", type: "invalid_request_error", code: "model_not_found", param: "model" } };
    for (const status of [400, 403, 404, 422]) {
      const { fetches, mutations } = await run(loaded, "openai:createChatCompletion", CHAT_ARGS, [reply(status, body)]);
      expect(fetches).toHaveLength(1);
      expect(mutations).toStrictEqual([
        {
          name: HOOK,
          args: {
            requestId: "req-1",
            operation: "openai:createChatCompletion",
            ok: false,
            error: { status, type: "invalid_request_error", code: "model_not_found", message: "Invalid value for 'model'." },
          },
        },
      ]);
    }
    expect(loaded.logs.length).toBe(4);
    // The log line has the operation, the request id, the status and the code: no OpenAI text.
    expect(loaded.logs[0]).toBe("openai:createChatCompletion req-1: failed (status 400, model_not_found)");
  });

  test("a 4xx without OpenAI's JSON is reported without echoing the body", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    const { mutations } = await run(loaded, "openai:createChatCompletion", CHAT_ARGS, [reply(400, "<html>bad gateway page</html>")]);
    expect(mutations[0]!.args.error).toStrictEqual({ status: 400, message: "OpenAI answered HTTP 400" });
  });

  test("a 401 never repeats OpenAI's text, which quotes a masked copy of the key", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    const masked = `${FAKE_KEY.slice(0, 7)}********${FAKE_KEY.slice(-4)}`;
    const { fetches, mutations } = await run(loaded, "openai:createChatCompletion", CHAT_ARGS, [
      reply(401, { error: { message: `Incorrect API key provided: ${masked}. You can find your API key at https://platform.openai.com/account/api-keys.`, type: "invalid_request_error", code: "invalid_api_key", param: null } }),
    ]);
    expect(fetches).toHaveLength(1);
    expect(mutations[0]!.args.error).toStrictEqual({
      status: 401,
      type: "invalid_request_error",
      code: "invalid_api_key",
      message: "OpenAI rejected the API key (HTTP 401): check OPENAI_API_KEY",
    });
    const seen = everything(mutations, loaded.logs);
    expect(seen.includes(FAKE_KEY)).toBe(false);
    expect(seen.includes("********")).toBe(false);
  });

  test("the key is removed from any message OpenAI sends, with or without the key's usual shape", async () => {
    for (const key of [FAKE_KEY, PLAIN_KEY]) {
      const loaded = await load(WITH_HOOK);
      loaded.env.OPENAI_API_KEY = key;
      const { mutations } = await run(loaded, "openai:createChatCompletion", CHAT_ARGS, [
        reply(400, { error: { message: `bad request, sent ${key} and again ${key}, partial ${key.slice(0, 12)}`, type: "invalid_request_error", code: null } }),
      ]);
      const error = mutations[0]!.args.error as { message: string };
      expect(error.message.includes(key)).toBe(false);
      expect(error.message).toContain("[redacted]");
      expect(error.message.startsWith("bad request, sent [redacted] and again [redacted]")).toBe(true);
    }
  });

  test("a long message is cut", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    const { mutations } = await run(loaded, "openai:createChatCompletion", CHAT_ARGS, [reply(400, { error: { message: "x".repeat(5000), type: "t", code: "c" } })]);
    const message = (mutations[0]!.args.error as { message: string }).message;
    expect(message.length).toBeLessThanOrEqual(503);
    expect(message.endsWith("...")).toBe(true);
  });

  test("a 429 (rate limit) and every 5xx throw so the job retries; the hook is not called", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    const rate = { error: { message: `Rate limit reached for requests, key ${FAKE_KEY}`, type: "requests", code: "rate_limit_exceeded" } };
    for (const [status, body] of [
      [429, rate],
      [500, { error: { message: "The server had an error", type: "server_error", code: null } }],
      [502, "<html>bad gateway</html>"],
      [503, { error: { message: "Overloaded", type: "server_error", code: null } }],
    ] as const) {
      const fake = makeCtx([reply(status, body)]);
      const error = await loaded.actions.get("openai:createChatCompletion")!.handler(fake.ctx, CHAT_ARGS).then(
        () => undefined,
        (err: Error) => err,
      );
      expect(error).toBeInstanceOf(Error);
      expect(error!.message).toContain(`openai:createChatCompletion: HTTP ${status}`);
      expect(error!.message.includes(FAKE_KEY)).toBe(false);
      expect(fake.fetches).toHaveLength(1);
      expect(fake.mutations).toEqual([]);
    }
    expect(loaded.logs).toEqual([]);
  });

  test("a 429 for lack of quota is a state a retry cannot fix: it is reported", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    for (const body of [
      { error: { message: "You exceeded your current quota, please check your plan and billing details.", type: "insufficient_quota", code: "insufficient_quota" } },
      { error: { message: "You exceeded your current quota.", type: "insufficient_quota", code: null } },
    ]) {
      const { mutations } = await run(loaded, "openai:createEmbedding", EMBED_ARGS, [reply(429, body)]);
      expect(mutations[0]!.args).toMatchObject({ ok: false, error: { status: 429, type: "insufficient_quota" } });
    }
  });

  test("a 2xx over the fetch limit (the engine fails the fetch) is reported at once, not retried as a network error", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    for (const attempt of [0, LAST_ATTEMPT]) {
      const { mutations } = await run(
        loaded,
        "openai:createEmbedding",
        EMBED_ARGS,
        [new Error("fetch response (status 200) exceeds the limit of 1048576 bytes")],
        undefined,
        attempt,
      );
      expect(mutations[0]!.args.error).toStrictEqual({
        status: 200,
        code: "unexpected_response",
        message: "OpenAI's response is over the 1 MiB fetch limit",
      });
    }
  });

  test("a network failure throws, without the key even if the failure text had it", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = PLAIN_KEY;
    const fake = makeCtx([new Error(`error sending request: connection reset (Bearer ${PLAIN_KEY})`)]);
    const error = await loaded.actions.get("openai:createEmbedding")!.handler(fake.ctx, EMBED_ARGS).then(
      () => undefined,
      (err: Error) => err,
    );
    expect(error!.message).toBe("openai:createEmbedding: request failed: error sending request: connection reset (Bearer [redacted])");
    expect(fake.mutations).toEqual([]);
  });

  test("a 2xx that is not what the API documents is reported, not thrown (a retry would replay it)", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    for (const response of [reply(200, "not json"), reply(200, "[]"), reply(200, { choices: [] }), reply(200, chatBody({ choices: [{ message: { content: "x" } }] }))]) {
      const { mutations } = await run(loaded, "openai:createChatCompletion", CHAT_ARGS, [response]);
      expect(mutations[0]!.args).toMatchObject({ ok: false, error: { status: 200, code: "unexpected_response" } });
    }
  });

  test("if the hook's mutation fails the action fails, so the job retries it", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    const boom = new Error("onResult failed");
    const action = loaded.actions.get("openai:createChatCompletion")!;
    const fake = makeCtx([reply(200, chatBody())], boom);
    await expect(action.handler(fake.ctx, CHAT_ARGS)).rejects.toBe(boom);
    expect(fake.fetches).toHaveLength(1);
  });

  test("nothing the app logs or sends carries the key or a header", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    const seen: unknown[] = [];
    for (const response of [reply(200, chatBody()), reply(400, { error: { message: `echo ${FAKE_KEY}`, type: "t", code: "c" } }), reply(401, { error: { message: "no" } })]) {
      const { mutations } = await run(loaded, "openai:createChatCompletion", CHAT_ARGS, [response]);
      seen.push(mutations);
    }
    seen.push(loaded.logs);
    const all = everything(...seen);
    expect(all.includes(FAKE_KEY)).toBe(false);
    expect(/authorization|bearer/i.test(all)).toBe(false);
  });
});

describe("openai:createEmbedding", () => {
  const vectors = [
    [0.5, -0.25, 0.125, 1],
    [-1, 0.75, 0.0625, 0],
  ];

  test("asks for base64 float32 from the default model and returns the vectors in input order", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    const { fetches, mutations } = await run(loaded, "openai:createEmbedding", EMBED_ARGS, [reply(200, embeddingsBody(vectors))]);

    expect(fetches).toHaveLength(1);
    const call = fetches[0]!;
    expect(call.url).toBe("https://api.openai.com/v1/embeddings");
    expect(call.method).toBe("POST");
    expect(header(call, "authorization") === `Bearer ${FAKE_KEY}`).toBe(true);
    expect(Object.keys(call.headers).map((k) => k.toLowerCase()).sort()).toEqual(["authorization", "content-type"]);
    expect(JSON.parse(call.body!)).toEqual({ model: "text-embedding-3-small", input: ["alpha", "beta"], encoding_format: "base64" });

    expect(mutations).toStrictEqual([
      {
        name: HOOK,
        args: {
          requestId: "req-2",
          operation: "openai:createEmbedding",
          ok: true,
          result: { model: "text-embedding-3-small", embeddings: vectors, usage: { promptTokens: 7, totalTokens: 7 } },
        },
      },
    ]);
  });

  test("sends the model and dimensions it was given", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    const { fetches, mutations } = await run(
      loaded,
      "openai:createEmbedding",
      { ...EMBED_ARGS, model: "text-embedding-3-large", dimensions: 4 },
      [reply(200, embeddingsBody(vectors, { model: "text-embedding-3-large" }))],
    );
    expect(JSON.parse(fetches[0]!.body!)).toEqual({ model: "text-embedding-3-large", input: ["alpha", "beta"], encoding_format: "base64", dimensions: 4 });
    expect(mutations[0]!.args.result).toMatchObject({ model: "text-embedding-3-large", embeddings: vectors });
  });

  test("puts the vectors back in input order when OpenAI answers out of order", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    const three = [[1, 2], [3, 4], [5, 6]];
    const { mutations } = await run(loaded, "openai:createEmbedding", { requestId: "r", input: ["a", "b", "c"] }, [reply(200, embeddingsBody(three, {}, [2, 0, 1]))]);
    expect((mutations[0]!.args.result as { embeddings: number[][] }).embeddings).toEqual(three);
  });

  test("decoding gives back each float32 exactly, with fewer digits than the widened double", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    // Hand-picked edges, then random bit patterns (finite ones), both signs, all exponents.
    const values = [0, 1, -1, 0.1, 1 / 3, -2 / 3, 3.4028234663852886e38, -3.4028234663852886e38, 1.1754943508222875e-38, 1e-45, -1e-45, 123456.789, 0.000123456789];
    const bits = new Uint32Array(2000);
    for (let i = 0; i < bits.length; i++) bits[i] = (Math.random() * 2 ** 32) >>> 0;
    for (const float of new Float32Array(bits.buffer)) if (Number.isFinite(float)) values.push(float);
    const expected = Array.from(new Float32Array(values));
    const { mutations } = await run(loaded, "openai:createEmbedding", { requestId: "r", input: ["x"] }, [reply(200, embeddingsBody([values]))]);
    const decoded = (mutations[0]!.args.result as { embeddings: number[][] }).embeddings[0]!;
    expect(decoded).toHaveLength(expected.length);
    for (let i = 0; i < expected.length; i++) {
      if (Math.fround(decoded[i]!) !== expected[i]) throw new Error(`float ${i}: ${expected[i]} came back as ${decoded[i]}`);
      // At most 9 significant digits (the widened double needs up to 17).
      const mantissa = decoded[i]!.toExponential().split("e")[0]!.replace(/[-.]/g, "");
      if (mantissa.length > 9) throw new Error(`float ${i}: ${decoded[i]} has too many digits`);
    }
  });

  test("an input that is not accepted is reported, not sent", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    const many = (n: number) => Array.from({ length: n }, (_, i) => `text ${i}`);
    const cases: [Record<string, unknown>, string][] = [
      [{ requestId: "", input: ["a"] }, "requestId"],
      [{ requestId: "r", input: [] }, "at least one"],
      [{ requestId: "r", input: ["a", ""] }, "empty"],
      [{ requestId: "r", input: ["a"], model: " " }, "model"],
      [{ requestId: "r", input: ["a"], dimensions: 0 }, "dimensions"],
      [{ requestId: "r", input: ["a"], dimensions: 3073 }, "dimensions"],
      [{ requestId: "r", input: many(65) }, "at most 64"],
      // 3-large answers 3072 numbers per text: 33 would be 101 376 numbers, over the 98 304 budget.
      [{ requestId: "r", input: many(33), model: "text-embedding-3-large" }, "per call"],
      // A model the app does not know is assumed to be as wide as the widest.
      [{ requestId: "r", input: many(33), model: "some-future-model" }, "per call"],
      // Asking for 1536 numbers of 3-large, 65 times, is over the count; 64 x 2048 is over the budget.
      [{ requestId: "r", input: many(64), dimensions: 2048 }, "per call"],
    ];
    for (const [args, needle] of cases) {
      const { fetches, mutations } = await run(loaded, "openai:createEmbedding", args, []);
      expect(fetches).toHaveLength(0);
      expect(mutations).toHaveLength(1);
      expect(mutations[0]!.args).toMatchObject({ ok: false, error: { status: 0, code: "invalid_args" } });
      expect(JSON.stringify(mutations[0]!.args.error)).toContain(needle);
    }
  });

  test("the budget lets through 64 texts at 1536 numbers and 32 at 3072, and reaches the API", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    const many = (n: number) => Array.from({ length: n }, (_, i) => `text ${i}`);
    const allowed: Record<string, unknown>[] = [
      { requestId: "r", input: many(64) }, // text-embedding-3-small: 1536
      { requestId: "r", input: many(64), model: "text-embedding-ada-002" },
      { requestId: "r", input: many(32), model: "text-embedding-3-large" }, // 3072
      { requestId: "r", input: many(64), model: "text-embedding-3-large", dimensions: 1536 },
      { requestId: "r", input: many(64), dimensions: 256 },
      { requestId: "r", input: many(1), model: "some-future-model" },
    ];
    for (const args of allowed) {
      const { fetches } = await run(loaded, "openai:createEmbedding", args, [reply(400, { error: { message: "stop here", type: "t", code: "c" } })]);
      expect(fetches).toHaveLength(1);
    }
  });

  test("a response that does not match the request is reported", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    const good = embeddingsBody(vectors);
    const items = good.data;
    const bad: unknown[] = [
      { ...good, data: [items[0]] }, // one embedding for two texts
      { ...good, data: [items[0], items[0]] }, // repeated index
      { ...good, data: [items[0], { ...items[1], index: 2 }] }, // out of range
      { ...good, data: [items[0], { ...items[1], index: undefined }] },
      { ...good, data: [items[0], { ...items[1], embedding: [0.1, 0.2, 0.3, 0.4] }] }, // floats, not base64
      { ...good, data: [items[0], { ...items[1], embedding: "not base64!" }] },
      { ...good, data: [items[0], { ...items[1], embedding: float32Base64([1, 2, 3]) }] }, // another width
      { ...good, data: [items[0], { ...items[1], embedding: items[1]!.embedding.slice(0, -4) }] }, // truncated
      { ...good, data: [items[0], { ...items[1], embedding: float32Base64([NaN, 1, 2, 3]) }] },
      { ...good, data: undefined },
    ];
    for (const body of bad) {
      const { mutations } = await run(loaded, "openai:createEmbedding", EMBED_ARGS, [reply(200, body as object)]);
      expect(mutations[0]!.args).toMatchObject({ ok: false, error: { status: 200, code: "unexpected_response" } });
      expect(mutations[0]!.args).not.toHaveProperty("result");
    }
    // The width must be the one asked for.
    const wrong = await run(loaded, "openai:createEmbedding", { ...EMBED_ARGS, dimensions: 8 }, [reply(200, good)]);
    expect(wrong.mutations[0]!.args).toMatchObject({ ok: false, error: { code: "unexpected_response" } });
  });

  test("base64 is decoded by hand: padding of every length, and nothing else", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    // 4 bytes per float: the base64 of 1, 2 and 3 floats ends in "==", "=" and "" in turn.
    for (const width of [1, 2, 3, 4, 5, 6, 7]) {
      const vector = Array.from({ length: width }, (_, i) => i + 0.5);
      const { mutations } = await run(loaded, "openai:createEmbedding", { requestId: "r", input: ["a"] }, [reply(200, embeddingsBody([vector]))]);
      expect((mutations[0]!.args.result as { embeddings: number[][] }).embeddings[0]).toEqual(vector);
    }
  });

  test("the largest batch the budget allows stays far under the 1 MiB fetch limit, and floats as JSON would not", () => {
    const MAX_FLOATS = 64 * 1536;
    const numbers = Array.from({ length: MAX_FLOATS }, () => (Math.random() - 0.5) * 0.1);
    const per = 1536;
    const perText = (i: number) => numbers.slice(i * per, (i + 1) * per);
    const base64 = JSON.stringify(embeddingsBody(Array.from({ length: 64 }, (_, i) => perText(i))));
    const MIB = 1024 * 1024;
    expect(Buffer.byteLength(base64)).toBeLessThan(MIB / 1.9); // half the cap, with the JSON around it
    // The same numbers as float32 printed with the 9 digits that identify them: the best case of
    // a float array. Over the cap already, before whatever digits OpenAI really prints.
    const asFloats = JSON.stringify({ data: numbers.map((n) => ({ embedding: Number(Math.fround(n).toPrecision(9)) })) });
    expect(Buffer.byteLength(asFloats)).toBeGreaterThan(MIB);
    // And the hook's arguments: the decoded numbers, 9 digits each.
    const hookArgs = JSON.stringify(numbers.map((n) => Number(Math.fround(n).toPrecision(9))));
    expect(Buffer.byteLength(hookArgs)).toBeLessThan(1.6 * MIB);
  });
});

describe("manifest and package", () => {
  test("the manifest names the package, the key as a secret and one optional hook", () => {
    expect(manifest.name).toBe("openai");
    expect(manifest.package).toBe(pkg.name);
    expect(manifest.version).toBe(pkg.version);
    expect(manifest.mode).toBe("library");
    expect(manifest.schemaVersion).toBe(1);
    expect(manifest.engine).toEqual({ requires: ["components-v1"] });
    expect(manifest.tables).toEqual({});
    expect(manifest.legacyNames).toEqual([]);
    expect(manifest.conflicts).toEqual([]);
    // Not `required`: a deploy must not be blocked on a key that `vitral env set` can only add once
    // the engine runs; a missing key is reported by the action.
    expect(manifest.env).toEqual([{ name: "OPENAI_API_KEY", secret: true }]);
    expect(manifest.hooks).toEqual([
      {
        name: "onResult",
        kind: "internalMutation",
        optional: true,
        args: { requestId: "string", operation: "string", ok: "boolean", result: "any?", error: "any?" },
      },
    ]);
  });

  test("the key is read from the declared variable only", () => {
    const code = sourceCode();
    expect([...code.matchAll(/process\.env\b[^;\n]*/g)].map((m) => m[0])).toEqual(["process.env[KEY_NAME]"]);
    expect(text("lib/http.ts")).toContain('export const KEY_NAME = "OPENAI_API_KEY";');
    // Never at the top level of a module: read inside a function, at call time.
    expect(code).not.toMatch(/^(const|let|var) \w+ = [^;]*process\.env/m);
    expect(code).not.toMatch(/console\.\w+\([^)]*(headers|authorization|key)\b/i);
  });

  test("the package is private, 0.0.0, MIT, and ships exactly its files", () => {
    expect(pkg.private).toBe(true);
    expect(pkg.version).toBe("0.0.0");
    expect(pkg.license).toBe("MIT");
    expect(pkg.name).toBe("@vitral-dev/openai");
    expect(pkg.files).toEqual(["component.js", "component.d.ts", "vitral.component.json", "server.ts", "actions", "lib", "LICENSE", "README.md"]);
    expect((pkg.repository as { directory: string }).directory).toBe("apps/openai");
    expect(pkg.exports).toEqual({
      "./component": { types: "./component.d.ts", default: "./component.js" },
      "./package.json": "./package.json",
    });
    expect(pkg.peerDependencies).toEqual({ "@vitral-dev/cli": "*" });
    expect(text("LICENSE")).toBe(readFileSync(`${PACKAGE_DIR}../../components/members/LICENSE`, "utf8"));
  });

  test("component.js (the descriptor) points at the server entry and the manifest and accepts only `hooks`", () => {
    const js = text("component.js");
    expect(js).toContain('new URL("./server.ts", import.meta.url)');
    expect(js).toContain('new URL("./vitral.component.json", import.meta.url)');
    expect(js).toContain('optionKeys: ["hooks"]');
  });

  test("the CLI reads it, with and without the hook", () => {
    const plain = resolveComponent(openai());
    expect(plain.name).toBe("openai");
    expect(plain.package).toBe("@vitral-dev/openai");
    expect(plain.options).toBeUndefined();
    expect(plain.optionsJson).toBe("{}");

    const bound = resolveComponent(openai({ hooks: { onResult: HOOK } }));
    expect(bound.options).toEqual({ hooks: { onResult: HOOK } });
    expect(bound.optionsJson).toBe(`{"hooks":{"onResult":"${HOOK}"}}`);
    expect(bound.entry).toBe(SERVER);
    expect(defineProject({ components: [openai({ hooks: { onResult: HOOK } })] }).components).toHaveLength(1);
  });

  test("any other option is an error: the key in particular is not an option", () => {
    expect(() => openai({ apiKey: "x" } as never)).toThrow('unknown component option "apiKey" (accepted: hooks');
    expect(() => openai({ hooks: {}, baseUrl: "https://example.test" } as never)).toThrow('unknown component option "baseUrl"');
  });

  test("the hook name the CLI inlines is the one the action calls", async () => {
    const loaded = await load({ hooks: { onResult: "billing:onAiResult" } });
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    const { mutations } = await run(loaded, "openai:createChatCompletion", CHAT_ARGS, [reply(200, chatBody())]);
    expect(mutations.map((m) => m.name)).toEqual(["billing:onAiResult"]);
  });
});

describe("the last attempt of the job", () => {
  const LIMITS_RS = fileURLToPath(new URL("../../../src/limits.rs", import.meta.url));

  test("LAST_ATTEMPT follows the engine's JOB_FAIL_AT (src/limits.rs): an engine change breaks this test", () => {
    const limits = readFileSync(LIMITS_RS, "utf8");
    const failAt = [...limits.matchAll(/^pub const JOB_FAIL_AT: i32 = (\d+);/gm)].map((m) => Number(m[1]));
    expect(failAt).toEqual([4]);
    // `ctx.attempt` counts from 0: with 4 attempts the last one is number 3.
    expect(LAST_ATTEMPT).toBe(failAt[0]! - 1);
  });

  const transient: [string, Reply, number, string][] = [
    ["a 503", reply(503, { error: { message: "Overloaded", type: "server_error", code: null } }), 503, "gave up after 4 attempts: HTTP 503: Overloaded"],
    [
      "a 429 that is a rate limit",
      reply(429, { error: { message: "Slow down", type: "requests", code: "rate_limit_exceeded" } }),
      429,
      "gave up after 4 attempts: HTTP 429 (rate_limit_exceeded): Slow down",
    ],
    ["a 502 that is not JSON", reply(502, "<html>bad gateway</html>"), 502, "gave up after 4 attempts: HTTP 502: OpenAI answered HTTP 502"],
    ["a network failure", new Error("connection reset"), 0, "gave up after 4 attempts: request failed: connection reset"],
  ];

  test("before the last attempt a transient failure throws, with the hook bound or not", async () => {
    for (const options of [WITH_HOOK, {}]) {
      const loaded = await load(options);
      loaded.env.OPENAI_API_KEY = FAKE_KEY;
      for (const [, response] of transient) {
        for (let attempt = 0; attempt < LAST_ATTEMPT; attempt++) {
          await expect(run(loaded, "openai:createEmbedding", EMBED_ARGS, [response], undefined, attempt)).rejects.toThrow("openai:createEmbedding: ");
        }
      }
    }
  });

  test("on the last attempt, with the hook bound, it is reported as retries_exhausted and the action returns", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    for (const [label, response, status, message] of transient) {
      for (const [name, args] of [
        ["openai:createChatCompletion", CHAT_ARGS],
        ["openai:createEmbedding", EMBED_ARGS],
      ] as const) {
        const { fetches, mutations, value } = await run(loaded, name, args, [response], undefined, LAST_ATTEMPT);
        expect(fetches).toHaveLength(1);
        expect(value).toBeNull();
        expect(mutations, label).toStrictEqual([
          { name: HOOK, args: { requestId: args.requestId, operation: name, ok: false, error: { status, code: "retries_exhausted", message } } },
        ]);
      }
    }
    expect(loaded.logs[0]).toBe("openai:createChatCompletion req-1: failed (status 503, retries_exhausted)");
  });

  test("on the last attempt without a hook it still throws, so the job ends failed", async () => {
    for (const options of [{}, { hooks: {} }]) {
      const loaded = await load(options);
      loaded.env.OPENAI_API_KEY = FAKE_KEY;
      for (const [, response] of transient) {
        await expect(run(loaded, "openai:createChatCompletion", CHAT_ARGS, [response], undefined, LAST_ATTEMPT)).rejects.toThrow("openai:createChatCompletion: ");
      }
    }
  });

  test("what a retry cannot fix is reported as before, on any attempt", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    for (const attempt of [0, LAST_ATTEMPT]) {
      const { mutations } = await run(loaded, "openai:createChatCompletion", CHAT_ARGS, [reply(400, { error: { message: "bad", type: "invalid_request_error", code: "bad_thing" } })], undefined, attempt);
      expect(mutations[0]!.args.error).toStrictEqual({ status: 400, type: "invalid_request_error", code: "bad_thing", message: "bad" });
    }
  });

  test("the exhausted report carries no key, even if the failure text had it", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = PLAIN_KEY;
    const network = await run(loaded, "openai:createEmbedding", EMBED_ARGS, [new Error(`reset (Bearer ${PLAIN_KEY})`)], undefined, LAST_ATTEMPT);
    const http = await run(loaded, "openai:createEmbedding", EMBED_ARGS, [reply(500, { error: { message: `oops ${PLAIN_KEY}`, type: "server_error", code: null } })], undefined, LAST_ATTEMPT);
    const seen = everything(network.mutations, http.mutations, loaded.logs);
    expect(seen.includes(PLAIN_KEY)).toBe(false);
    expect(seen).toContain("[redacted]");
  });

  test("a hook that fails on the last attempt still fails the action", async () => {
    const loaded = await load(WITH_HOOK);
    loaded.env.OPENAI_API_KEY = FAKE_KEY;
    const boom = new Error("onResult failed");
    await expect(run(loaded, "openai:createEmbedding", EMBED_ARGS, [reply(503, "x")], boom, LAST_ATTEMPT)).rejects.toBe(boom);
  });
});

describe("README", () => {
  const readme = text("README.md");

  test("quotes the worked example's app file as is", () => {
    expect(readme).toContain(`\`\`\`ts\n${text("test/example.app.ts")}\`\`\``);
  });

  test("states what the package is today and does not promise an install it does not have", () => {
    expect(readme).toMatch(/not published to npm/i);
    // The only npm install it may mention is the scoped CLI as a complete project-dev command.
    const allowed = /`npm i -D @vitral-dev\/cli`/g;
    const withoutCli = (text: string) => text.replaceAll(allowed, "");
    expect(withoutCli(readme)).not.toMatch(/npm (install|i|add)\b/i);
    expect(withoutCli(readme)).not.toMatch(/\bnpx\b/);
    expect(readme).not.toMatch(/\b(pnpm|yarn) (add|install)\b/);
    // Prefix removal would let these through; the allowance is the whole backticked command.
    expect(withoutCli("`npm i -D @vitral-dev/cli @vitral-dev/openai`")).toMatch(/npm (install|i|add)\b/i);
    expect(withoutCli("`npm i -D @vitral-dev/cli vitral`")).toMatch(/npm (install|i|add)\b/i);
    expect(withoutCli("`npm i -D @vitral-dev/cli -g`")).toMatch(/npm (install|i|add)\b/i);
    expect(withoutCli("`npm i -D @vitral-dev/client`")).toMatch(/npm (install|i|add)\b/i);
  });

  test("documents the variable, the operations, the hook and the limits", () => {
    for (const needle of ["OPENAI_API_KEY", "vitral env set OPENAI_API_KEY", "openai:createChatCompletion", "openai:createEmbedding", "onResult", "requestId", "insufficient_quota", "VITRAL_EFFECTS_RETENTION_DAYS", "VITRAL_EFFECTS_REDACT_SECRETS", "1 MiB", "64"]) {
      expect(readme).toContain(needle);
    }
  });

  test("calls it an app with actions, and says once that it is installed through the components mechanism", () => {
    expect(readme.split("packaged and installed through Vitral's components mechanism")).toHaveLength(2);
    expect(readme).toContain("[cli/README.md](../../cli/README.md#components)");
    for (const file of ["README.md", "component.d.ts", "component.js", "server.ts", "test/example.app.ts", ...SOURCE_FILES]) {
      expect(text(file)).not.toMatch(/connector|\bpieces?\b|integrations?\b/i);
    }
    // The README's prose never calls the app or its actions a component.
    const prose = readme
      .split("\n")
      .filter((line) => !line.startsWith("//") && !/vitral\.config|vitral\.component\.json|@vitral-dev\/openai\/component|components mechanism|cli\/README|component_load_error|\/admin\/components/.test(line))
      .join("\n")
      .replace(/```[\s\S]*?```/g, "")
      .replace(/`[^`\n]*`/g, "");
    expect(prose).not.toMatch(/\bcomponents?\b/i);
  });

  test("documents the last attempt: retries_exhausted, and that without a hook the job fails", () => {
    for (const needle of ["retries_exhausted", "4 attempts", "ctx.attempt", "JOB_FAIL_AT", "limits.rs"]) expect(readme).toContain(needle);
  });

  test("is English, ASCII punctuation aside", () => {
    for (const file of ["README.md", "component.d.ts", "component.js", "test/example.app.ts", ...SOURCE_FILES]) {
      expect(text(file)).not.toMatch(/[áéíóúñ¿¡]/i);
    }
  });
});
