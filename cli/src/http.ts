// The engine's development admin routes: `POST /admin/deploy` and `POST /admin/codegen`. The same
// transport carries the requests of the developer tools (`tools/engine-api.ts`).
//
// It uses `node:http` / `node:https`, not `fetch`: Node's `fetch` adds `Sec-Fetch-Mode: cors`, and
// the engine refuses any request that looks like it comes from a browser (`Origin`,
// `Sec-Fetch-Mode: cors|navigate`, a `Sec-Fetch-Site` other than `none`). Only the bearer token,
// JSON headers and a CLI User-Agent are sent: no `Origin`, `Cookie` or `Referer`.
import http from "node:http";
import https from "node:https";
import { StringDecoder } from "node:string_decoder";

import { VERSION } from "./version.ts";

export interface HttpRequest {
  url: string;
  /** `POST` when absent: that is all `deploy` and `codegen` ever send. */
  method?: string;
  headers: Record<string, string>;
  body: string;
  /** Fails the request when the engine does not answer in this long. */
  timeoutMs?: number;
  /** Fails the request when the answer is larger than this. */
  maxResponseBytes?: number;
}

export interface HttpResponse {
  status: number;
  text: string;
}

/** Sends one request. Tests inject a fake one. */
export type Transport = (request: HttpRequest) => Promise<HttpResponse>;

export const nodeTransport: Transport = (request) =>
  new Promise<HttpResponse>((resolvePromise, reject) => {
    const url = new URL(request.url);
    const send = url.protocol === "https:" ? https.request : http.request;
    let failed = false;
    // Rejects once and drops the socket; whatever the socket still emits is then ignored.
    const fail = (err: Error) => {
      failed = true;
      reject(err);
      req.destroy();
    };
    const req = send(url, { method: request.method ?? "POST", headers: request.headers }, (res) => {
      const chunks: Buffer[] = [];
      let size = 0;
      res.on("data", (chunk: Buffer) => {
        size += chunk.length;
        if (request.maxResponseBytes !== undefined && size > request.maxResponseBytes) {
          fail(new Error(`the answer is larger than ${request.maxResponseBytes} bytes`));
          return;
        }
        chunks.push(chunk);
      });
      res.on("error", fail);
      res.on("end", () => {
        if (failed) return;
        resolvePromise({ status: res.statusCode ?? 0, text: Buffer.concat(chunks).toString("utf8") });
      });
    });
    if (request.timeoutMs !== undefined) {
      req.setTimeout(request.timeoutMs, () => fail(new Error(`no answer within ${request.timeoutMs} ms`)));
    }
    req.on("error", (err) => {
      if (!failed) reject(err);
    });
    req.end(request.body);
  });

/** A request whose answer stays open and is read line by line (an NDJSON stream such as `GET /admin/logs?follow=1`). */
export interface StreamRequest {
  url: string;
  method?: string;
  headers: Record<string, string>;
  body: string;
  /**
   * Called once per complete line (without its line break, blank lines included), in order, as the
   * bytes arrive. Only a 2xx answer is read this way. If it throws, the request is dropped and the
   * transport rejects with that error.
   */
  onLine: (line: string) => void;
  /** Aborting drops the socket; the transport then resolves with `aborted: true`. */
  signal?: AbortSignal;
  /** Fails the request when one line is longer than this (there is no cap on the whole stream). */
  maxLineBytes?: number;
}

export interface StreamResult {
  status: number;
  /** The start of the body of a non-2xx answer (lines are not read from it); empty otherwise. */
  text: string;
  /** The caller's signal ended the request. */
  aborted: boolean;
}

/** Sends one request and reads its answer as it arrives. Tests inject a fake one. */
export type StreamTransport = (request: StreamRequest) => Promise<StreamResult>;

/**
 * A stream failed after the engine had answered (the connection dropped, or one line was too
 * long). Failures before the status is known (refused, no route to host) are plain errors.
 */
export class StreamCutError extends Error {
  override name = "StreamCutError";
}

/** A non-2xx answer to a stream request is read up to this many bytes (it is an error message). */
const MAX_ERROR_BODY_BYTES = 64 * 1024;

/**
 * The streaming twin of `nodeTransport`: no overall timeout and no cap on the whole answer, so a
 * stream can stay open for hours. Same `node:http` request, so it sends the same headers.
 */
export const nodeStreamTransport: StreamTransport = (request) =>
  new Promise<StreamResult>((resolvePromise, reject) => {
    if (request.signal?.aborted === true) {
      resolvePromise({ status: 0, text: "", aborted: true });
      return;
    }
    const url = new URL(request.url);
    const send = url.protocol === "https:" ? https.request : http.request;
    let settled = false;
    let status = 0;
    const onAbort = () => {
      if (settled) return;
      settled = true;
      cleanup();
      resolvePromise({ status, text: "", aborted: true });
      req.destroy();
    };
    const cleanup = () => request.signal?.removeEventListener("abort", onAbort);
    // Settles once and drops the socket; whatever the socket still emits is then ignored.
    const fail = (err: Error) => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(err);
      req.destroy();
    };
    const finish = (text: string) => {
      if (settled) return;
      settled = true;
      cleanup();
      resolvePromise({ status, text, aborted: false });
    };
    const req = send(url, { method: request.method ?? "GET", headers: request.headers }, (res) => {
      status = res.statusCode ?? 0;
      // From here the engine has answered: a failure is a cut stream, not an unreachable engine.
      const cut = (err: Error) => fail(new StreamCutError(err.message));
      res.on("error", cut);
      if (status < 200 || status > 299) {
        const chunks: Buffer[] = [];
        let size = 0;
        res.on("data", (chunk: Buffer) => {
          if (size < MAX_ERROR_BODY_BYTES) chunks.push(chunk);
          size += chunk.length;
        });
        res.on("end", () => finish(Buffer.concat(chunks).toString("utf8").slice(0, MAX_ERROR_BODY_BYTES)));
        return;
      }
      const decoder = new StringDecoder("utf8");
      const maxLine = request.maxLineBytes;
      let pending = "";
      const emit = (line: string): boolean => {
        try {
          request.onLine(line);
          return true;
        } catch (err) {
          fail(err instanceof Error ? err : new Error(String(err)));
          return false;
        }
      };
      res.on("data", (chunk: Buffer) => {
        if (settled) return;
        pending += decoder.write(chunk);
        for (let at = pending.indexOf("\n"); at >= 0; at = pending.indexOf("\n")) {
          const line = pending.slice(0, at).replace(/\r$/, "");
          pending = pending.slice(at + 1);
          if (!emit(line)) return;
        }
        if (maxLine !== undefined && Buffer.byteLength(pending, "utf8") > maxLine) {
          cut(new Error(`a line of the stream is longer than ${maxLine} bytes`));
        }
      });
      res.on("end", () => {
        if (settled) return;
        pending += decoder.end();
        // An answer that ends without a final line break still has its last line.
        if (pending !== "" && !emit(pending.replace(/\r$/, ""))) return;
        finish("");
      });
      // The connection dropped before the answer was complete.
      res.on("close", () => {
        if (!res.complete) cut(new Error("the connection closed before the stream ended"));
      });
    });
    // No idle timeout of any kind: Node's default agent sets a socket timeout (5 s since Node 19),
    // so switch it off here instead of relying on it never ending a quiet stream.
    req.setTimeout(0);
    req.on("error", (err) => fail(err));
    request.signal?.addEventListener("abort", onAbort, { once: true });
    req.end(request.body);
  });

export function userAgent(): string {
  const runtime = typeof process.versions.bun === "string" ? `bun/${process.versions.bun}` : `node/${process.versions.node}`;
  return `vitral-cli/${VERSION} ${runtime}`;
}

/** The headers of every request: bearer, JSON, a CLI User-Agent. Nothing a browser would add. */
export function requestHeaders(token: string, body: string): Record<string, string> {
  return {
    authorization: `Bearer ${token}`,
    "content-type": "application/json",
    accept: "application/json",
    "content-length": String(Buffer.byteLength(body, "utf8")),
    "user-agent": userAgent(),
  };
}

export interface FunctionInfo {
  name: string;
  /** The unit that registered it: `"app"`, or the name of the component that declared it. */
  unit: string;
  kind: string;
  visibility: string;
  access: string | null;
}

/** The project's own unit: the bundled scenes. Every other unit is a component. */
export const APP_UNIT = "app";

/**
 * One unit of a deploy: a name and its scene script. A component unit also carries its manifest
 * (`vitral.component.json`) and, optionally, its install options (for example
 * `{ hooks: { sendInvitation: "mail:sendInvitation" } }`); the app unit carries neither.
 * Options are stored in clear and listed by `GET /admin/components`: never put a secret in them.
 */
export interface DeployUnit {
  name: string;
  js: string;
  manifest?: Record<string, unknown>;
  options?: Record<string, unknown>;
  /**
   * The app unit's `"use node"` module (an ES module, bundled for Node). The engine asks a Node worker
   * what it exports; a deploy that carries one is refused with `node_runtime_unavailable` on an
   * engine without Node.
   */
  node?: { js: string };
}

/**
 * The body of `POST /admin/deploy` and `POST /admin/codegen`: a list of units. The components of
 * `vitral.config.ts` come first, in config order, each with its manifest; the app unit (the
 * bundled scenes) is last. Without components it is `{"units":[{"name":"app","js":…}]}`. The
 * engine refuses the old `{ js }` body.
 */
export function deployBody(
  js: string,
  components: readonly DeployUnit[] = [],
  node?: string,
): { units: DeployUnit[] } {
  const app: DeployUnit = node === undefined ? { name: APP_UNIT, js } : { name: APP_UNIT, js, node: { js: node } };
  return { units: [...components, app] };
}

/** A successful `POST /admin/deploy` or `POST /admin/codegen`. */
export interface EngineResult {
  sha256: string;
  /** Set by a deploy; `null` for a codegen dry run. */
  appliedAt: string | null;
  dataModel: string;
  api: string;
  warnings: string[];
  functions: FunctionInfo[];
  tables: string[];
}

/** The engine answered with an error, or could not be reached (`status` 0). */
export class EngineError extends Error {
  override name = "EngineError";
  constructor(
    readonly status: number,
    readonly code: string,
    message: string,
  ) {
    super(message);
  }
}

function hint(status: number, code: string, route: string): string | undefined {
  if (status === 401) return "the engine rejected the admin token (check VITRAL_ADMIN_TOKEN or --token)";
  if (status === 404) {
    return `${route} not found: the engine needs VITRAL_ADMIN_TOKEN (16+ characters) set, and a version with this route`;
  }
  if (code === "push_mode_required") return "start the development engine with VITRAL_SCENES_SOURCE=push";
  if (code === "deploy_in_progress") return "another deploy is running on this engine; save again or retry";
  if (code === "invalid_manifest") return "a component's vitral.component.json was refused (see the reason above; check the package version)";
  if (code === "component_load_error") return "the components in vitral.config.ts and the app cannot be loaded together (each finding names the unit)";
  return undefined;
}

/** Turns a non-2xx answer into an `EngineError` with the engine's `code` and message. */
export function errorFrom(status: number, text: string, route: string): EngineError {
  let code = `http_${status}`;
  let message = "";
  try {
    const body = JSON.parse(text) as unknown;
    if (body !== null && typeof body === "object") {
      const record = body as Record<string, unknown>;
      if (typeof record.code === "string") code = record.code;
      if (typeof record.message === "string") message = record.message;
      else if (typeof record.error === "string") message = record.error;
    }
  } catch {
    message = text.trim().slice(0, 2000);
  }
  const extra = hint(status, code, route);
  if (message === "") message = extra ?? `HTTP ${status}`;
  else if (extra !== undefined) message = `${message}\n${extra}`;
  return new EngineError(status, code, message);
}

function parseResult(text: string, route: string): EngineResult {
  let body: Record<string, unknown>;
  try {
    body = JSON.parse(text) as Record<string, unknown>;
  } catch {
    throw new EngineError(200, "bad_response", `${route}: the engine answered with something that is not JSON`);
  }
  if (body === null || typeof body !== "object" || typeof body.dataModel !== "string" || typeof body.api !== "string") {
    throw new EngineError(200, "bad_response", `${route}: the answer has no dataModel/api (is the engine up to date?)`);
  }
  return {
    sha256: typeof body.sha256 === "string" ? body.sha256 : "",
    appliedAt: typeof body.appliedAt === "string" ? body.appliedAt : null,
    dataModel: body.dataModel,
    api: body.api,
    warnings: Array.isArray(body.warnings) ? body.warnings.filter((w): w is string => typeof w === "string") : [],
    functions: Array.isArray(body.functions) ? (body.functions as FunctionInfo[]) : [],
    tables: Array.isArray(body.tables) ? body.tables.filter((t): t is string => typeof t === "string") : [],
  };
}

export class EngineClient {
  constructor(
    readonly baseUrl: string,
    private readonly token: string,
    private readonly transport: Transport = nodeTransport,
  ) {}

  /** `POST /admin/deploy`: validate, reconcile, store and swap the units (components, then the app). */
  deploy(js: string, components: readonly DeployUnit[] = [], node?: string): Promise<EngineResult> {
    return this.post("/admin/deploy", js, components, node);
  }

  /** `POST /admin/codegen`: validate the units and return their types without applying them. */
  codegen(js: string, components: readonly DeployUnit[] = [], node?: string): Promise<EngineResult> {
    return this.post("/admin/codegen", js, components, node);
  }

  private async post(
    route: string,
    js: string,
    components: readonly DeployUnit[],
    node?: string,
  ): Promise<EngineResult> {
    const body = JSON.stringify(deployBody(js, components, node));
    let res: HttpResponse;
    try {
      res = await this.transport({ url: `${this.baseUrl}${route}`, headers: requestHeaders(this.token, body), body });
    } catch (err) {
      const reason = err instanceof Error ? err.message : String(err);
      throw new EngineError(0, "unreachable", `cannot reach the engine at ${this.baseUrl}: ${reason}`);
    }
    if (res.status < 200 || res.status > 299) throw errorFrom(res.status, res.text, route);
    return parseResult(res.text, route);
  }
}
