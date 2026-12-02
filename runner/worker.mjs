// Vitral Node worker: runs the actions of a `"use node"` artifact for the engine.
//
// Plain ESM, no dependencies, Node >= 22. The engine starts one worker process per slot and talks
// to it over this process's stdin and stdout. One invocation runs at a time.
//
// Wire format: a 4-byte big-endian length followed by that many bytes of UTF-8 JSON, both ways,
// at most MAX_FRAME_BYTES. stdout carries frames and nothing else: console output and writes to
// process.stdout / process.stderr become `log` frames while an invocation is live, and go to
// stderr otherwise (the engine copies stderr to its own log).
//
// Engine -> worker
//   {type:"load", artifact, hash}      artifact: the JS source of a bundled ES module. It is written
//                                      to a private temp dir as <hash>.mjs, imported through its
//                                      file URL, and removed again. One load per worker.
//   {type:"analyze"}                   list the action exports of the loaded module.
//   {type:"invoke", id, name, args, env}
//                                      call export `name`. `id` is the invocation id the engine
//                                      generated. `env` is the app's variables: process.env is
//                                      replaced by exactly those for the call and emptied after it.
//                                      The worker itself starts with an empty environment.
//   {type:"reply", seq, ok, value | error:{message}}
//                                      the answer to a `call` frame.
// Worker -> engine
//   {type:"ready", node, protocol}     once, at start.
//   {type:"loaded", ok, error?}        answer to `load`.
//   {type:"analysis", ok, actions:[{name, access, args, returns}], error?}
//   {type:"log", id, level, message}   level is the console method: log, info, warn, error, debug.
//   {type:"call", id, seq, op, payload:{name, args}}
//                                      op is "query", "mutation" or "action". `id` is the id of the
//                                      invocation whose ctx made the call. A ctx that outlives its
//                                      invocation (an unawaited promise, a timer) still sends its
//                                      own, now stale, id; the engine is the one that refuses it.
//   {type:"call", id, seq, op:"auth", payload:{}}
//                                      who is calling. Sent once, before the handler runs, and
//                                      answered with {kind, identity, server}: `ctx.auth` is built
//                                      from that. The identity lives in the engine, which holds it
//                                      for the invocation; it is not in the worker's environment.
//   {type:"result", id, ok, value | error:{message}, pending}
//                                      `pending` is true when the invocation left work behind:
//                                      active handles or timers beyond the worker's own, callbacks
//                                      nobody answered, or an uncaught error. The engine recycles
//                                      such a worker instead of reusing it.
//
// An action is an export shaped { handler, args?, access? }: `handler(ctx, args)` is a function,
// `args` describes the arguments and `access` the access policy. The engine reads both from the
// analysis; the worker does not validate arguments. The ctx has runQuery, runMutation and
// runAction (each `(name, args) => Promise`), `auth` (as a strict action's: getUserIdentity(),
// kind, serverKey()) and no fetch: SDKs use Node's own fetch and http.
//
// With the engine's guarded egress the worker starts with HTTP_PROXY/HTTPS_PROXY and
// NODE_USE_ENV_PROXY=1, so fetch, http and https go through the engine's proxy. It does not stop a
// raw socket or an agent made without the proxy.
//
// This is not a sandbox. Code in this process can write to stdout or read stdin directly and break
// the framing; the engine treats that as a broken worker and discards it.

// Loaded here, while the worker's environment still has the proxy variables: `node:https` makes
// its global agent when it is first imported, and `setEnv` empties process.env for each call, so
// a first import from the action's code would find no proxy and connect directly.
import "node:http";
import "node:https";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import util from "node:util";
import { pathToFileURL } from "node:url";

const MIN_NODE_MAJOR = 22;
const PROTOCOL = 1;
const MAX_FRAME_BYTES = 16 * 1024 * 1024;

const nodeMajor = Number.parseInt(process.versions.node.split(".")[0], 10);
if (!(nodeMajor >= MIN_NODE_MAJOR)) {
  process.stderr.write(
    `vitral node worker: Node.js ${MIN_NODE_MAJOR} or newer is required, found ${process.versions.node}\n`,
  );
  process.exit(1);
}

const realStdoutWrite = process.stdout.write.bind(process.stdout);
const realStderrWrite = process.stderr.write.bind(process.stderr);

function fatal(message) {
  realStderrWrite(`vitral node worker: ${message}\n`);
  process.exit(1);
}

// Guarded egress: the engine starts the worker with NODE_USE_ENV_PROXY=1 and the proxy variables.
// A Node that does not know the setting (before 22.21) ignores it and would connect directly, so
// the worker refuses to run rather than run unguarded.
const guarded = process.env.NODE_USE_ENV_PROXY === "1";
if (guarded && !process.allowedNodeEnvironmentFlags.has("--use-env-proxy")) {
  fatal(
    `Node.js ${process.versions.node} does not support NODE_USE_ENV_PROXY (22.21 or newer is needed), ` +
      "so outbound requests could not go through the engine's guard. Upgrade Node.js, or set VITRAL_NODE_EGRESS=direct to run without the guard.",
  );
}

function send(frame) {
  const body = Buffer.from(JSON.stringify(frame), "utf8");
  if (body.length > MAX_FRAME_BYTES) {
    throw new RangeError(`frame of ${body.length} bytes exceeds the ${MAX_FRAME_BYTES} byte limit`);
  }
  const out = Buffer.allocUnsafe(4 + body.length);
  out.writeUInt32BE(body.length, 0);
  body.copy(out, 4);
  realStdoutWrite(out);
}

// The id of the live invocation, or null between invocations.
let liveId = null;
// Callbacks sent and not answered yet: seq -> {resolve, reject}.
const calls = new Map();
let lastSeq = 0;
// Set by an uncaught error or an unhandled rejection; reported as `pending`.
let tainted = false;
// A load, analyze or invoke is in progress. The engine sends the next one only after the answer.
let busy = false;
let loaded = null;

function emitLog(level, message) {
  if (liveId === null) {
    realStderrWrite(message + "\n");
    return;
  }
  try {
    send({ type: "log", id: liveId, level, message });
  } catch {
    send({ type: "log", id: liveId, level, message: message.slice(0, 1024) + "… (truncated)" });
  }
}

for (const level of ["log", "info", "warn", "error", "debug"]) {
  console[level] = (...args) => emitLog(level, util.format(...args));
}
// console.dir, console.table and direct writes go through the streams: catch them there too.
function redirect(stream, level) {
  stream.write = (chunk, encoding, callback) => {
    const text = typeof chunk === "string" ? chunk : Buffer.from(chunk).toString("utf8");
    emitLog(level, text.endsWith("\n") ? text.slice(0, -1) : text);
    const done = typeof encoding === "function" ? encoding : callback;
    if (typeof done === "function") queueMicrotask(done);
    return true;
  };
}
redirect(process.stdout, "log");
redirect(process.stderr, "error");

function onStray(error) {
  const text = error instanceof Error ? (error.stack ?? error.message) : String(error);
  if (liveId === null) fatal(`uncaught error outside an invocation: ${text}`);
  tainted = true;
  emitLog("error", `uncaught error: ${text}`);
}
process.on("uncaughtException", onStray);
process.on("unhandledRejection", onStray);

// Active resources by type, as Node reports them (unref'd timers and handles are not listed).
// Writes in flight are left out: a big frame of our own to the stdout pipe may still be going out
// when the result is built, and a write on a user's socket shows up through the socket itself.
const WRITE_REQUESTS = new Set(["SimpleWriteWrap", "WriteWrap", "ShutdownWrap"]);

function resourceCounts() {
  const counts = new Map();
  for (const name of process.getActiveResourcesInfo()) {
    if (!WRITE_REQUESTS.has(name)) counts.set(name, (counts.get(name) ?? 0) + 1);
  }
  return counts;
}
// What the worker itself holds (the stdin and stdout pipes), taken when the first frame arrives:
// by then stdin is being read and nothing of the artifact has run. An invocation is clean when it
// leaves no more than this.
let baseline = null;

function leftover() {
  const extra = [];
  for (const [name, n] of resourceCounts()) {
    if (n > (baseline?.get(name) ?? 0)) extra.push(name);
  }
  if (calls.size > 0) extra.push(`${calls.size} unanswered callback(s)`);
  if (tainted) extra.push("uncaught error");
  return extra;
}

function errorMessage(error) {
  if (error instanceof Error) return error.message;
  try {
    return typeof error === "string" ? error : (JSON.stringify(error) ?? String(error));
  } catch {
    return String(error);
  }
}

function callOp(id, op, payload) {
  return new Promise((resolve, reject) => {
    const seq = ++lastSeq;
    calls.set(seq, { resolve, reject });
    try {
      send({ type: "call", id, seq, op, payload });
    } catch (error) {
      calls.delete(seq);
      reject(error);
    }
  });
}

function call(id, op, name, args) {
  if (typeof name !== "string" || name === "") {
    return Promise.reject(new TypeError(`ctx.run${op[0].toUpperCase()}${op.slice(1)}: the function name must be a string`));
  }
  return callOp(id, op, { name, args: args === undefined ? {} : args });
}

// The caller, as the engine answered `auth`: {kind, identity, server}. Same surface as a strict
// action's `ctx.auth`; `getUserIdentity` hands out a copy, as there. Frozen, so an action cannot
// change what a later call on this ctx sees.
function makeAuth(who) {
  const copy = (value) => (value === null ? null : JSON.parse(JSON.stringify(value)));
  return Object.freeze({
    getUserIdentity: () => Promise.resolve(copy(who.identity)),
    get kind() {
      return who.kind;
    },
    // null, or { tenantId } (null = a project-wide key).
    serverKey: () => (who.server === null ? null : { tenantId: who.server.tenantId }),
  });
}

function makeCtx(id, who) {
  return Object.freeze({
    runQuery: (name, args) => call(id, "query", name, args),
    runMutation: (name, args) => call(id, "mutation", name, args),
    runAction: (name, args) => call(id, "action", name, args),
    auth: makeAuth(who),
  });
}

function isAction(value) {
  return (
    value !== null &&
    (typeof value === "object" || typeof value === "function") &&
    typeof value.handler === "function"
  );
}

async function load(msg) {
  if (typeof msg.artifact !== "string" || typeof msg.hash !== "string" || !/^[A-Za-z0-9_-]{1,128}$/.test(msg.hash)) {
    return send({ type: "loaded", ok: false, error: { message: "load needs an artifact and a plain hash" } });
  }
  // The temp dir is private to this process. The file is removed once imported, so nothing is left
  // behind if the engine kills the worker later.
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "vitral-node-"));
  try {
    fs.chmodSync(dir, 0o700);
    const file = path.join(dir, `${msg.hash}.mjs`);
    fs.writeFileSync(file, msg.artifact, { mode: 0o600 });
    loaded = await import(pathToFileURL(file).href);
    send({ type: "loaded", ok: true });
  } catch (error) {
    send({ type: "loaded", ok: false, error: { message: errorMessage(error) } });
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

// A copy through JSON, so a declaration is data (a getter or a function in it would not survive).
function plain(value) {
  const text = JSON.stringify(value);
  return text === undefined ? null : JSON.parse(text);
}

function analyze() {
  try {
    const actions = [];
    for (const [name, value] of Object.entries(loaded)) {
      // The declaration goes to the engine as plain JSON, the form a strict `action(...)` registers:
      // `args` and `returns` are validators ({t: "string"} ...), `access` is the declared access.
      if (isAction(value)) {
        actions.push({
          name,
          access: plain(value.access ?? null),
          args: plain(value.args ?? {}),
          returns: plain(value.returns ?? null),
        });
      }
    }
    send({ type: "analysis", ok: true, actions });
  } catch (error) {
    send({ type: "analysis", ok: false, error: { message: errorMessage(error) } });
  }
}

// Proxy settings the app's own variables may not change when guarded. Node's fetch re-reads
// NO_PROXY on every request, so an app with NO_PROXY=* (or a list naming an internal host) would
// otherwise skip the proxy.
const PROXY_VARS = ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy", "NODE_USE_ENV_PROXY"];

function setEnv(env) {
  for (const key of Object.keys(process.env)) delete process.env[key];
  Object.assign(process.env, env);
  if (guarded) {
    for (const key of PROXY_VARS) delete process.env[key];
    process.env.NO_PROXY = "";
    process.env.no_proxy = "";
  }
}

async function invoke(msg) {
  const action = Object.hasOwn(loaded, msg.name) ? loaded[msg.name] : undefined;
  liveId = msg.id;
  setEnv(msg.env ?? {});
  let ok = false;
  let value;
  let error;
  try {
    if (!isAction(action)) throw new Error(`no action named ${JSON.stringify(msg.name)}`);
    // Asked up front, not on first use: `kind` and `serverKey()` are synchronous, as in a strict action.
    const who = await callOp(msg.id, "auth", {});
    // The engine always answers with an object; anything else is a bug there, and the invocation
    // fails now rather than at the first `ctx.auth` use.
    if (who === null || typeof who !== "object" || Array.isArray(who)) {
      throw new Error("the engine's answer to auth is not an object");
    }
    value = await action.handler(makeCtx(msg.id, who), msg.args ?? {});
    ok = true;
  } catch (e) {
    error = { message: errorMessage(e) };
  }
  // One turn of the event loop, so work the handler started and dropped shows up below.
  await new Promise((resolve) => setImmediate(resolve));
  const extra = leftover();
  if (extra.length > 0) realStderrWrite(`invocation left work behind: ${extra.join(", ")}\n`);
  const frame = { type: "result", id: msg.id, ok, pending: extra.length > 0 };
  if (ok) frame.value = value === undefined ? null : value;
  else frame.error = error;
  try {
    send(frame);
  } catch (e) {
    send({ type: "result", id: msg.id, ok: false, error: { message: errorMessage(e) }, pending: frame.pending });
  }
  liveId = null;
  setEnv({});
}

function reply(msg) {
  const entry = calls.get(msg.seq);
  if (!entry) return realStderrWrite(`reply for unknown callback ${msg.seq}\n`);
  calls.delete(msg.seq);
  if (msg.ok) entry.resolve(msg.value === undefined ? null : msg.value);
  else entry.reject(new Error(msg.error?.message ?? "callback failed"));
}

function handle(msg) {
  if (msg === null || typeof msg !== "object" || typeof msg.type !== "string") fatal("malformed frame");
  if (msg.type === "reply") return reply(msg);
  if (busy) fatal(`${msg.type} frame while another request is in progress`);
  switch (msg.type) {
    case "load":
      if (loaded !== null) fatal("a worker loads one artifact");
      busy = true;
      return load(msg).finally(() => (busy = false));
    case "analyze":
      if (loaded === null) fatal("analyze before load");
      return analyze();
    case "invoke":
      if (loaded === null) fatal("invoke before load");
      if (typeof msg.id !== "string" || msg.id === "" || typeof msg.name !== "string") fatal("malformed invoke");
      if (msg.env !== undefined && (msg.env === null || typeof msg.env !== "object" || !Object.values(msg.env).every((v) => typeof v === "string"))) {
        fatal("invoke env must map names to strings");
      }
      busy = true;
      return invoke(msg).finally(() => (busy = false));
    default:
      return fatal(`unknown frame type ${JSON.stringify(msg.type)}`);
  }
}

// Frame reader. Chunks are joined only when a whole header or body is there.
let chunks = [];
let have = 0;
let want = -1;

function take(n) {
  const all = chunks.length === 1 ? chunks[0] : Buffer.concat(chunks, have);
  const out = all.subarray(0, n);
  const rest = all.subarray(n);
  chunks = rest.length > 0 ? [rest] : [];
  have = rest.length;
  return out;
}

function onData(chunk) {
  baseline ??= resourceCounts();
  chunks.push(chunk);
  have += chunk.length;
  for (;;) {
    if (want < 0) {
      if (have < 4) return;
      want = take(4).readUInt32BE(0);
      if (want > MAX_FRAME_BYTES) fatal(`incoming frame of ${want} bytes exceeds the ${MAX_FRAME_BYTES} byte limit`);
    }
    if (have < want) return;
    const body = take(want);
    want = -1;
    let msg;
    try {
      msg = JSON.parse(body.toString("utf8"));
    } catch {
      fatal("incoming frame is not valid JSON");
    }
    Promise.resolve()
      .then(() => handle(msg))
      .catch((error) => fatal(`internal error: ${errorMessage(error)}`));
  }
}

process.stdin.on("data", onData);
process.stdin.on("end", () => process.exit(0));
process.stdout.on("error", () => process.exit(1));

send({ type: "ready", node: process.versions.node, protocol: PROTOCOL });
