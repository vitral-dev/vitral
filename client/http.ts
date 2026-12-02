/**
 * Server-side HTTP client. Do not use it in the browser: the key is a secret,
 * the server rejects `Origin` and does not send CORS headers.
 *
 * Actions are not called through this client. They are scheduled from a mutation
 * with `ctx.scheduler.runAt` and `idempotencyKey`. `action()` exists so the same
 * call shape can be written, and the server responds with 400.
 */
import { REPLAY_CUSTOM, type Args, type Json } from "./vitral";

export class VitralHttpError extends Error {
  readonly statusCode: number;
  readonly errorData: Json | undefined;
  /**
   * true only for the replay of a `{ custom }` mutation (400 `REPLAY_CUSTOM`): the mutation was applied
   * with that `idempotencyKey`, but the engine does not return its result. Do not retry it with another key.
   */
  readonly maybeApplied: boolean;

  constructor(statusCode: number, message: string, errorData?: Json) {
    super(message);
    this.name = "VitralHttpError";
    this.statusCode = statusCode;
    this.errorData = errorData;
    this.maybeApplied = statusCode === 400 && message === REPLAY_CUSTOM;
  }
}

interface SuccessBody {
  status: "success";
  value: Json;
  commit?: number;
  logLines?: unknown[];
}

interface ErrorBody {
  status: "error";
  errorMessage?: string;
  errorData?: Json;
  logLines?: unknown[];
}

export class VitralHttpClient {
  private readonly base: string;
  private readonly apiKey: string;

  constructor(url: string, options: { apiKey: string }) {
    this.base = httpBase(url);
    this.apiKey = options.apiKey;
  }

  query(path: string, args: Args): Promise<Json> {
    return this.call("query", path, args);
  }

  /**
   * `idempotencyKey` is only sent with a mutation. Without it, the body is unchanged.
   */
  mutation(path: string, args: Args, opts?: { idempotencyKey?: string }): Promise<Json> {
    return this.call("mutation", path, args, opts?.idempotencyKey);
  }

  /**
   * Runs a public action once and returns its value. Nothing is stored and the engine never retries
   * it; a caller that retries a failed call may run it twice. No `idempotencyKey` is sent.
   */
  action(path: string, args: Args): Promise<Json> {
    return this.call("action", path, args);
  }

  private async call(
    kind: "query" | "mutation" | "action",
    path: string,
    args: Args,
    idempotencyKey?: string,
  ): Promise<Json> {
    const payload: {
      path: string;
      args: Args;
      format: "json";
      idempotencyKey?: string;
    } = { path, args, format: "json" };
    if (idempotencyKey !== undefined) payload.idempotencyKey = idempotencyKey;
    const response = await fetch(`${this.base}/api/${kind}`, {
      method: "POST",
      headers: {
        authorization: `Bearer ${this.apiKey}`,
        "content-type": "application/json",
      },
      body: JSON.stringify(payload),
    });
    const text = await response.text();
    let body: SuccessBody | ErrorBody | null = null;
    if (text) {
      try {
        body = JSON.parse(text) as SuccessBody | ErrorBody;
      } catch {
        body = null;
      }
    }
    if (!response.ok || !body || body.status !== "success") {
      const message =
        body && body.status === "error" && body.errorMessage
          ? body.errorMessage
          : `error ${response.status}`;
      const errorData = body && body.status === "error" ? body.errorData : undefined;
      throw new VitralHttpError(response.status, message, errorData);
    }
    return body.value;
  }
}

function httpBase(url: string): string {
  const parsed = new URL(url);
  if (parsed.protocol === "ws:") parsed.protocol = "http:";
  if (parsed.protocol === "wss:") parsed.protocol = "https:";
  parsed.pathname = parsed.pathname.replace(/\/$/, "");
  parsed.search = "";
  parsed.hash = "";
  return parsed.toString().replace(/\/$/, "");
}
