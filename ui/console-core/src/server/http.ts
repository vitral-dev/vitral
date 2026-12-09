/** Small HTTP helpers shared by the console routes. */

import { CONSOLE_REQUEST_HEADER } from "../protocol";

export { CONSOLE_REQUEST_HEADER };

const SECURITY_HEADERS: Record<string, string> = {
  "x-content-type-options": "nosniff",
  "referrer-policy": "no-referrer",
  "x-frame-options": "DENY",
  "cross-origin-opener-policy": "same-origin",
  "cross-origin-resource-policy": "same-origin",
};

/**
 * Page policy. Scripts and styles come from this origin only. Inline style
 * attributes are allowed because the grid positions cells with them. Fonts
 * and logos may be `data:` URLs: the CSS bundle inlines them.
 */
export const CONTENT_SECURITY_POLICY = [
  "default-src 'self'",
  "script-src 'self'",
  "style-src 'self' 'unsafe-inline'",
  "img-src 'self' data:",
  "font-src 'self' data:",
  "connect-src 'self'",
  "object-src 'none'",
  "base-uri 'none'",
  "form-action 'self'",
  "frame-ancestors 'none'",
].join("; ");

export function withSecurityHeaders(response: Response): Response {
  for (const [name, value] of Object.entries(SECURITY_HEADERS)) {
    if (!response.headers.has(name)) response.headers.set(name, value);
  }
  return response;
}

export interface ErrorBody {
  error: { code: string; message: string };
}

export function json(status: number, body: unknown, init?: { headers?: HeadersInit }): Response {
  const headers = new Headers(init?.headers);
  headers.set("content-type", "application/json; charset=utf-8");
  headers.set("cache-control", "no-store");
  return new Response(JSON.stringify(body), { status, headers });
}

export function errorJson(status: number, code: string, message: string, init?: { headers?: HeadersInit }): Response {
  const body: ErrorBody = { error: { code, message } };
  return json(status, body, init);
}

/**
 * Cross-site guard for `/api/*`. The session cookie is `SameSite=Strict`;
 * on top of that, a request must carry the console header (a cross-origin
 * page cannot add it without a CORS preflight, which this server never
 * answers) and must not be a cross-site fetch by `Sec-Fetch-Site`.
 */
export function isSameOriginApiRequest(request: Request): boolean {
  if (request.headers.get(CONSOLE_REQUEST_HEADER) !== "1") return false;
  const site = request.headers.get("sec-fetch-site");
  if (site !== null && site !== "same-origin" && site !== "none") return false;
  return true;
}

/**
 * Pass an engine response on to the browser the way the console proxy does.
 * Only the headers the pages read come back from the engine. The body is
 * passed on as a stream, never buffered, so a log follow (NDJSON) reaches
 * the browser line by line (an engine `{"error":…}` line included). Set
 * `stream` for a streaming call (see `isStreamCall`).
 */
export function relayEngineResponse(upstream: Response, stream = false): Response {
  const headers = new Headers({ "cache-control": "no-store" });
  for (const name of ["content-type", "retry-after"]) {
    const value = upstream.headers.get(name);
    if (value !== null) headers.set(name, value);
  }
  // Asks a buffering reverse proxy (nginx and the like) to pass each line on as it comes.
  if (stream) headers.set("x-accel-buffering", "no");
  return new Response(upstream.body, { status: upstream.status, headers });
}

/** Read at most `limit` bytes of the body. `null` when it is larger. */
export async function readBody(request: Request, limit: number): Promise<ArrayBuffer | null> {
  const declared = request.headers.get("content-length");
  if (declared !== null && Number(declared) > limit) return null;
  if (!request.body) return new ArrayBuffer(0);
  const reader = request.body.getReader();
  const chunks: Uint8Array[] = [];
  let size = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    size += value.byteLength;
    if (size > limit) {
      await reader.cancel().catch(() => undefined);
      return null;
    }
    chunks.push(value);
  }
  const out = new Uint8Array(size);
  let offset = 0;
  for (const chunk of chunks) {
    out.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return out.buffer;
}

/** Fixed-window counter of failed attempts per key. */
export class AttemptLimiter {
  private readonly windows = new Map<string, { start: number; count: number }>();

  constructor(
    private readonly max: number,
    private readonly windowMs: number,
    private readonly now: () => number = () => Date.now(),
  ) {}

  /** Seconds until `key` may try again, or 0 when it may try now. */
  retryAfter(key: string): number {
    const entry = this.current(key);
    if (!entry || entry.count < this.max) return 0;
    return Math.max(1, Math.ceil((entry.start + this.windowMs - this.now()) / 1000));
  }

  fail(key: string): void {
    const entry = this.current(key);
    if (entry) entry.count += 1;
    else this.windows.set(key, { start: this.now(), count: 1 });
    if (this.windows.size > 10_000) this.prune();
  }

  reset(key: string): void {
    this.windows.delete(key);
  }

  private current(key: string): { start: number; count: number } | undefined {
    const entry = this.windows.get(key);
    if (entry && entry.start + this.windowMs <= this.now()) {
      this.windows.delete(key);
      return undefined;
    }
    return entry;
  }

  private prune(): void {
    const at = this.now();
    for (const [key, entry] of this.windows) if (entry.start + this.windowMs <= at) this.windows.delete(key);
  }
}
