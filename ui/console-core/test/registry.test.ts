import { describe, expect, test } from "bun:test";
import { createOssConsole, ossModules } from "../src/oss";
import { ConsoleRegistryError, createConsole, OSS_CAPABILITY_IDS, type ConsoleModule } from "../src/registry";

function module(overrides: Partial<ConsoleModule> & Pick<ConsoleModule, "id" | "path">): ConsoleModule {
  return { title: overrides.id, render: () => null, ...overrides };
}

describe("open console", () => {
  test("registers the data browser, then logs, env vars, keys, SQL readers, and metrics; the data browser stays home", () => {
    const modules = ossModules();
    expect(modules.map((item) => item.id)).toEqual(["data-browser", "logs", "env", "keys", "sql-readers", "metrics"]);
    const definition = createOssConsole();
    expect(definition.nav.map((item) => [item.id, item.title, item.path])).toEqual([
      ["data-browser", "Data browser", "/data"],
      ["logs", "Logs", "/logs"],
      ["env", "Env vars", "/env"],
      ["keys", "Keys", "/keys"],
      ["sql-readers", "SQL readers", "/sql-readers"],
      ["metrics", "Metrics", "/metrics"],
    ]);
    expect(definition.home).toBe("/data");
    expect(definition.resolve("/data")?.id).toBe("data-browser");
    expect(definition.resolve("/logs")?.id).toBe("logs");
    expect(definition.resolve("/logs/anything")?.id).toBe("logs");
    expect(definition.resolve("/env")?.id).toBe("env");
    expect(definition.resolve("/env/API_URL")?.id).toBe("env");
    expect(definition.resolve("/environment")).toBeNull();
    expect(definition.resolve("/keys")?.id).toBe("keys");
    expect(definition.resolve("/keys/anything")?.id).toBe("keys");
    expect(definition.resolve("/keysets")).toBeNull();
    expect(definition.resolve("/sql-readers")?.id).toBe("sql-readers");
    expect(definition.resolve("/sql-readers/metabase")?.id).toBe("sql-readers");
    expect(definition.resolve("/sql")).toBeNull();
    expect(definition.resolve("/sql-readersx")).toBeNull();
    expect(definition.resolve("/metrics")?.id).toBe("metrics");
    expect(definition.resolve("/metrics/anything")?.id).toBe("metrics");
    expect(definition.resolve("/metricsx")).toBeNull();
    expect(definition.has("metrics")).toBe(true);
  });

  test("open capability ids are typed for later screens", () => {
    expect([...OSS_CAPABILITY_IDS]).toEqual([
      "data-browser",
      "logs",
      "schema",
      "functions",
      "env",
      "keys",
      "sql-readers",
      "auth-admin",
      "backups-local",
      "metrics",
    ]);
  });
});

describe("createConsole", () => {
  test("accepts a host's extra module next to the open ones, without registry changes", () => {
    const extra = module({ id: "cloud:example", title: "Example", path: "/example", order: 10 });
    const definition = createConsole({ modules: [...ossModules(), extra] });
    expect(definition.nav.map((item) => item.id)).toEqual(["data-browser", "logs", "env", "keys", "sql-readers", "metrics", "cloud:example"]);
    expect(definition.resolve("/example/settings")?.id).toBe("cloud:example");
    expect(definition.has("cloud:example")).toBe(true);
    expect(definition.has("data-browser")).toBe(true);
  });

  test("nav follows order, then registration; hidden modules still route", () => {
    const definition = createConsole({
      modules: [
        module({ id: "logs", path: "/logs", order: 2 }),
        module({ id: "metrics", path: "/metrics", order: 1 }),
        module({ id: "acme:hidden", path: "/hidden", nav: false }),
      ],
    });
    expect(definition.nav.map((item) => item.id)).toEqual(["metrics", "logs"]);
    expect(definition.home).toBe("/metrics");
    expect(definition.resolve("/hidden")?.id).toBe("acme:hidden");
  });

  test("the longest matching path wins", () => {
    const definition = createConsole({
      modules: [module({ id: "schema", path: "/data-schema" }), module({ id: "data-browser", path: "/data" }), module({ id: "acme:nested", path: "/data/nested" })],
    });
    expect(definition.resolve("/data/nested/x")?.id).toBe("acme:nested");
    expect(definition.resolve("/data/other")?.id).toBe("data-browser");
    expect(definition.resolve("/data-schema")?.id).toBe("schema");
  });

  test("rejects unknown unprefixed ids, duplicates, and reserved or malformed paths", () => {
    const bad: ConsoleModule[][] = [
      [module({ id: "reports" as never, path: "/reports" })],
      [module({ id: "Host:Thing" as never, path: "/thing" })],
      [module({ id: "logs", path: "/logs" }), module({ id: "logs", path: "/logs2" })],
      [module({ id: "logs", path: "/x" }), module({ id: "metrics", path: "/x" })],
      [module({ id: "logs", path: "/login" })],
      [module({ id: "logs", path: "/api/logs" })],
      [module({ id: "logs", path: "/assets" })],
      [module({ id: "logs", path: "logs" })],
      [module({ id: "logs", path: "/Logs" })],
      [module({ id: "logs", path: "/" })],
      [module({ id: "logs", path: "/logs/" })],
      [module({ id: "logs", path: "/logs", title: " " })],
    ];
    for (const modules of bad) expect(() => createConsole({ modules })).toThrow(ConsoleRegistryError);
  });

  test("an empty console has no home", () => {
    const definition = createConsole({ modules: [] });
    expect(definition.home).toBeNull();
    expect(definition.nav).toEqual([]);
  });
});
