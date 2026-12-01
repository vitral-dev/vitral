import { createConsoleServer, type ConsoleServerOptions } from "../src/server";

export const ADMIN_TOKEN = "adm-0123456789abcdef-SECRET-TOKEN";
export const SESSION_SECRET = "test-session-secret-0123456789abcdef-0123456789";
export const ENGINE_URL = "http://engine.test:8787";
export const ORIGIN = "http://console.test";

/** Headers the console UI sends on every `/api/*` call. */
export const UI_HEADERS = { "x-vitral-console": "1" } as const;

export interface RecordedRequest {
  method: string;
  url: string;
  headers: Record<string, string>;
  body: string;
}

export type EngineHandler = (request: Request, recorded: RecordedRequest) => Response | Promise<Response>;

/** A fake engine that records every request it gets. */
export function mockEngine(handler: EngineHandler = defaultEngine) {
  const requests: RecordedRequest[] = [];
  const fetch = async (request: Request): Promise<Response> => {
    const recorded: RecordedRequest = {
      method: request.method,
      url: request.url,
      headers: Object.fromEntries(request.headers.entries()),
      body: request.body ? await request.clone().text() : "",
    };
    requests.push(recorded);
    return handler(request, recorded);
  };
  return { fetch, requests };
}

export function defaultEngine(request: Request): Response {
  const auth = request.headers.get("authorization");
  if (auth !== `Bearer ${ADMIN_TOKEN}`) return engineJson(401, { error: { code: "unauthorized", message: "no autorizado" } });
  return engineJson(200, { tables: [], skipped: [], serverTime: "2026-12-01T00:00:00Z" });
}

export function engineJson(status: number, body: unknown, headers: Record<string, string> = {}): Response {
  return new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json", ...headers } });
}

export function testServer(engine = mockEngine(), overrides: Partial<ConsoleServerOptions> = {}) {
  const app = createConsoleServer({
    engineUrl: ENGINE_URL,
    sessionSecret: SESSION_SECRET,
    secureCookies: true,
    engineFetch: engine.fetch,
    ...overrides,
  });
  return { app, engine };
}

export function apiRequest(path: string, init: RequestInit & { cookie?: string } = {}): Request {
  const headers = new Headers(init.headers);
  for (const [name, value] of Object.entries(UI_HEADERS)) if (!headers.has(name)) headers.set(name, value);
  if (init.cookie) headers.set("cookie", init.cookie);
  return new Request(`${ORIGIN}${path}`, { ...init, headers });
}

export function pageRequest(path: string, cookie?: string): Request {
  return new Request(`${ORIGIN}${path}`, { headers: cookie ? { cookie } : {} });
}

/** Sign in and return the `name=value` pair to send back as `Cookie`. */
export async function signIn(app: ReturnType<typeof testServer>["app"], token = ADMIN_TOKEN): Promise<string> {
  const response = await app.fetch(apiRequest("/api/session", { method: "POST", body: JSON.stringify({ token }) }));
  if (response.status !== 200) throw new Error(`sign-in failed: ${response.status}`);
  return cookiePair(response);
}

export function cookiePair(response: Response): string {
  const header = response.headers.get("set-cookie");
  if (!header) throw new Error("no Set-Cookie");
  return header.split(";")[0] ?? "";
}
