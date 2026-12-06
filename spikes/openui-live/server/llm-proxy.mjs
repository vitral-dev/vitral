// A small local server between the page and a model. The page POSTs a plain-language request to
// /api/generate; this adds the system prompt (src/prompt.ts, the same builder `bun run prompt` prints),
// calls an OpenAI-compatible chat-completions endpoint, and streams the model's text back as
// server-sent events: `data: <json string>` per piece, then `event: done` (or `event: error`).
//
// The model's key lives only in this process's environment:
//   LLM_API_KEY   the key (required)
//   LLM_BASE_URL  the API root, e.g. https://api.openai.com/v1; the request goes to <root>/chat/completions
//   LLM_MODEL     the model name
//   GENUI_PROXY_PORT  default 8788; always bound to 127.0.0.1
// It is never logged, never in a response and never sent anywhere but the model service. Only the
// Vite dev origin may call it, and what a caller can make it spend is capped (see the constants).
import http from "node:http";
import { pathToFileURL } from "node:url";
import { buildSystemPrompt } from "../src/prompt.ts";

/** The longest request a person may send, in characters. */
export const MAX_REQUEST_CHARS = 1000;
/** The largest JSON body read, in bytes: a request of MAX_REQUEST_CHARS with every character escaped, and room. */
export const MAX_BODY_BYTES = 8192;
/** The most text relayed from the model, in characters; past it the answer is cut. */
export const MAX_RESPONSE_CHARS = 20_000;
/** The longest the model service may take to send the first byte of its answer (its headers and first chunk). */
export const FIRST_BYTE_TIMEOUT_MS = 60_000;
/** The longest it may stay silent between two chunks once it has started. A long answer is fine while it keeps coming. */
export const IDLE_TIMEOUT_MS = 30_000;
/** The longest the whole answer may take, however steadily it comes. */
export const TOTAL_TIMEOUT_MS = 5 * 60_000;
/** The most raw bytes read from the model service, all kinds of lines counted. */
export const MAX_UPSTREAM_BYTES = 1_000_000;
/** The longest a single line from the model service may grow without its newline. */
export const MAX_LINE_BYTES = 64 * 1024;
/** The origins of the Vite dev server (vite.config.ts fixes port 5173). */
export const ALLOWED_ORIGINS = ["http://localhost:5173", "http://127.0.0.1:5173"];

const TIMED_OUT = "The model service timed out.";
const ENDED_EARLY = "The answer ended early.";
const LENGTH_LIMIT = "The model stopped at its length limit.";
/** Finish reasons that end a complete answer; any other one (`content_filter`, say) is an incomplete answer. */
const COMPLETE_FINISH = new Set(["stop", "tool_calls"]);

const LOOPBACK = new Set(["localhost", "127.0.0.1", "[::1]", "::1"]);

/** A setting is missing or wrong. The message names the variable, never its value. */
export class ConfigError extends Error {}

export function readConfig(env) {
  const apiKey = env.LLM_API_KEY;
  if (!apiKey) throw new ConfigError("LLM_API_KEY is not set. The proxy needs a model API key in its environment (see README.md).");
  const model = env.LLM_MODEL;
  if (!model) throw new ConfigError("LLM_MODEL is not set (the name of the model to call).");
  if (!env.LLM_BASE_URL) throw new ConfigError("LLM_BASE_URL is not set (the root of an OpenAI-compatible API).");
  let base;
  try {
    base = new URL(env.LLM_BASE_URL);
  } catch {
    throw new ConfigError("LLM_BASE_URL is not a valid URL.");
  }
  if (base.protocol !== "https:" && !(base.protocol === "http:" && LOOPBACK.has(base.hostname))) {
    throw new ConfigError("LLM_BASE_URL must be https (http is allowed only for this machine).");
  }
  if (base.username !== "" || base.password !== "") throw new ConfigError("LLM_BASE_URL must not contain a user name or password.");
  const port = env.GENUI_PROXY_PORT === undefined ? 8788 : Number(env.GENUI_PROXY_PORT);
  if (!Number.isInteger(port) || port < 0 || port > 65535) throw new ConfigError("GENUI_PROXY_PORT must be a port number.");
  return { apiKey, model, endpoint: `${base.href.replace(/\/+$/, "")}/chat/completions`, port };
}

function send(res, status, body) {
  res.writeHead(status, { "content-type": "application/json", "cache-control": "no-store", "x-content-type-options": "nosniff" });
  res.end(JSON.stringify(body));
}

/** The body of a POST, or null (after answering) when it is too large. */
function readBody(req, res) {
  return new Promise((resolve) => {
    const chunks = [];
    let size = 0;
    req.on("data", (chunk) => {
      size += chunk.length;
      if (size <= MAX_BODY_BYTES) return void chunks.push(chunk);
      if (!res.headersSent) {
        res.setHeader("connection", "close");
        send(res, 413, { error: "The request is too large." });
      }
      resolve(null);
    });
    req.on("end", () => resolve(Buffer.concat(chunks).toString("utf8")));
    req.on("error", () => resolve(null));
  });
}

/** The model service sent more than the proxy reads (see MAX_UPSTREAM_BYTES and MAX_LINE_BYTES). */
class LimitError extends Error {}

/** What one line of a chat-completions stream says: `done` for `[DONE]`, else its text and finish reason, if any. */
function readLine(line) {
  if (!line.startsWith("data:")) return {};
  const data = line.slice("data:".length).trim();
  if (data === "[DONE]") return { done: true };
  try {
    const choice = JSON.parse(data).choices?.[0];
    const text = choice?.delta?.content;
    const finish = choice?.finish_reason;
    return { text: typeof text === "string" && text !== "" ? text : undefined, finish: typeof finish === "string" ? finish : undefined };
  } catch {
    // A line that is not JSON says nothing we can show.
    return {};
  }
}

/**
 * The text of each `data:` line of a chat-completions stream, in order. `onChunk` is called for every
 * chunk received. `state` is filled as the stream is read: `done` once `[DONE]` has come, `finish` with
 * the last `finish_reason`. Throws `LimitError` when the service sends more bytes than `maxBytes` or a
 * line longer than `maxLineBytes` that has no end.
 */
async function* deltas(body, state, { maxBytes, maxLineBytes }, onChunk) {
  const decoder = new TextDecoder();
  let buffer = "";
  let bytes = 0;
  const take = (line) => {
    const read = readLine(line.trim());
    if (read.done) state.done = true;
    if (read.finish !== undefined) state.finish = read.finish;
    return read;
  };
  for await (const chunk of body) {
    onChunk();
    bytes += chunk.length;
    if (bytes > maxBytes) throw new LimitError();
    buffer += decoder.decode(chunk, { stream: true });
    let newline = buffer.indexOf("\n");
    while (newline !== -1) {
      const read = take(buffer.slice(0, newline));
      buffer = buffer.slice(newline + 1);
      newline = buffer.indexOf("\n");
      if (read.done) return;
      if (read.text !== undefined) yield read.text;
    }
    if (Buffer.byteLength(buffer) > maxLineBytes) throw new LimitError();
  }
  // A last line the service did not end with a newline.
  const last = take(buffer + decoder.decode());
  if (!last.done && last.text !== undefined) yield last.text;
}

/** The host name of a Host header, or "" when it is not one. */
function hostnameOf(host) {
  try {
    return new URL(`http://${host}`).hostname;
  } catch {
    return "";
  }
}

function event(res, name, payload) {
  res.write(`${name === "message" ? "" : `event: ${name}\n`}data: ${JSON.stringify(payload)}\n\n`);
}

/**
 * Builds the server without listening. `log` receives short lines with no request or credential in
 * them. `timeouts` and `limits` are for tests: the time to the first byte, the silence allowed between
 * chunks and the time for the whole answer; and the bytes read from the model service, the longest
 * unterminated line and the characters relayed.
 */
export function createProxy({
  config,
  systemPrompt,
  log = console.log,
  origins = ALLOWED_ORIGINS,
  timeouts: { firstByteMs = FIRST_BYTE_TIMEOUT_MS, idleMs = IDLE_TIMEOUT_MS, totalMs = TOTAL_TIMEOUT_MS } = {},
  limits: { upstreamBytes = MAX_UPSTREAM_BYTES, lineBytes = MAX_LINE_BYTES, responseChars = MAX_RESPONSE_CHARS } = {},
}) {
  const handle = async (req, res) => {
    if (!LOOPBACK.has(hostnameOf(req.headers.host))) return send(res, 403, { error: "This server answers requests for this machine only." });
    if (new URL(req.url ?? "/", "http://localhost").pathname !== "/api/generate") return send(res, 404, { error: "Not found." });
    if (req.method !== "POST") return send(res, 405, { error: "Use POST." });
    if (!origins.includes(req.headers.origin ?? "")) return send(res, 403, { error: "This origin may not call the server." });
    if (!/^application\/json\b/i.test(req.headers["content-type"] ?? "")) return send(res, 415, { error: "Send JSON." });

    const text = await readBody(req, res);
    if (text === null) return;
    let request;
    try {
      request = JSON.parse(text)?.request;
    } catch {
      return send(res, 400, { error: "The body is not JSON." });
    }
    if (typeof request !== "string" || request.trim() === "") return send(res, 400, { error: 'Send {"request": "what you want to see"}.' });
    if (request.length > MAX_REQUEST_CHARS) return send(res, 413, { error: `The request is longer than ${MAX_REQUEST_CHARS} characters.` });

    // Two timers. One waits for the first byte, then for each next chunk (see `deltas`). The other
    // bounds the whole answer, steady or not. Besides them, the size caps bound what is read and relayed.
    const upstream = new AbortController();
    let timedOut = false;
    let tooLong = false;
    let idleTimer;
    const wait = (ms) => {
      clearTimeout(idleTimer);
      idleTimer = setTimeout(() => {
        timedOut = true;
        upstream.abort();
      }, ms);
    };
    const totalTimer = setTimeout(() => {
      tooLong = true;
      upstream.abort();
    }, totalMs);
    const stopTimers = () => {
      clearTimeout(idleTimer);
      clearTimeout(totalTimer);
    };
    wait(firstByteMs);
    res.on("close", () => {
      stopTimers();
      if (!res.writableFinished) upstream.abort();
    });

    let answer;
    try {
      answer = await fetch(config.endpoint, {
        method: "POST",
        headers: { "content-type": "application/json", authorization: `Bearer ${config.apiKey}` },
        body: JSON.stringify({
          model: config.model,
          stream: true,
          messages: [
            { role: "system", content: systemPrompt },
            { role: "user", content: request },
          ],
        }),
        signal: upstream.signal,
      });
    } catch {
      stopTimers();
      if (timedOut || tooLong) {
        log("generate: the model service timed out");
        return send(res, 504, { error: TIMED_OUT });
      }
      log("generate: the model service could not be reached");
      return send(res, 502, { error: "Could not reach the model service." });
    }
    if (!answer.ok || answer.body === null) {
      stopTimers();
      await answer.body?.cancel();
      log(`generate: the model service answered ${answer.status}`);
      return send(res, 502, { error: `The model service answered with status ${answer.status}.` });
    }

    res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-store", "x-content-type-options": "nosniff" });
    let sent = 0;
    let outcome = "done";
    const state = { done: false, finish: undefined };
    try {
      for await (const piece of deltas(answer.body, state, { maxBytes: upstreamBytes, maxLineBytes: lineBytes }, () => wait(idleMs))) {
        sent += piece.length;
        if (sent > responseChars) {
          outcome = "cut";
          upstream.abort();
          break;
        }
        event(res, "message", piece);
      }
    } catch (error) {
      // Closing the stream after our own abort throws too: that is not the model service failing.
      if (outcome === "done") outcome = error instanceof LimitError ? "oversized" : tooLong ? "too-long" : timedOut ? "timeout" : "failed";
    }
    stopTimers();
    if (outcome === "done") {
      if (state.finish === "length") outcome = "length";
      else if (state.finish !== undefined && !COMPLETE_FINISH.has(state.finish)) outcome = "refused";
      else outcome = state.done ? "done" : "early";
    }
    if (outcome === "done") event(res, "done", "");
    else if (outcome === "cut") event(res, "error", `The answer was longer than ${responseChars} characters and was cut.`);
    else if (outcome === "oversized") event(res, "error", "The model service sent more than the proxy reads, and the answer was cut.");
    else if (outcome === "too-long") event(res, "error", "The answer took too long and was cut.");
    else if (outcome === "timeout") event(res, "error", TIMED_OUT);
    else if (outcome === "length") event(res, "error", LENGTH_LIMIT);
    else if (outcome === "refused") event(res, "error", `The model stopped early (${state.finish.slice(0, 40)}).`);
    else if (outcome === "early") event(res, "error", ENDED_EARLY);
    else event(res, "error", "The model service stopped answering.");
    res.end();
  };
  return http.createServer((req, res) => {
    handle(req, res).catch(() => {
      if (res.headersSent) res.end();
      else send(res, 500, { error: "The server failed." });
    });
  });
}

/** Reads the environment, builds the prompt and listens on 127.0.0.1. Rejects with `ConfigError` when a setting is missing. */
export async function startProxy({ env = process.env, log = console.log } = {}) {
  const config = readConfig(env);
  const server = createProxy({ config, systemPrompt: buildSystemPrompt(), log });
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(config.port, "127.0.0.1", resolve);
  });
  log(`The model proxy listens on http://127.0.0.1:${server.address().port}/api/generate`);
  return server;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  startProxy().catch((error) => {
    console.error(error instanceof ConfigError ? error.message : `The proxy could not start (${error?.code ?? "error"}).`);
    process.exit(1);
  });
}
