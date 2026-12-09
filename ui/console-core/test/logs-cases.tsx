// Loaded by ui.test.ts after the DOM is registered. Not a test file on its own.
//
// The Logs page: filters in the URL, the list, empty and error states, the
// `after` page control, and Live (follow) against a fake client; then one
// pass through the real console server with a streaming fake engine.

import { afterEach, describe, expect, test } from "bun:test";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { createSessionClient, LogsRequestError, type FetchLike, type FollowHandlers, type LogEntry, type LogsClient, type LogsQuery } from "../src/client";
import { createOssConsole } from "../src/oss";
import { createConsole } from "../src/registry";
import { ConsoleApp } from "../src/ui/shell";
import { logsModule } from "../src/ui/pages/logs";
import { ADMIN_TOKEN, engineJson, mockEngine, ORIGIN, testServer } from "./helpers";

const ROWS: LogEntry[] = [
  { id: 1, ts: "2026-12-01T10:00:00.100Z", execId: "exec-a", function: "listDeals", kind: "query", tenant: "acme", level: "debug", message: "cache miss", ok: true },
  { id: 2, ts: "2026-12-01T10:00:01.200Z", execId: "exec-b", function: "charge", kind: "mutation", tenant: "acme", level: "log", message: "charging order 17", ok: true },
  { id: 3, ts: "2026-12-01T10:00:02.300Z", execId: "exec-b", function: "charge", kind: "mutation", tenant: "acme", level: "info", message: "using key [redacted] for the provider", ok: true },
  { id: 4, ts: "2026-12-01T10:00:03.400Z", execId: "exec-c", function: "syncInbox", kind: "action", tenant: null, level: "warn", message: `slow provider ${"x".repeat(600)} end-of-line`, ok: true },
  { id: 5, ts: "2026-12-01T10:00:04.500Z", execId: "exec-d", function: "http:POST /hook", kind: "httpAction", tenant: "beta", level: "error", message: "Uncaught Error: boom\n    at handler", ok: false },
];

interface FollowCall {
  query: LogsQuery;
  handlers: FollowHandlers;
  finish: (error?: unknown) => void;
}

function fakeClient(list: (query: LogsQuery) => Promise<LogEntry[]> = async () => ROWS) {
  const lists: LogsQuery[] = [];
  const follows: FollowCall[] = [];
  const client: LogsClient = {
    list(query) {
      lists.push(query);
      return list(query);
    },
    follow(query, handlers) {
      return new Promise<void>((resolve, reject) => {
        const finish = (error?: unknown) => (error === undefined ? resolve() : reject(error));
        handlers.signal.addEventListener("abort", () => resolve(), { once: true });
        follows.push({ query, handlers, finish });
      });
    },
  };
  return { client, lists, follows };
}

function go(path: string) {
  window.history.replaceState(null, "", path);
}

const session = createSessionClient({ fetch: async () => engineJson(200, { authenticated: true }) });

function renderLogs(client: LogsClient, path = "/logs") {
  go(path);
  return render(<ConsoleApp console={createConsole({ modules: [logsModule({ client })] })} session={session} />);
}

function bodyRows(): HTMLElement[] {
  return [...document.querySelectorAll<HTMLElement>("tbody tr")];
}

afterEach(() => {
  cleanup();
  go("/");
});

describe("logs page", () => {
  test("the OSS console lists Logs after the data browser (then Env vars, Keys, SQL readers, and Metrics) and keeps /data home", async () => {
    go("/logs");
    const { client } = fakeClient();
    render(<ConsoleApp console={createOssConsole({ logs: { client } })} session={session} />);
    const nav = screen.getByRole("navigation", { name: "Console" });
    const links = within(nav).getAllByRole("link");
    expect(links.map((link) => link.textContent)).toEqual(["Data browser", "Logs", "Env vars", "Keys", "SQL readers", "Metrics"]);
    expect(links[1]?.getAttribute("aria-current")).toBe("page");
    expect(screen.getAllByRole("heading", { level: 1 }).map((heading) => heading.textContent)).toEqual(["Logs"]);
    expect(document.title).toBe("Logs · Vitral console");
    await waitFor(() => expect(bodyRows()).toHaveLength(5));
  });

  test("shows a fixture of mixed levels with time, level, function, kind, tenant, call, result, and the full message", async () => {
    const { client, lists } = fakeClient();
    renderLogs(client);
    await waitFor(() => expect(bodyRows()).toHaveLength(5));
    expect(lists).toEqual([{}]);
    const headers = [...document.querySelectorAll("thead th")].map((cell) => cell.textContent);
    expect(headers).toEqual(["Time (UTC)", "Level", "Function", "Kind", "Tenant", "Call", "Result", "Message"]);

    const cells = (row: HTMLElement | undefined) => [...(row?.querySelectorAll("td") ?? [])].map((cell) => cell.textContent);
    const rows = bodyRows();
    expect(cells(rows[2])).toEqual(["2026-12-01 10:00:02.300", "info", "charge", "mutation", "acme", "exec-b", "ok", "using key [redacted] for the provider"]);
    expect(cells(rows[3])?.[4]).toBe("none");
    expect(cells(rows[4])?.slice(1, 7)).toEqual(["error", "http:POST /hook", "httpAction", "beta", "exec-d", "failed"]);
    expect(rows.map((row) => row.querySelector(".vc-log-level")?.textContent)).toEqual(["debug", "log", "info", "warn", "error"]);
    expect(rows[4]?.className).toContain("vc-log-error");
    expect(rows[2]?.querySelector("time")?.getAttribute("datetime")).toBe("2026-12-01T10:00:02.300Z");
    // Long and multi-line messages are not cut.
    expect(rows[3]?.querySelector(".vc-log-message")?.textContent).toBe(ROWS[3]?.message);
    expect(rows[4]?.querySelector(".vc-log-message pre")?.textContent).toBe("Uncaught Error: boom\n    at handler");
    // The table is read-only: no write controls.
    expect(screen.queryByRole("button", { name: /delete|edit|save/i })).toBeNull();
  });

  test("filters come from the URL, fill the form, and Apply writes them back (dropping `after`)", async () => {
    const { client, lists } = fakeClient();
    renderLogs(client, "/logs?function=charge&level=warn&after=3&evil=1");
    await waitFor(() => expect(lists).toEqual([{ function: "charge", level: "warn", after: "3" }]));
    const form = screen.getByRole("search", { name: "Log filters" });
    expect((within(form).getByLabelText("Function") as HTMLInputElement).value).toBe("charge");
    expect((within(form).getByLabelText("Level") as HTMLSelectElement).value).toBe("warn");

    fireEvent.change(within(form).getByLabelText("Tenant"), { target: { value: "acme" } });
    fireEvent.change(within(form).getByLabelText("Since"), { target: { value: "2h" } });
    fireEvent.change(within(form).getByLabelText("Limit"), { target: { value: "50" } });
    fireEvent.change(within(form).getByLabelText("Level"), { target: { value: "error" } });
    fireEvent.click(within(form).getByRole("button", { name: "Apply" }));
    await waitFor(() => expect(window.location.search).toBe("?function=charge&tenant=acme&level=error&since=2h&limit=50"));
    await waitFor(() => expect(lists.at(-1)).toEqual({ function: "charge", tenant: "acme", level: "error", since: "2h", limit: "50" }));

    fireEvent.click(screen.getByRole("button", { name: "Reset" }));
    await waitFor(() => expect(window.location.search).toBe(""));
    await waitFor(() => expect(lists.at(-1)).toEqual({}));
  });

  test("a limit that is not a number is caught in the form", async () => {
    const { client, lists } = fakeClient();
    renderLogs(client);
    await waitFor(() => expect(lists).toHaveLength(1));
    fireEvent.change(screen.getByLabelText("Limit"), { target: { value: "lots" } });
    fireEvent.click(screen.getByRole("button", { name: "Apply" }));
    expect((await screen.findByRole("alert")).textContent).toContain("whole number");
    expect(window.location.search).toBe("");
    expect(lists).toHaveLength(1);
  });

  test("empty states: no lines at all, and no lines for a filter", async () => {
    const { client } = fakeClient(async () => []);
    renderLogs(client);
    expect(await screen.findByText(/No log lines yet/)).toBeTruthy();
    cleanup();
    renderLogs(fakeClient(async () => []).client, "/logs?function=nothing");
    expect(await screen.findByText("No log lines match these filters.")).toBeTruthy();
    expect(document.querySelector("table")).toBeNull();
  });

  test("errors: a rejected filter shows the engine's text as returned; an unreachable engine says so", async () => {
    const detail = 'level: "loud" (debug, log, info, warn, error)';
    renderLogs(fakeClient(async () => Promise.reject(new LogsRequestError("bad_request", 400, detail))).client, "/logs?level=loud");
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("The engine rejected these filters.");
    expect(alert.textContent).toContain(detail);
    cleanup();
    renderLogs(fakeClient(async () => Promise.reject(new LogsRequestError("unreachable", 502, "The console cannot reach the engine."))).client);
    expect((await screen.findByRole("alert")).textContent).toContain("The console cannot reach the engine.");
  });

  test("Newer lines pages forward with the engine's id cursor; Latest goes back", async () => {
    const { client, lists } = fakeClient(async (query) => (query.after ? [] : ROWS));
    renderLogs(client, "/logs?level=info");
    await waitFor(() => expect(bodyRows()).toHaveLength(5));
    fireEvent.click(screen.getByRole("button", { name: "Newer lines" }));
    await waitFor(() => expect(window.location.search).toBe("?level=info&after=5"));
    await waitFor(() => expect(lists.at(-1)).toEqual({ level: "info", after: "5" }));
    expect(await screen.findByText(/No lines after #5 yet/)).toBeTruthy();
    expect((screen.getByRole("button", { name: "Newer lines" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "Latest" }));
    await waitFor(() => expect(window.location.search).toBe("?level=info"));
  });

  test("Live starts a follow with the filters, appends lines, and turning it off aborts it", async () => {
    const { client, follows } = fakeClient(async () => ROWS.slice(0, 2));
    renderLogs(client, "/logs?function=charge&after=2");
    await waitFor(() => expect(bodyRows()).toHaveLength(2));
    const live = screen.getByRole("button", { name: "Live" });
    expect(live.getAttribute("aria-pressed")).toBe("false");

    fireEvent.click(live);
    await waitFor(() => expect(follows).toHaveLength(1));
    const call = follows[0] as FollowCall;
    expect(call.query).toEqual({ function: "charge", after: "2" }); // the client drops `after` for a follow
    expect(live.getAttribute("aria-pressed")).toBe("true");
    expect(screen.getByRole("status").textContent).toBe("Live: connecting…");
    act(() => call.handlers.onOpen?.());
    expect(screen.getByRole("status").textContent).toContain("Live: following new lines");
    expect(await screen.findByText("No lines yet. New lines appear here while Live is on.")).toBeTruthy();

    act(() => call.handlers.onRows(ROWS.slice(1, 3)));
    await waitFor(() => expect(bodyRows()).toHaveLength(2));
    act(() => call.handlers.onRows(ROWS.slice(3)));
    await waitFor(() => expect(bodyRows().map((row) => row.dataset.logId)).toEqual(["2", "3", "4", "5"]));
    expect((screen.getByRole("button", { name: "Newer lines" }) as HTMLButtonElement).disabled).toBe(true);

    fireEvent.click(live);
    expect(call.handlers.signal.aborted).toBe(true);
    expect(live.getAttribute("aria-pressed")).toBe("false");
    expect(screen.getByRole("status").textContent).toBe("Live stopped.");
    // The followed lines stay on screen.
    expect(bodyRows()).toHaveLength(4);
  });

  test("Live keeps only the newest rows and reports a stream error", async () => {
    const { client, follows } = fakeClient(async () => []);
    go("/logs");
    render(<ConsoleApp console={createConsole({ modules: [logsModule({ client, maxLiveRows: 3 })] })} session={session} />);
    await screen.findByText(/No log lines yet/);
    fireEvent.click(screen.getByRole("button", { name: "Live" }));
    await waitFor(() => expect(follows).toHaveLength(1));
    const call = follows[0] as FollowCall;
    act(() => {
      call.handlers.onOpen?.();
      call.handlers.onRows(ROWS);
    });
    await waitFor(() => expect(bodyRows().map((row) => row.dataset.logId)).toEqual(["3", "4", "5"]));
    expect(screen.getByRole("status").textContent).toContain("showing the latest 3");
    await act(async () => call.finish(new LogsRequestError("stream", null, "internal error")));
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("The engine stopped the live stream after an error.");
    expect(alert.textContent).toContain("internal error");
    expect(screen.getByRole("button", { name: "Live" }).getAttribute("aria-pressed")).toBe("false");
  });

  test("leaving the page aborts a follow", async () => {
    const { client, follows } = fakeClient();
    const view = renderLogs(client);
    await waitFor(() => expect(bodyRows()).toHaveLength(5));
    fireEvent.click(screen.getByRole("button", { name: "Live" }));
    await waitFor(() => expect(follows).toHaveLength(1));
    view.unmount();
    expect(follows[0]?.handlers.signal.aborted).toBe(true);
  });
});

describe("logs page through the console server", () => {
  /** A browser-like transport: relative paths on the console origin, with a cookie jar and the request's signal. */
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

  test("list, then Live over NDJSON; turning Live off cancels the engine stream", async () => {
    const encoder = new TextEncoder();
    const feed: { push?: (row: LogEntry) => void; cancelled: boolean; aborted: boolean } = { cancelled: false, aborted: false };
    const engine = mockEngine((request) => {
      if (request.headers.get("authorization") !== `Bearer ${ADMIN_TOKEN}`) return new Response(null, { status: 401, headers: { "www-authenticate": "Bearer" } });
      const url = new URL(request.url);
      if (url.pathname === "/admin/data/tables") return engineJson(200, { tables: [] });
      if (url.pathname !== "/admin/logs") return new Response(null, { status: 404 });
      if (url.searchParams.get("follow") !== "1") return engineJson(200, { logs: ROWS.slice(0, 2) });
      request.signal.addEventListener("abort", () => (feed.aborted = true));
      const stream = new ReadableStream<Uint8Array>({
        start(controller) {
          feed.push = (row) => controller.enqueue(encoder.encode(`${JSON.stringify(row)}\n`));
          controller.enqueue(encoder.encode(ROWS.slice(0, 2).map((row) => `${JSON.stringify(row)}\n`).join("")));
        },
        cancel() {
          feed.cancelled = true;
        },
      });
      return new Response(stream, { headers: { "content-type": "application/x-ndjson" } });
    });
    const { app } = testServer(engine);
    const transport = browserFetch(app);
    const signedIn = createSessionClient({ fetch: transport });
    expect((await signedIn.signIn(ADMIN_TOKEN)).ok).toBe(true);

    go("/logs");
    render(<ConsoleApp console={createOssConsole({ logs: { fetch: transport } })} session={signedIn} />);
    await waitFor(() => expect(bodyRows()).toHaveLength(2));

    fireEvent.click(screen.getByRole("button", { name: "Live" }));
    await waitFor(() => expect(screen.getByRole("status").textContent).toContain("Live: following new lines"));
    await waitFor(() => expect(bodyRows()).toHaveLength(2));
    feed.push?.(ROWS[4] as LogEntry);
    await waitFor(() => expect(bodyRows().map((row) => row.dataset.logId)).toEqual(["1", "2", "5"]));

    fireEvent.click(screen.getByRole("button", { name: "Live" }));
    await waitFor(() => expect(feed.cancelled || feed.aborted).toBe(true));
    // Every engine call came from the server; the token never reached the page.
    for (const request of engine.requests) expect(request.url.startsWith("http://engine.test:8787/admin/")).toBe(true);
    expect(document.body.innerHTML).not.toContain(ADMIN_TOKEN);
  });
});

describe("logs page with a fixed tenant", () => {
  const ACME_ROWS = ROWS.filter((row) => row.tenant === "acme");

  function renderFixed(client: LogsClient, path = "/logs") {
    go(path);
    return render(<ConsoleApp console={createConsole({ modules: [logsModule({ client, fixedTenant: "acme" })] })} session={session} />);
  }

  test("default: the tenant filter, the tenant column, and no tenant note", async () => {
    const { client } = fakeClient();
    renderLogs(client);
    await waitFor(() => expect(bodyRows()).toHaveLength(5));
    expect(within(screen.getByRole("search", { name: "Log filters" })).getByLabelText("Tenant")).toBeTruthy();
    expect([...document.querySelectorAll("thead th")].map((cell) => cell.textContent)).toContain("Tenant");
    expect(screen.queryByRole("note")).toBeNull();
  });

  test("every request carries the tenant; the filter and column are hidden; a note says what is shown", async () => {
    const { client, lists } = fakeClient(async () => ACME_ROWS);
    renderFixed(client);
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    expect(lists).toEqual([{ tenant: "acme" }]);
    const form = screen.getByRole("search", { name: "Log filters" });
    expect(within(form).queryByLabelText("Tenant")).toBeNull();
    expect([...document.querySelectorAll("thead th")].map((cell) => cell.textContent)).toEqual(["Time (UTC)", "Level", "Function", "Kind", "Call", "Result", "Message"]);
    expect(document.querySelector(".vc-log-tenant")).toBeNull();
    const note = screen.getByRole("note");
    expect(note.textContent).toBe("Lines are limited to tenant acme. Lines without a tenant are not shown.");
    expect(note.querySelector("code")?.textContent).toBe("acme");
  });

  test("filters and paging never write `tenant` to the URL, and a tenant in the URL is ignored", async () => {
    const { client, lists, follows } = fakeClient(async (query) => (query.after ? [] : ACME_ROWS));
    renderFixed(client, "/logs?tenant=beta&level=info");
    await waitFor(() => expect(lists).toEqual([{ level: "info", tenant: "acme" }]));

    const form = screen.getByRole("search", { name: "Log filters" });
    fireEvent.change(within(form).getByLabelText("Function"), { target: { value: "charge" } });
    fireEvent.click(within(form).getByRole("button", { name: "Apply" }));
    await waitFor(() => expect(window.location.search).toBe("?function=charge&level=info"));
    await waitFor(() => expect(lists.at(-1)).toEqual({ function: "charge", level: "info", tenant: "acme" }));

    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    fireEvent.click(screen.getByRole("button", { name: "Newer lines" }));
    await waitFor(() => expect(window.location.search).toBe("?function=charge&level=info&after=3"));
    await waitFor(() => expect(lists.at(-1)).toEqual({ function: "charge", level: "info", after: "3", tenant: "acme" }));
    fireEvent.click(screen.getByRole("button", { name: "Latest" }));
    await waitFor(() => expect(window.location.search).toBe("?function=charge&level=info"));

    fireEvent.click(within(screen.getByRole("search", { name: "Log filters" })).getByRole("button", { name: "Reset" }));
    await waitFor(() => expect(window.location.search).toBe(""));
    await waitFor(() => expect(lists.at(-1)).toEqual({ tenant: "acme" }));

    fireEvent.click(screen.getByRole("button", { name: "Live" }));
    await waitFor(() => expect(follows).toHaveLength(1));
    expect(follows[0]?.query).toEqual({ tenant: "acme" });
    expect(window.location.search).not.toContain("tenant");
  });

  test("the empty text names the tenant and says lines without one are not shown", async () => {
    renderFixed(fakeClient(async () => []).client);
    expect(await screen.findByText("No log lines for tenant acme yet. Lines without a tenant are not shown here.")).toBeTruthy();
    cleanup();
    // Another filter on top still reads as a filter.
    renderFixed(fakeClient(async () => []).client, "/logs?function=nothing");
    expect(await screen.findByText("No log lines match these filters.")).toBeTruthy();
  });
});
