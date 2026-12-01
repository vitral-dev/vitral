// Loaded by ui.test.ts after the DOM is registered. Not a test file on its own.
//
// Panel smoke: the real OSS console UI against the real console server
// (in process) and a fake engine. Same path as a browser: /login, sign in,
// then the data browser through the console proxy.

import { afterEach, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { createSessionClient, type FetchLike } from "../src/client";
import { createConsoleDataAdapters } from "../src/client/data-adapter";
import { createOssConsole } from "../src/oss";
import { ConsoleApp } from "../src/ui/shell";
import { ADMIN_TOKEN, engineJson, mockEngine, ORIGIN, pageRequest, testServer } from "./helpers";

const fixtures = join(import.meta.dir, "../node_modules/@vitral-dev/data-browser/contract/fixtures");
const tables = JSON.parse(readFileSync(join(fixtures, "tables-response.json"), "utf8")) as unknown;

/** Managed-only words that must never appear on the open panel. */
const MANAGED_ONLY = [/\bbilling\b/i, /\bstripe\b/i, /app\s*sumo/i];

function fakeEngine() {
  return mockEngine((request) => {
    if (request.headers.get("authorization") !== `Bearer ${ADMIN_TOKEN}`) {
      return engineJson(401, { error: { code: "unauthorized", message: "no autorizado" } });
    }
    const path = new URL(request.url).pathname;
    if (path === "/admin/data/tables") return engineJson(200, tables);
    return engineJson(404, { error: { code: "not_found", message: "no encontrado" } });
  });
}

/** A browser-like transport: relative paths on the console origin, with a cookie jar. */
function browserFetch(app: ReturnType<typeof testServer>["app"]): FetchLike {
  let cookie = "";
  return async (input, init) => {
    const headers = new Headers(init?.headers);
    if (cookie) headers.set("cookie", cookie);
    const response = await app.fetch(new Request(`${ORIGIN}${input}`, { ...init, headers }), { clientAddress: "127.0.0.1" });
    const set = response.headers.get("set-cookie");
    if (set) cookie = set.split(";")[0] ?? "";
    return response;
  };
}

function go(path: string) {
  window.history.replaceState(null, "", path);
}

afterEach(() => {
  cleanup();
  go("/");
});

describe("panel smoke", () => {
  test("/login is the English sign-in page and names no managed-only product", async () => {
    const { app } = testServer(fakeEngine());
    const response = await app.fetch(pageRequest("/login"));
    expect(response.status).toBe(200);
    const html = await response.text();
    expect(html).toContain('<html lang="en"');
    expect(html).toContain("<title>Vitral console</title>");
    for (const pattern of MANAGED_ONLY) expect(html).not.toMatch(pattern);

    go("/login");
    render(<ConsoleApp console={createOssConsole()} session={createSessionClient({ fetch: browserFetch(app) })} />);
    expect(screen.getByRole("heading", { name: "Sign in to the console" })).toBeTruthy();
    const form = screen.getByLabelText("Admin token").closest("form");
    expect(form).not.toBeNull();
    expect(within(form as HTMLElement).getByRole("button", { name: "Sign in" })).toBeTruthy();
    expect(document.title).toBe("Sign in · Vitral console");
    const text = document.body.textContent ?? "";
    for (const pattern of MANAGED_ONLY) expect(text).not.toMatch(pattern);
  });

  test("sign in, then the data browser lists the engine's tables through the proxy", async () => {
    const { app, engine } = testServer(fakeEngine());
    const transport = browserFetch(app);
    go("/login");
    render(
      <ConsoleApp
        console={createOssConsole({ dataBrowser: { adapters: createConsoleDataAdapters({ fetch: transport }) } })}
        session={createSessionClient({ fetch: transport })}
      />,
    );
    fireEvent.change(screen.getByLabelText("Admin token"), { target: { value: ADMIN_TOKEN } });
    fireEvent.click(screen.getByRole("button", { name: "Sign in" }));
    await waitFor(() => expect(window.location.pathname).toBe("/data"));
    await screen.findByRole("navigation", { name: "Console" });
    await screen.findAllByText("deals");
    expect(document.querySelector(".vc-sidebar-foot")?.textContent).toBe("Self-hosted");
    // Every engine call came from the server, with the token only in the header.
    expect(engine.requests.length).toBeGreaterThan(1);
    for (const request of engine.requests) expect(request.url.startsWith("http://engine.test:8787/admin/data/")).toBe(true);
    expect(document.body.innerHTML).not.toContain(ADMIN_TOKEN);
  });
});
