// Loaded by ui.test.ts after the DOM is registered. Not a test file on its own.
//
// Translating the console: the formatters, English with no provider, a
// partial Spanish-like catalog through `ConsoleMessagesProvider`, a page's
// own `messages` option over the provider, and the locale for numbers.

import { afterEach, describe, expect, test } from "bun:test";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import type { ReactNode } from "react";
import {
  createSessionClient,
  parseMetricsSnapshot,
  type EnvClient,
  type KeysClient,
  type LogsClient,
  type MetricsClient,
  type SessionClient,
  type SqlReadersClient,
} from "../src/client";
import { ConsoleMessagesProvider, en, format, mergeMessages, plural, rich, type ConsoleMessages, type DeepPartial } from "../src/i18n";
import { createConsole, type ConsoleModule } from "../src/registry";
import { envModule } from "../src/ui/pages/env";
import { keysModule } from "../src/ui/pages/keys";
import { logsModule } from "../src/ui/pages/logs";
import { metricsModule } from "../src/ui/pages/metrics";
import { sqlReadersModule } from "../src/ui/pages/sql-readers";
import { ConsoleApp, moduleTitle } from "../src/ui/shell";
import { engineJson } from "./helpers";
import { metricsSnapshot } from "./metrics-engine";

/** A partial catalog in Spanish. Everything it leaves out stays English. */
const SPANISH: DeepPartial<ConsoleMessages> = {
  common: { refresh: "Actualizar" },
  shell: {
    brand: "Consola",
    navLabel: "Consola",
    editionLabel: "Autoalojado",
    signOut: "Cerrar sesión",
    theme: { light: "Claro", switchToLight: "Cambiar al tema claro" },
    documentTitle: "{title} · Consola de Vitral",
    moduleTitles: { logs: "Registros" },
    login: { title: "Inicia sesión en la consola", submit: "Entrar", tooShort: "El token tiene al menos {min} caracteres." },
  },
  logs: {
    title: "Registros",
    intro: "Salida de `console.*` y fallos de llamadas. Solo lectura.",
    filters: { function: "Función", anyPlaceholder: "cualquiera", levelAndAbove: "{level} o más grave" },
  },
  keys: { title: "Claves", api: { heading: "Claves de API", columns: { name: "Nombre" } } },
  metrics: { units: { seconds: "{value} seg" } },
};

const session = createSessionClient({ fetch: async () => engineJson(200, { authenticated: true }) });

const logsClient: LogsClient = {
  list: async () => [],
  follow: (_query, handlers) => new Promise<void>((resolve) => handlers.signal.addEventListener("abort", () => resolve(), { once: true })),
};

const keysClient: KeysClient = {
  listApiKeys: async () => [],
  listDataBrowserKeys: async () => [],
  createApiKey: async () => {
    throw new Error("not used");
  },
  createDataBrowserKey: async () => {
    throw new Error("not used");
  },
  revokeApiKey: async () => {
    throw new Error("not used");
  },
  revokeDataBrowserKey: async () => {
    throw new Error("not used");
  },
};

const envClient: EnvClient = {
  list: async () => [],
  get: async () => ({ name: "X", value: "", source: "table" }),
  set: async () => {},
  remove: async () => {},
};

const sqlClient: SqlReadersClient = {
  list: async () => ({ readers: [], hardening: null }),
  create: async () => {
    throw new Error("not used");
  },
  setAllowedIps: async () => {
    throw new Error("not used");
  },
  revoke: async () => {
    throw new Error("not used");
  },
};

const metricsClient: MetricsClient = { snapshot: async () => parseMetricsSnapshot(metricsSnapshot()) };

function go(path: string) {
  window.history.replaceState(null, "", path);
}

function app(modules: ConsoleModule[], wrap: (node: ReactNode) => ReactNode = (node) => node, client: SessionClient = session) {
  return render(<>{wrap(<ConsoleApp console={createConsole({ modules })} session={client} />)}</>);
}

afterEach(() => {
  cleanup();
  go("/");
});

describe("i18n formatters", () => {
  test("format fills placeholders and leaves unknown ones", () => {
    expect(format("Saved {name} ({bytes} bytes)", { name: "API_URL", bytes: 12 })).toBe("Saved API_URL (12 bytes)");
    expect(format("Hello {who}", {})).toBe("Hello {who}");
  });

  test("rich turns backticks into code and places elements", () => {
    const { container } = render(<p>{rich("Run `vitral env set` for {name}.", { name: <b>X</b> })}</p>);
    expect(container.textContent).toBe("Run vitral env set for X.");
    expect(container.querySelector("code")?.textContent).toBe("vitral env set");
    expect(container.querySelector("b")?.textContent).toBe("X");
    cleanup();
    const plain = render(<p>{rich("An odd ` backtick")}</p>);
    expect(plain.container.textContent).toBe("An odd ` backtick");
    expect(plain.container.querySelector("code")).toBeNull();
  });

  test("plural picks one or other", () => {
    const message = { one: "{count} oculto", other: "{count} ocultos" };
    expect(plural(1, message)).toBe("1 oculto");
    expect(plural(3, message)).toBe("3 ocultos");
  });

  test("mergeMessages replaces only the given strings", () => {
    const merged = mergeMessages(en, SPANISH);
    expect(merged.shell.signOut).toBe("Cerrar sesión");
    expect(merged.shell.identityLabel).toBe(en.shell.identityLabel);
    expect(merged.logs.filters.function).toBe("Función");
    expect(merged.logs.filters.tenant).toBe("Tenant");
    expect(en.shell.signOut).toBe("Sign out");
  });
});

describe("console text without a provider", () => {
  test("the shell and a page show today's English", async () => {
    go("/logs");
    app([logsModule({ client: logsClient }), keysModule({ client: keysClient })]);
    expect(await screen.findByRole("heading", { level: 1, name: "Logs" })).toBeTruthy();
    const nav = screen.getByRole("navigation", { name: "Console" });
    expect(within(nav).getAllByRole("link").map((link) => link.textContent)).toEqual(["Logs", "Keys"]);
    expect(screen.getByRole("button", { name: "Sign out" })).toBeTruthy();
    expect(screen.getByText("Self-hosted")).toBeTruthy();
    expect(screen.getByTitle("Signed in with the admin token").textContent).toBe("Operator");
    expect(screen.getByRole("button", { name: "Switch to light theme" }).textContent).toBe("Light");
    const intro = document.querySelector(".vc-logs-head .vc-hint");
    expect(intro?.textContent).toBe("Function output from console.* and call failures, as the engine stored it. Read-only.");
    expect(intro?.querySelector("code")?.textContent).toBe("console.*");
    expect(screen.getByRole("search", { name: "Log filters" })).toBeTruthy();
    expect(screen.getAllByPlaceholderText("any")).toHaveLength(2);
    expect(screen.getByRole("option", { name: "warn and above" })).toBeTruthy();
    expect(await screen.findByText(/^No log lines yet\./)).toBeTruthy();
    await waitFor(() => expect(document.title).toBe("Logs · Vitral console"));
  });

  test("metrics keep the built-in number and time formats", async () => {
    go("/metrics");
    app([metricsModule({ client: metricsClient })]);
    const counters = await screen.findByRole("table", { name: "Counters" });
    expect(counters.querySelector('tr[data-counter="client_calls"] td:last-child')?.textContent).toBe("1,234");
    expect(screen.getByText("Auto-refresh every 15 s")).toBeTruthy();
  });
});

describe("console text from a provider", () => {
  test("a partial Spanish catalog changes the shell and the page; the rest stays English", async () => {
    go("/logs");
    app([logsModule({ client: logsClient }), keysModule({ client: keysClient })], (node) => (
      <ConsoleMessagesProvider messages={SPANISH}>{node}</ConsoleMessagesProvider>
    ));
    expect(await screen.findByRole("heading", { level: 1, name: "Registros" })).toBeTruthy();
    const nav = screen.getByRole("navigation", { name: "Consola" });
    // `moduleTitles` renames Logs; Keys has no entry there and takes the catalog's `keys.title`.
    expect(within(nav).getAllByRole("link").map((link) => link.textContent)).toEqual(["Registros", "Claves"]);
    expect(screen.getByRole("button", { name: "Cerrar sesión" })).toBeTruthy();
    expect(screen.getByText("Autoalojado")).toBeTruthy();
    expect(screen.getByTitle("Signed in with the admin token").textContent).toBe("Operator");
    expect(screen.getByRole("button", { name: "Cambiar al tema claro" }).textContent).toBe("Claro");
    const intro = document.querySelector(".vc-logs-head .vc-hint");
    expect(intro?.textContent).toBe("Salida de console.* y fallos de llamadas. Solo lectura.");
    expect(intro?.querySelector("code")?.textContent).toBe("console.*");
    expect(screen.getByText("Función")).toBeTruthy();
    expect(screen.getAllByPlaceholderText("cualquiera")).toHaveLength(2);
    expect(screen.getByRole("option", { name: "warn o más grave" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Actualizar" })).toBeTruthy();
    // Not in the partial catalog: English.
    expect(screen.getByRole("button", { name: "Newer lines" })).toBeTruthy();
    expect(screen.getByText("Tenant")).toBeTruthy();
    await waitFor(() => expect(document.title).toBe("Registros · Consola de Vitral"));
    expect(screen.queryByText("Sign out")).toBeNull();
  });

  test("the login page reads the provider", async () => {
    go("/login");
    app([logsModule({ client: logsClient })], (node) => <ConsoleMessagesProvider messages={SPANISH}>{node}</ConsoleMessagesProvider>);
    expect(screen.getByRole("heading", { name: "Inicia sesión en la consola" })).toBeTruthy();
    fireEvent.change(screen.getByLabelText("Admin token"), { target: { value: "short" } });
    fireEvent.click(screen.getByRole("button", { name: "Entrar" }));
    expect((await screen.findByRole("alert")).textContent).toBe("El token tiene al menos 16 caracteres.");
  });

  test("shell props still win over the catalog", () => {
    go("/logs");
    render(
      <ConsoleMessagesProvider messages={SPANISH}>
        <ConsoleApp console={createConsole({ modules: [logsModule({ client: logsClient })] })} session={session} editionLabel="Acme edition" />
      </ConsoleMessagesProvider>,
    );
    expect(screen.getByText("Acme edition")).toBeTruthy();
    expect(screen.queryByText("Autoalojado")).toBeNull();
  });

  test("module titles: moduleTitles, then a non-default module title, then the catalog section, then the module title", () => {
    const messages = mergeMessages(en, {
      shell: { moduleTitles: { env: "Entorno" } },
      logs: { title: "Registros" },
      env: { title: "Variables" },
    } satisfies DeepPartial<ConsoleMessages>);
    // 1. `shell.moduleTitles` wins over everything.
    expect(moduleTitle(envModule({ client: envClient, messages: { title: "Vars" } }), messages)).toBe("Entorno");
    // 2. A title the page options set wins over the catalog section.
    expect(moduleTitle(logsModule({ client: logsClient, messages: { title: "Bitácora" } }), messages)).toBe("Bitácora");
    // 3. A built-in page with its default title takes the catalog section's title.
    expect(moduleTitle(logsModule({ client: logsClient }), messages)).toBe("Registros");
    // 4. Nothing translated, or a module the catalog has no section for: its own title.
    expect(moduleTitle(keysModule({ client: keysClient }), messages)).toBe("Keys");
    const reports: ConsoleModule = { id: "acme:reports", title: "Reports", path: "/reports", render: () => null };
    expect(moduleTitle(reports, messages)).toBe("Reports");
  });

  test("a page's own messages win over the provider for that page", async () => {
    go("/keys");
    app(
      [keysModule({ client: keysClient, messages: { title: "Llaves", api: { heading: "Llaves de API" } } }), envModule({ client: envClient })],
      (node) => <ConsoleMessagesProvider messages={SPANISH}>{node}</ConsoleMessagesProvider>,
    );
    expect(await screen.findByRole("heading", { level: 1, name: "Llaves" })).toBeTruthy();
    expect(screen.getByRole("heading", { level: 2, name: "Llaves de API" })).toBeTruthy();
    // From the provider, untouched by the page's messages.
    expect(screen.getByRole("button", { name: "Actualizar" })).toBeTruthy();
    // English where neither sets it.
    expect(screen.getByRole("heading", { level: 2, name: "Data-browser keys" })).toBeTruthy();
    // The module title follows the page's messages.
    const nav = screen.getByRole("navigation", { name: "Consola" });
    expect(within(nav).getAllByRole("link").map((link) => link.textContent)).toEqual(["Llaves", "Env vars"]);
  });

  test("each page takes its own messages without a provider", async () => {
    go("/env");
    app([envModule({ client: envClient, messages: { title: "Variables", columns: { name: "Nombre" } } })]);
    expect(await screen.findByRole("heading", { level: 1, name: "Variables" })).toBeTruthy();
    expect(screen.getByRole("form", { name: "Set a variable" })).toBeTruthy();
    cleanup();

    go("/sql-readers");
    app([sqlReadersModule({ client: sqlClient, messages: { title: "Lectores SQL", list: { empty: "Sin lectores." } } })]);
    expect(await screen.findByRole("heading", { level: 1, name: "Lectores SQL" })).toBeTruthy();
    expect(await screen.findByText("Sin lectores.")).toBeTruthy();
    cleanup();

    go("/metrics");
    app([metricsModule({ client: metricsClient, messages: { title: "Métricas", counters: { title: "Contadores" } } })]);
    expect(await screen.findByRole("heading", { level: 1, name: "Métricas" })).toBeTruthy();
    expect(await screen.findByRole("table", { name: "Contadores" })).toBeTruthy();
  });

  test("the provider's locale formats the metrics numbers", async () => {
    go("/metrics");
    app([metricsModule({ client: metricsClient })], (node) => (
      <ConsoleMessagesProvider messages={SPANISH} locale="de-DE">
        {node}
      </ConsoleMessagesProvider>
    ));
    const counters = await screen.findByRole("table", { name: "Counters" });
    expect(counters.querySelector('tr[data-counter="client_calls"] td:last-child')?.textContent).toBe("1.234");
    expect(screen.getByText("Auto-refresh every 15 s")).toBeTruthy();
    const pressure = screen.getByRole("region", { name: "Pressure and CPU" });
    const cpu = within(pressure).getAllByText("CPU (share of all cores)").find((item) => item.tagName === "DT");
    expect(cpu?.nextElementSibling?.textContent).toBe("42 %");
    const process = within(pressure).getAllByText("Process CPU time").find((item) => item.tagName === "DT");
    expect(process?.nextElementSibling?.textContent).toBe("12,5 seg");
  });

  test("an invalid locale falls back to the built-in metrics formats", async () => {
    go("/metrics");
    app([metricsModule({ client: metricsClient })], (node) => <ConsoleMessagesProvider locale="not a locale!">{node}</ConsoleMessagesProvider>);
    const counters = await screen.findByRole("table", { name: "Counters" });
    expect(counters.querySelector('tr[data-counter="client_calls"] td:last-child')?.textContent).toBe("1,234");
  });
});
