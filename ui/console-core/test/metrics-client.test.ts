/**
 * The metrics client: one same-origin GET, a lenient parser for an evolving
 * snapshot, and error kinds that tell a session end apart from a metrics
 * token problem.
 */

import { describe, expect, test } from "bun:test";
import { createMetricsClient, metricsPath, MetricsRequestError, parseMetricsSnapshot, type FetchLike } from "../src/client";
import { metricsSnapshot } from "./metrics-engine";
import { engineJson } from "./helpers";

function recordingFetch(answer: () => Response | Promise<Response>) {
  const calls: { input: string; init: RequestInit | undefined }[] = [];
  const fetch: FetchLike = async (input, init) => {
    calls.push({ input, init });
    return answer();
  };
  return { fetch, calls };
}

async function failure(promise: Promise<unknown>): Promise<MetricsRequestError> {
  try {
    await promise;
  } catch (error) {
    if (error instanceof MetricsRequestError) return error;
    throw error;
  }
  throw new Error("expected a MetricsRequestError");
}

describe("metrics client", () => {
  test("GETs the proxy path with the console header, same-origin credentials, and no-store", async () => {
    const { fetch, calls } = recordingFetch(() => engineJson(200, metricsSnapshot()));
    const client = createMetricsClient({ fetch });
    const snapshot = await client.snapshot();
    expect(calls).toHaveLength(1);
    expect(calls[0]?.input).toBe("/api/engine/metrics");
    expect(metricsPath("/api/engine")).toBe("/api/engine/metrics");
    const init = calls[0]?.init;
    expect(init?.method).toBe("GET");
    expect(init?.cache).toBe("no-store");
    expect(init?.credentials).toBe("same-origin");
    expect(init?.body).toBeUndefined();
    const headers = new Headers(init?.headers);
    expect(headers.get("x-vitral-console")).toBe("1");
    expect(headers.get("authorization")).toBeNull();
    expect(snapshot.jobs).toEqual({ pending: 17, due: 5, running: 2, oldestDueMs: 125_000, error: null });
  });

  test("parses the known sections of a full snapshot", () => {
    const snapshot = parseMetricsSnapshot(metricsSnapshot());
    expect(snapshot.pressure).toEqual({ cpu: 0.42, waiting: 3 });
    expect(snapshot.cpu?.processNs).toBe(12_500_000_000);
    expect(snapshot.cpu?.areas.map((area) => area.name)).toEqual(["ws_recv", "fanout", "idle"]);
    expect(snapshot.limits).toEqual({
      enabled: true,
      overrides: 2,
      defaults: [
        ["mutationsPerSec", 50],
        ["mutationsBurst", 100],
        ["subscriptions", 1000],
      ],
    });
    expect(snapshot.alerts?.enabled).toBe(true);
    expect(snapshot.alerts?.firing).toEqual([{ rule: "error_rate", tenant: "acme", value: 0.125, firingSecs: 95 }]);
    expect(snapshot.alerts?.lastError).toBe("webhook: 500");
    expect(snapshot.tenants?.tracked).toBe(3);
    expect(snapshot.tenants?.top.map((tenant) => tenant.tenant)).toEqual(["acme", "(no tenant)"]);
    expect(snapshot.tenants?.top[0]).toMatchObject({ calls: 900, errors: 4, busyMs: 1520.5, subscriptions: 12, limited: { mutations: 6 } });
    expect(snapshot.counters).toContainEqual(["client_calls", 1234]);
    // Split histograms keep their path; the documented ones come in a fixed order.
    const exec = snapshot.histograms.filter((row) => row.key === "isolate_exec");
    expect(exec.map((row) => row.part)).toEqual(["client", "fanout", "job"]);
    expect(exec[0]?.histogram).toEqual({ count: 118, meanMs: 0.9, p50Ms: 1, p90Ms: 2.5, p99Ms: 5, maxMs: 6.4 });
    expect(snapshot.histograms[0]?.key).toBe("mutation_total");
    expect(snapshot.histograms.find((row) => row.key === "delivery")?.part).toBeNull();
    expect(snapshot.histograms.filter((row) => row.key === "seq").map((row) => row.part)).toEqual(["acquire", "lock_wait"]);
  });

  test("a partial or newer snapshot does not throw: missing sections are null, wrong types are skipped, new histograms are kept", () => {
    const snapshot = parseMetricsSnapshot({
      counters: { a: 1, b: "two", c: null },
      tenants: { top: { t1: "nope", t2: { calls: 3 } } },
      alerts: { enabled: false },
      future_hist: { count: 2, p50_ms: 1, p90_ms: 1, p99_ms: 1, max_ms: 1 },
      future_thing: { nested: true },
      extra: { jobs_error: "could not read the queue" },
    });
    expect(snapshot.jobs).toEqual({ pending: null, due: null, running: null, oldestDueMs: null, error: "could not read the queue" });
    expect(snapshot.pressure).toBeNull();
    expect(snapshot.cpu).toBeNull();
    expect(snapshot.limits).toBeNull();
    expect(snapshot.alerts).toMatchObject({ enabled: false, firing: [], notifiers: [] });
    expect(snapshot.tenants?.tracked).toBeNull();
    expect(snapshot.tenants?.top.map((tenant) => tenant.tenant)).toEqual(["t2"]);
    expect(snapshot.counters).toEqual([["a", 1]]);
    expect(snapshot.histograms.map((row) => row.key)).toEqual(["future_hist"]);
    expect(parseMetricsSnapshot({}).histograms).toEqual([]);
    expect(() => parseMetricsSnapshot([])).toThrow(MetricsRequestError);
    expect(() => parseMetricsSnapshot("x")).toThrow(MetricsRequestError);
  });

  test("error kinds: a 401 is the session; metrics problems are their own kinds and keep the text as returned", async () => {
    const cases: [Response, string, string | null][] = [
      [engineJson(401, { error: { code: "unauthorized", message: "Not signed in." } }), "unauthorized", "Not signed in."],
      [engineJson(503, { error: { code: "metrics_not_configured", message: "Metrics are not configured on this console." } }), "not_configured", "Metrics are not configured on this console."],
      [engineJson(404, { error: { code: "metrics_disabled", message: "The engine has no metrics endpoint." } }), "disabled", "The engine has no metrics endpoint."],
      [engineJson(502, { error: { code: "metrics_token_rejected", message: "rejected" } }), "token_rejected", "rejected"],
      [engineJson(502, { error: { code: "internal", message: "The console cannot reach the engine." } }), "unreachable", "The console cannot reach the engine."],
      [new Response("internal error", { status: 500 }), "engine", "internal error"],
    ];
    for (const [response, kind, detail] of cases) {
      let signedOut = 0;
      const client = createMetricsClient({ fetch: async () => response, onUnauthorized: () => (signedOut += 1) });
      const error = await failure(client.snapshot());
      expect(error.kind).toBe(kind as MetricsRequestError["kind"]);
      expect(error.detail).toBe(detail);
      expect(signedOut).toBe(kind === "unauthorized" ? 1 : 0);
    }
    const network = await failure(createMetricsClient({ fetch: async () => Promise.reject(new TypeError("offline")) }).snapshot());
    expect(network.kind).toBe("network");
    const malformed = await failure(createMetricsClient({ fetch: async () => new Response("not json", { status: 200 }) }).snapshot());
    expect(malformed.kind).toBe("malformed");
  });

  test("an aborted call rethrows the abort, not a network error", async () => {
    const controller = new AbortController();
    const client = createMetricsClient({
      fetch: (_, init) =>
        new Promise((_, reject) => init?.signal?.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")))),
    });
    const pending = client.snapshot(controller.signal);
    controller.abort();
    await expect(pending).rejects.toThrow("aborted");
  });
});
