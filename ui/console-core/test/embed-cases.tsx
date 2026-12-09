// Loaded by ui.test.ts after the DOM is registered. Not a test file on its own.
//
// Embedding: a host renders a page from its public entry with its own
// runtime (session handling) and render context (path, query, navigation),
// inside a `.vc-embed` container, with no console shell or router.

import { afterEach, describe, expect, test } from "bun:test";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useMemo, useState } from "react";
import {
  ConsoleRuntimeContext,
  LogsPage,
  type ConsoleRuntime,
  type LogEntry,
  type LogsClient,
  type LogsQuery,
  type ModuleRenderContext,
  type NavigateOptions,
} from "../src/ui/pages/logs";
import type { FetchLike } from "../src/client";
import { engineJson } from "./helpers";

const ROW: LogEntry = { id: 7, ts: "2026-12-01T10:00:00.000Z", execId: "exec-a", function: "charge", kind: "mutation", tenant: "acme", level: "error", message: "boom", ok: false };

/** The host's own router, kept in React state: the browser URL is never touched. */
function Host({ client, fetch, runtime, start, navigations }: {
  client?: LogsClient;
  fetch?: FetchLike;
  runtime: ConsoleRuntime;
  start: string;
  navigations: { to: string; options?: NavigateOptions }[];
}) {
  const [location, setLocation] = useState(() => new URL(start, "http://host.test"));
  const context = useMemo<ModuleRenderContext>(
    () => ({
      pathname: location.pathname,
      search: location.search,
      navigate(to, options) {
        navigations.push({ to, options });
        setLocation(new URL(to, "http://host.test"));
      },
    }),
    [location, navigations],
  );
  return (
    <ConsoleRuntimeContext.Provider value={runtime}>
      <div className="vc-embed" data-theme="light">
        <LogsPage context={context} client={client} fetch={fetch} />
      </div>
    </ConsoleRuntimeContext.Provider>
  );
}

afterEach(() => {
  cleanup();
  window.history.replaceState(null, "", "/");
});

describe("embedding a page without the shell", () => {
  test("the page reads the host's path and query and navigates through the host", async () => {
    window.history.replaceState(null, "", "/somewhere-else");
    const lists: LogsQuery[] = [];
    const client: LogsClient = {
      async list(query) {
        lists.push(query);
        return [ROW];
      },
      follow: () => new Promise<void>(() => undefined),
    };
    const navigations: { to: string; options?: NavigateOptions }[] = [];
    const runtime: ConsoleRuntime = { onUnauthorized() {}, async signOut() {} };
    render(<Host client={client} runtime={runtime} start="/ops/logs?level=error" navigations={navigations} />);

    await waitFor(() => expect(lists[0]).toEqual({ level: "error" }));
    expect(document.querySelector(".vc-embed .vc-page-logs")).not.toBeNull();
    // No shell around the page.
    expect(document.querySelector(".vc-shell, .vc-sidebar, nav")).toBeNull();

    fireEvent.change(screen.getByLabelText("Function"), { target: { value: "charge" } });
    fireEvent.click(screen.getByRole("button", { name: "Apply" }));
    await waitFor(() => expect(navigations).toHaveLength(1));
    expect(navigations[0]?.to).toBe("/ops/logs?function=charge&level=error");
    await waitFor(() => expect(lists.at(-1)).toEqual({ function: "charge", level: "error" }));
    // The host owns the URL: the console router never ran.
    expect(window.location.pathname).toBe("/somewhere-else");
  });

  test("a 401 goes to the host's session handler, not to the console's /login", async () => {
    window.history.replaceState(null, "", "/somewhere-else");
    let unauthorized = 0;
    const runtime: ConsoleRuntime = { onUnauthorized: () => (unauthorized += 1), async signOut() {} };
    const fetch: FetchLike = async () => engineJson(401, { error: { code: "unauthorized", message: "Not signed in." } });
    render(<Host fetch={fetch} runtime={runtime} start="/ops/logs" navigations={[]} />);

    await screen.findByRole("alert");
    expect(unauthorized).toBe(1);
    expect(window.location.pathname).toBe("/somewhere-else");
  });
});
