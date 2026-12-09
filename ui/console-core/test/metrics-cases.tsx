// Loaded by ui.test.ts after the DOM is registered. Not a test file on its own.
//
// The Metrics page: the main sections of a snapshot, the "not configured",
// 404, and 401 explanations, Refresh and auto-refresh, no reset control;
// then one pass through the real console server with a fake engine that
// checks the metrics token arrives only from the server.

import { afterEach, describe, expect, test } from "bun:test";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { createSessionClient, MetricsRequestError, parseMetricsSnapshot, type FetchLike, type MetricsClient } from "../src/client";
import { createOssConsole } from "../src/oss";
import { createConsole } from "../src/registry";
import { ConsoleApp } from "../src/ui/shell";
import { metricsModule } from "../src/ui/pages/metrics";
import { METRICS_TOKEN, metricsEngine, metricsSnapshot } from "./metrics-engine";
import { ADMIN_TOKEN, engineJson, ORIGIN, testServer } from "./helpers";

function fakeClient(answers: (() => unknown)[] = [() => metricsSnapshot()]) {
  let calls = 0;
  const client: MetricsClient = {
    async snapshot() {
      const answer = answers[Math.min(calls, answers.length - 1)] ?? (() => metricsSnapshot());
      calls += 1;
      const value = answer();
      if (value instanceof Error) throw value;
      return parseMetricsSnapshot(value);
    },
  };
  return {
    client,
    get calls() {
      return calls;
    },
  };
}

function go(path: string) {
  window.history.replaceState(null, "", path);
}

const session = createSessionClient({ fetch: async () => engineJson(200, { authenticated: true }) });

function renderMetrics(client: MetricsClient, refreshIntervalMs?: number) {
  go("/metrics");
  return render(<ConsoleApp console={createConsole({ modules: [metricsModule({ client, refreshIntervalMs })] })} session={session} />);
}

function region(name: string): HTMLElement {
  return screen.getByRole("region", { name });
}

function stat(container: HTMLElement, label: string): string {
  const term = within(container).getAllByText(label).find((item) => item.tagName === "DT");
  return term?.nextElementSibling?.textContent ?? "";
}

/** No control on the page may reset the engine's metrics. */
function expectNoReset() {
  const controls = [...screen.queryAllByRole("button"), ...screen.queryAllByRole("link"), ...document.querySelectorAll("form")];
  for (const control of controls) expect(`${control.textContent} ${control.getAttribute("aria-label") ?? ""}`).not.toMatch(/reset|clear|zero/i);
  expect(document.body.textContent).not.toMatch(/reset (the |all )?metrics/i);
}

afterEach(() => {
  cleanup();
  go("/");
});

describe("metrics page", () => {
  test("the OSS console lists Metrics last and keeps /data home", async () => {
    go("/metrics");
    const { client } = fakeClient();
    const definition = createOssConsole({ metrics: { client } });
    expect(definition.home).toBe("/data");
    render(<ConsoleApp console={definition} session={session} />);
    const nav = screen.getByRole("navigation", { name: "Console" });
    const links = within(nav).getAllByRole("link");
    expect(links.map((link) => link.textContent)).toEqual(["Data browser", "Logs", "Env vars", "Keys", "SQL readers", "Metrics"]);
    expect(links[5]?.getAttribute("aria-current")).toBe("page");
    expect(screen.getAllByRole("heading", { level: 1 }).map((heading) => heading.textContent)).toEqual(["Metrics"]);
    expect(document.title).toBe("Metrics · Vitral console");
    await screen.findByRole("region", { name: "Job queue" });
  });

  test("a snapshot renders the job queue, pressure, alerts, latency quantiles, tenants, limits, and counters", async () => {
    const { client } = fakeClient();
    renderMetrics(client);
    const jobs = await screen.findByRole("region", { name: "Job queue" });
    expect(stat(jobs, "Pending")).toBe("17");
    expect(stat(jobs, "Due now")).toBe("5");
    expect(stat(jobs, "Running")).toBe("2");
    expect(stat(jobs, "Oldest due job waiting")).toBe("2 min 5 s");

    const pressure = region("Pressure and CPU");
    expect(stat(pressure, "CPU (share of all cores)")).toBe("42 %");
    expect(stat(pressure, "Waiting for an isolate")).toBe("3");
    expect(stat(pressure, "Process CPU time")).toBe("12.5 s");

    const alerts = region("Alerts");
    const firing = within(alerts).getByRole("table", { name: "Firing alerts" });
    expect([...firing.querySelectorAll("tbody td")].map((cell) => cell.textContent)).toEqual(["error_rate", "acme", "0.125", "1 min 35 s"]);
    expect(stat(alerts, "Notifiers")).toBe("log, webhook");
    expect(within(alerts).getByRole("note", { name: "Last alert delivery error" }).textContent).toContain("webhook: 500");

    // The main latency table: quantiles and count per path; empty histograms are hidden by default.
    const latency = within(region("Latency")).getByRole("table", { name: "Latency" });
    const exec = latency.querySelector<HTMLElement>('tr[data-histogram="isolate_exec.client"]');
    expect([...(exec?.querySelectorAll("td") ?? [])].map((cell) => cell.textContent)).toEqual([
      "Function execution isolate_exec",
      "client",
      "118",
      "1.0 ms",
      "2.5 ms",
      "5.0 ms",
      "6.4 ms",
    ]);
    expect(latency.querySelector('tr[data-histogram="mutation_total.job"]')?.querySelector("td:nth-child(6)")?.textContent).toBe("50.0 ms");
    expect(latency.querySelector('tr[data-histogram="commit_lock_wait.client"]')).toBeNull();
    // Raw buckets are not the view.
    expect(document.body.textContent).not.toContain("bounds_us");
    fireEvent.click(within(region("Latency")).getByLabelText(/Show histograms with no samples/));
    expect(within(region("Latency")).getByRole("table", { name: "Latency" }).querySelector('tr[data-histogram="commit_lock_wait.client"]')).not.toBeNull();

    const tenants = within(region("Busiest tenants")).getByRole("table", { name: "Busiest tenants" });
    const acme = tenants.querySelector<HTMLElement>('tr[data-tenant="acme"]');
    expect(acme?.querySelector("td:nth-child(2)")?.textContent).toBe("900");
    expect(acme?.querySelector("td:nth-child(3)")?.textContent).toBe("4");
    expect(acme?.querySelector("td:nth-child(4)")?.textContent).toBe("1.5 s");
    expect(acme?.querySelector("td:last-child")?.textContent).toBe("mutations: 6");
    // Engine tenant labels are shown as returned.
    expect(tenants.querySelector('tr[data-tenant="(no tenant)"]')).not.toBeNull();
    expect(within(region("Busiest tenants")).getByText("Tenants tracked: 3")).toBeTruthy();

    const limits = region("Limits");
    expect(stat(limits, "Enforced")).toBe("yes");
    expect(stat(limits, "Tenants with their own limits")).toBe("2");

    const counters = within(region("Counters")).getByRole("table", { name: "Counters" });
    expect(counters.querySelector('tr[data-counter="client_calls"] td:last-child')?.textContent).toBe("1,234");
    expect(counters.querySelector('tr[data-counter="isolate_overflow"]')).toBeNull();
    fireEvent.click(within(region("Counters")).getByLabelText(/Show counters at zero/));
    expect(within(region("Counters")).getByRole("table", { name: "Counters" }).querySelector('tr[data-counter="isolate_overflow"]')).not.toBeNull();

    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.getByRole("status").textContent).toMatch(/^Updated at \d{2}:\d{2}:\d{2}$/);
    expectNoReset();
  });

  test("a sparse snapshot (alerts off, no queue, empty histograms) still renders", async () => {
    const { client } = fakeClient([() => ({ alerts: { enabled: false }, extra: { jobs_error: "could not read the queue" }, counters: { a: 0 } })]);
    renderMetrics(client);
    const jobs = await screen.findByRole("region", { name: "Job queue" });
    expect(within(jobs).getByRole("alert").textContent).toContain("could not read the queue");
    expect(within(region("Alerts")).getByText(/Alerts are off on the engine/)).toBeTruthy();
    expect(within(region("Latency")).getByText("The engine did not report any histogram.")).toBeTruthy();
    expect(within(region("Busiest tenants")).getByText("The engine did not report tenants.")).toBeTruthy();
    expect(within(region("Counters")).getByText("Every counter is at zero.")).toBeTruthy();
  });

  for (const [label, error, title, detail] of [
    [
      "not configured on the console",
      new MetricsRequestError("not_configured", 503, "Metrics are not configured on this console. Set VITRAL_METRICS_TOKEN (16+ characters) on the console, with the same value as the engine."),
      "Metrics are not configured on this console.",
      "Metrics are not configured on this console. Set VITRAL_METRICS_TOKEN (16+ characters) on the console, with the same value as the engine.",
    ],
    ["off on the engine (404)", new MetricsRequestError("disabled", 404, "The engine has no metrics endpoint (it answered 404)."), "The engine does not serve metrics.", "The engine has no metrics endpoint (it answered 404)."],
    ["a token the engine rejects (401)", new MetricsRequestError("token_rejected", 502, "The engine rejected the console's metrics token (it answered 401)."), "The engine rejected the console's metrics token.", "The engine rejected the console's metrics token (it answered 401)."],
  ] as const) {
    test(`metrics ${label}: an English explanation and the server's text as returned`, async () => {
      const { client } = fakeClient([() => error]);
      renderMetrics(client);
      const alert = await screen.findByRole("alert");
      expect(alert.querySelector(".vc-keys-error-title")?.textContent).toBe(title);
      expect(alert.textContent).toContain("Set the same value on the engine and on the console");
      expect(alert.textContent).toContain("The browser never receives this token.");
      expect(alert.querySelector("pre")?.textContent).toBe(detail);
      expect(screen.queryByRole("region", { name: "Job queue" })).toBeNull();
      expectNoReset();
    });
  }

  test("a session 401 says to sign in again and calls the host's handler", async () => {
    let unauthorized = 0;
    const client = (await import("../src/client")).createMetricsClient({
      fetch: async () => engineJson(401, { error: { code: "unauthorized", message: "Not signed in." } }),
      onUnauthorized: () => (unauthorized += 1),
    });
    renderMetrics(client);
    expect((await screen.findByRole("alert")).textContent).toContain("Your session ended. Sign in again.");
    expect(unauthorized).toBe(1);
  });

  test("Refresh reads again; a later failure keeps the last numbers with a note", async () => {
    const fake = fakeClient([() => metricsSnapshot(), () => ({ ...metricsSnapshot(), extra: { jobs_pending: 99, jobs_due: 0, jobs_running: 0, oldest_due_job_ms: 0 } }), () => new MetricsRequestError("engine", 500, "internal error")]);
    renderMetrics(fake.client);
    const jobs = await screen.findByRole("region", { name: "Job queue" });
    expect(stat(jobs, "Pending")).toBe("17");
    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    await waitFor(() => expect(stat(region("Job queue"), "Pending")).toBe("99"));
    await waitFor(() => expect(screen.getByRole("button", { name: "Refresh" }).hasAttribute("disabled")).toBe(false));
    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("The engine answered HTTP 500.");
    expect(alert.textContent).toContain("The numbers below are from the last successful refresh.");
    expect(alert.querySelector("pre")?.textContent).toBe("internal error");
    expect(stat(region("Job queue"), "Pending")).toBe("99");
    expect(fake.calls).toBe(3);
  });

  test("auto-refresh is off by default, polls when turned on, and stops when turned off", async () => {
    const fake = fakeClient();
    renderMetrics(fake.client, 1000);
    await screen.findByRole("region", { name: "Job queue" });
    const toggle = screen.getByLabelText("Auto-refresh every 1 s") as HTMLInputElement;
    expect(toggle.checked).toBe(false);
    await act(() => Bun.sleep(1200));
    expect(fake.calls).toBe(1);
    fireEvent.click(toggle);
    await waitFor(() => expect(fake.calls).toBeGreaterThanOrEqual(2), { timeout: 2500 });
    fireEvent.click(toggle);
    const after = fake.calls;
    await act(() => Bun.sleep(1200));
    expect(fake.calls).toBe(after);
  });
});

describe("metrics page through the console server", () => {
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

  test("the server sends the metrics token, the page shows the snapshot, and neither token reaches the page", async () => {
    const engine = metricsEngine();
    const { app } = testServer(engine, { metricsToken: METRICS_TOKEN });
    const transport = browserFetch(app);
    const signedIn = createSessionClient({ fetch: transport });
    expect((await signedIn.signIn(ADMIN_TOKEN)).ok).toBe(true);

    go("/metrics");
    render(<ConsoleApp console={createOssConsole({ metrics: { fetch: transport } })} session={signedIn} />);
    const jobs = await screen.findByRole("region", { name: "Job queue" });
    expect(stat(jobs, "Pending")).toBe("17");

    const metricsCalls = engine.requests.filter((request) => new URL(request.url).pathname === "/metrics");
    expect(metricsCalls).toHaveLength(1);
    expect(metricsCalls[0]?.method).toBe("GET");
    expect(metricsCalls[0]?.headers.authorization).toBe(`Bearer ${METRICS_TOKEN}`);
    expect(metricsCalls[0]?.headers.origin).toBeUndefined();
    expect(metricsCalls[0]?.headers.cookie).toBeUndefined();
    expect(engine.resets).toBe(0);
    for (const text of [document.body.innerHTML, window.location.href, document.cookie]) {
      expect(text).not.toContain(METRICS_TOKEN);
      expect(text).not.toContain(ADMIN_TOKEN);
    }
    for (const storage of [window.localStorage, window.sessionStorage]) {
      for (let index = 0; index < storage.length; index += 1) {
        const name = storage.key(index) ?? "";
        expect(`${name}=${storage.getItem(name)}`).not.toContain(METRICS_TOKEN);
      }
    }
    expectNoReset();
  });

  test("a console without the token shows the explanation, never calls /metrics, and stays signed in", async () => {
    const engine = metricsEngine();
    const { app } = testServer(engine);
    const transport = browserFetch(app);
    const signedIn = createSessionClient({ fetch: transport });
    expect((await signedIn.signIn(ADMIN_TOKEN)).ok).toBe(true);

    go("/metrics");
    render(<ConsoleApp console={createOssConsole({ metrics: { fetch: transport } })} session={signedIn} />);
    const alert = await screen.findByRole("alert");
    expect(alert.querySelector(".vc-keys-error-title")?.textContent).toBe("Metrics are not configured on this console.");
    expect(alert.querySelector("pre")?.textContent).toContain("Set VITRAL_METRICS_TOKEN (16+ characters)");
    expect(engine.requests.some((request) => new URL(request.url).pathname === "/metrics")).toBe(false);
    // Still signed in: the shell is there, not the login page.
    expect(screen.getByRole("button", { name: "Sign out" })).toBeTruthy();
  });
});

describe("metrics page for one tenant", () => {
  /** The fixture with alerts for two tenants and one for the whole deployment. */
  function mixedSnapshot() {
    const snapshot = metricsSnapshot();
    const alerts = snapshot.alerts as Record<string, unknown>;
    alerts.firing = [
      { rule: "error_rate", tenant: "acme", value: 0.125, firing_secs: 95 },
      { rule: "error_rate", tenant: "beta", value: 0.5, firing_secs: 10 },
      { rule: "queue_depth", tenant: null, value: 40, firing_secs: 5 },
    ];
    return snapshot;
  }

  function renderTenant(tenant: string) {
    const { client } = fakeClient([() => mixedSnapshot()]);
    go("/metrics");
    return render(<ConsoleApp console={createConsole({ modules: [metricsModule({ client, tenant })] })} session={session} />);
  }

  const ENGINE_WIDE = ["Job queue", "Pressure and CPU", "Latency", "Limits", "Counters"];

  test("default: every tenant and alert, and nothing is labeled engine-wide", async () => {
    const { client } = fakeClient([() => mixedSnapshot()]);
    renderMetrics(client);
    const tenants = await screen.findByRole("table", { name: "Busiest tenants" });
    expect([...tenants.querySelectorAll("tbody tr")].map((row) => row.getAttribute("data-tenant"))).toEqual(["acme", "(no tenant)"]);
    expect(within(region("Alerts")).getByRole("table", { name: "Firing alerts" }).querySelectorAll("tbody tr")).toHaveLength(3);
    expect(within(region("Busiest tenants")).getByText("Tenants tracked: 3")).toBeTruthy();
    expect(screen.queryByText("Engine-wide: all tenants")).toBeNull();
    expect(document.querySelector("[data-engine-wide]")).toBeNull();
    expect(screen.queryByText(/Showing tenant/)).toBeNull();
  });

  test("tenant shows only its row and its alerts, and labels the other figures as engine-wide", async () => {
    renderTenant("acme");
    const tenants = await screen.findByRole("table", { name: "Busiest tenants" });
    expect([...tenants.querySelectorAll("tbody tr")].map((row) => row.getAttribute("data-tenant"))).toEqual(["acme"]);
    expect(within(region("Busiest tenants")).queryByText(/Tenants tracked/)).toBeNull();
    expect(region("Busiest tenants").textContent).toContain("Calls of tenant acme since the engine process started.");

    const firing = within(region("Alerts")).getByRole("table", { name: "Firing alerts" });
    expect([...firing.querySelectorAll("tbody td")].map((cell) => cell.textContent)).toEqual(["error_rate", "acme", "0.125", "1 min 35 s"]);

    const scope = document.querySelector<HTMLElement>(".vc-metrics-tenant-scope");
    expect(scope?.getAttribute("role")).toBe("note");
    expect(scope?.textContent).toContain("Showing tenant acme.");
    for (const name of ENGINE_WIDE) {
      expect(region(name).dataset.engineWide).toBe("true");
      expect(within(region(name)).getByText("Engine-wide: all tenants")).toBeTruthy();
    }
    expect(region("Busiest tenants").dataset.engineWide).toBeUndefined();
    expect(region("Alerts").dataset.engineWide).toBeUndefined();
    // The alert delivery figures are the engine's.
    expect(within(region("Alerts")).getByText("Engine-wide: all tenants")).toBeTruthy();
    expect(screen.queryByText(/is not among the tenants/)).toBeNull();
  });

  test("a tenant the engine does not report gets a notice and no other tenant's row or alert", async () => {
    renderTenant("gamma");
    await screen.findByRole("region", { name: "Busiest tenants" });
    const notice = within(region("Busiest tenants")).getByRole("note");
    expect(notice.textContent).toBe(
      "Tenant gamma is not among the tenants the engine reports. It may have had no calls since the engine process started, or not be among the busiest ones.",
    );
    expect(screen.queryByRole("table", { name: "Busiest tenants" })).toBeNull();
    expect(screen.queryByRole("table", { name: "Firing alerts" })).toBeNull();
    expect(within(region("Alerts")).getByText("No alerts firing for tenant gamma.")).toBeTruthy();
    expect(document.body.textContent).not.toContain("beta");
  });
});
