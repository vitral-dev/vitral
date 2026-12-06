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
/** The origins of the Vite dev server (vite.config.ts fixes port 5173). */
export const ALLOWED_ORIGINS = ["http://localhost:5173", "http://127.0.0.1:5173"];

const TIMED_OUT = "The model service timed out.";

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

/** The text of each `data:` line of a chat-completions stream, in order. `onChunk` is called for every chunk received. */
async function* deltas(body, onChunk) {
  const decoder = new TextDecoder();
  let buffer = "";
  for await (const chunk of body) {
    onChunk();
    buffer += decoder.decode(chunk, { stream: true });
    let newline = buffer.indexOf("\n");
    while (newline !== -1) {
      const line = buffer.slice(0, newline).trim();
      buffer = buffer.slice(newline + 1);
      newline = buffer.indexOf("\n");
      if (!line.startsWith("data:")) continue;
      const data = line.slice("data:".length).trim();
      if (data === "[DONE]") return;
      try {
        const text = JSON.parse(data).choices?.[0]?.delta?.content;
        if (typeof text === "string" && text !== "") yield text;
      } catch {
        // A line that is not JSON says nothing we can show.
      }
    }
  }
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
 * them. `timeouts` is for tests: the time to the first byte and the silence allowed between chunks.
 */
export function createProxy({
  config,
  systemPrompt,
  log = console.log,
  origins = ALLOWED_ORIGINS,
  timeouts: { firstByteMs = FIRST_BYTE_TIMEOUT_MS, idleMs = IDLE_TIMEOUT_MS } = {},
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

    // One timer: it waits for the first byte, then for each next chunk (see `deltas`). It is not a
    // limit on the whole answer; the size cap is that.
    const upstream = new AbortController();
    let timedOut = false;
    let timer;
    const wait = (ms) => {
      clearTimeout(timer);
      timer = setTimeout(() => {
        timedOut = true;
        upstream.abort();
      }, ms);
    };
    wait(firstByteMs);
    res.on("close", () => {
      clearTimeout(timer);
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
      clearTimeout(timer);
      if (timedOut) {
        log("generate: the model service timed out");
        return send(res, 504, { error: TIMED_OUT });
      }
      log("generate: the model service could not be reached");
      return send(res, 502, { error: "Could not reach the model service." });
    }
    if (!answer.ok || answer.body === null) {
      clearTimeout(timer);
      await answer.body?.cancel();
      log(`generate: the model service answered ${answer.status}`);
      return send(res, 502, { error: `The model service answered with status ${answer.status}.` });
    }

    res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-store", "x-content-type-options": "nosniff" });
    let sent = 0;
    let outcome = "done";
    try {
      for await (const piece of deltas(answer.body, () => wait(idleMs))) {
        sent += piece.length;
        if (sent > MAX_RESPONSE_CHARS) {
          outcome = "cut";
          upstream.abort();
          break;
        }
        event(res, "message", piece);
      }
    } catch {
      // Closing the stream after our own abort throws too: that is not the model service failing.
      if (outcome === "done") outcome = timedOut ? "timeout" : "failed";
    }
    clearTimeout(timer);
    if (outcome === "done") event(res, "done", "");
    else if (outcome === "cut") event(res, "error", `The answer was longer than ${MAX_RESPONSE_CHARS} characters and was cut.`);
    else if (outcome === "timeout") event(res, "error", TIMED_OUT);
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
