// Loaded by ui.test.ts after the DOM is registered. Not a test file on its own.
//
// The Env vars page: the list without values, reveal and hide, set and
// remove, the container-only rule, error texts as the engine returned them,
// and that a value never reaches the URL or storage; then one pass through
// the real console server with a fake engine.

import { afterEach, describe, expect, test } from "bun:test";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { createSessionClient, EnvRequestError, type EnvClient, type EnvVarEntry, type FetchLike } from "../src/client";
import { createOssConsole } from "../src/oss";
import { createConsole } from "../src/registry";
import { ConsoleApp } from "../src/ui/shell";
import { envModule, type EnvPageOptions } from "../src/ui/pages/env";
import { envEngine, SECRET_VALUE } from "./env-engine";
import { ADMIN_TOKEN, engineJson, ORIGIN, testServer } from "./helpers";

const ROWS: EnvVarEntry[] = [
  { name: "API_TOKEN", source: "table", updatedAt: "2026-12-01T10:00:00.123456+00:00" },
  { name: "LOG_LEVEL", source: "table (overrides container)", updatedAt: "2026-12-01T11:30:00Z" },
  { name: "REGION", source: "container", updatedAt: null },
];

const VALUES = new Map<string, string>([
  ["API_TOKEN", SECRET_VALUE],
  ["LOG_LEVEL", "test-value-debug"],
  ["REGION", "test-value-region"],
]);

type Failure = { list?: unknown; get?: unknown; set?: unknown; remove?: unknown };

function fakeClient(rows: EnvVarEntry[] = ROWS, failures: Failure = {}) {
  const calls = { list: 0, get: [] as string[], set: [] as [string, string][], remove: [] as string[] };
  const values = new Map(VALUES);
  const client: EnvClient = {
    async list() {
      calls.list += 1;
      if (failures.list) throw failures.list;
      return rows.map((row) => ({ ...row }));
    },
    async get(name) {
      calls.get.push(name);
      if (failures.get) throw failures.get;
      const value = values.get(name);
      if (value === undefined) throw new EnvRequestError("not_found", 404, "does not exist");
      return { name, value, source: rows.find((row) => row.name === name)?.source ?? "table" };
    },
    async set(name, value) {
      calls.set.push([name, value]);
      if (failures.set) throw failures.set;
      values.set(name, value);
    },
    async remove(name) {
      calls.remove.push(name);
      if (failures.remove) throw failures.remove;
    },
  };
  return { client, calls, values };
}

function go(path: string) {
  window.history.replaceState(null, "", path);
}

const session = createSessionClient({ fetch: async () => engineJson(200, { authenticated: true }) });

function renderEnv(client: EnvClient) {
  go("/env");
  return render(<ConsoleApp console={createConsole({ modules: [envModule({ client })] })} session={session} />);
}

function bodyRows(): HTMLElement[] {
  return [...document.querySelectorAll<HTMLElement>("tbody tr")];
}

function row(name: string): HTMLElement {
  const found = document.querySelector<HTMLElement>(`tr[data-env-name="${name}"]`);
  if (!found) throw new Error(`no row ${name}`);
  return found;
}

/** Every place a value must never be written. */
function expectValueNowhereButTheScreen(value: string) {
  expect(window.location.href).not.toContain(value);
  expect(decodeURIComponent(window.location.href)).not.toContain(value);
  for (const storage of [window.localStorage, window.sessionStorage]) {
    for (let index = 0; index < storage.length; index += 1) {
      const key = storage.key(index) ?? "";
      expect(`${key}=${storage.getItem(key)}`).not.toContain(value);
    }
  }
}

function setForm(name: string, value: string) {
  const form = screen.getByRole("form", { name: "Set a variable" });
  fireEvent.change(within(form).getByLabelText("Name"), { target: { value: name } });
  fireEvent.change(within(form).getByLabelText("Value"), { target: { value } });
  fireEvent.click(within(form).getByRole("button", { name: "Save to table" }));
}

afterEach(() => {
  cleanup();
  go("/");
});

describe("env vars page", () => {
  test("the OSS console lists Env vars after Logs (then Keys, SQL readers, and Metrics) and keeps /data home", async () => {
    go("/env");
    const { client } = fakeClient();
    const definition = createOssConsole({ env: { client } });
    expect(definition.home).toBe("/data");
    render(<ConsoleApp console={definition} session={session} />);
    const nav = screen.getByRole("navigation", { name: "Console" });
    const links = within(nav).getAllByRole("link");
    expect(links.map((link) => link.textContent)).toEqual(["Data browser", "Logs", "Env vars", "Keys", "SQL readers", "Metrics"]);
    expect(links[2]?.getAttribute("aria-current")).toBe("page");
    expect(screen.getAllByRole("heading", { level: 1 }).map((heading) => heading.textContent)).toEqual(["Env vars"]);
    expect(document.title).toBe("Env vars · Vitral console");
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
  });

  test("lists mixed sources with name, source, and time, and no value is fetched or shown", async () => {
    const { client, calls } = fakeClient();
    renderEnv(client);
    expect(screen.getByText("Loading…")).toBeTruthy();
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    const headers = [...document.querySelectorAll("thead th")].map((cell) => cell.textContent);
    expect(headers).toEqual(["Name", "Source", "Updated (UTC)", "Value", "Actions"]);
    const cells = (name: string) => [...row(name).querySelectorAll("td")].map((cell) => cell.textContent);
    expect(cells("API_TOKEN").slice(0, 4)).toEqual(["API_TOKEN", "table", "2026-12-01 10:00:00", "Reveal"]);
    expect(cells("LOG_LEVEL").slice(0, 3)).toEqual(["LOG_LEVEL", "table (overrides container)", "2026-12-01 11:30:00"]);
    expect(cells("REGION").slice(0, 3)).toEqual(["REGION", "container", "from the container"]);
    expect(row("API_TOKEN").querySelector("time")?.getAttribute("datetime")).toBe("2026-12-01T10:00:00.123456+00:00");
    expect(row("LOG_LEVEL").querySelector(".vc-env-source-override")).not.toBeNull();

    expect(calls.get).toEqual([]);
    for (const value of VALUES.values()) expect(document.body.textContent).not.toContain(value);
    expect(document.querySelector("pre.vc-env-secret")).toBeNull();
    // The note about applying without a restart.
    expect(screen.getByText(/applies without restarting the engine/).textContent).toContain("every live subscription runs again");
  });

  test("a container-only row has no Remove; it explains where to change it and offers Override", async () => {
    const { client } = fakeClient();
    renderEnv(client);
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    const region = within(row("REGION"));
    expect(region.queryByRole("button", { name: /remove/i })).toBeNull();
    expect(region.getByText(/Change or remove it in your deployment settings/)).toBeTruthy();
    expect(region.getByRole("button", { name: "Override REGION" })).toBeTruthy();
    expect(within(row("API_TOKEN")).getByRole("button", { name: "Remove API_TOKEN from table" })).toBeTruthy();
    expect(within(row("LOG_LEVEL")).getByRole("button", { name: "Remove LOG_LEVEL from table" })).toBeTruthy();

    fireEvent.click(region.getByRole("button", { name: "Override REGION" }));
    expect((screen.getByLabelText("Name") as HTMLInputElement).value).toBe("REGION");
    expect((screen.getByLabelText("Value") as HTMLTextAreaElement).value).toBe("");
    expect(document.activeElement).toBe(screen.getByLabelText("Value"));
  });

  test("Reveal shows one value exactly; Hide removes it; it never reaches the URL or storage", async () => {
    const { client, calls } = fakeClient();
    renderEnv(client);
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    fireEvent.click(screen.getByRole("button", { name: "Reveal API_TOKEN" }));
    const shown = await waitFor(() => {
      const pre = row("API_TOKEN").querySelector("pre.vc-env-secret");
      if (!pre) throw new Error("not shown yet");
      return pre;
    });
    expect(shown.textContent).toBe(SECRET_VALUE);
    expect(calls.get).toEqual(["API_TOKEN"]);
    // Only that one value.
    expect(document.body.textContent).not.toContain("test-value-debug");
    expectValueNowhereButTheScreen(SECRET_VALUE);
    expect(window.location.pathname).toBe("/env");
    expect(window.location.search).toBe("");

    fireEvent.click(screen.getByRole("button", { name: "Hide API_TOKEN" }));
    expect(document.querySelector("pre.vc-env-secret")).toBeNull();
    expect(document.body.textContent).not.toContain("test-value");
    expect(screen.getByRole("button", { name: "Reveal API_TOKEN" })).toBeTruthy();
  });

  test("an empty value is shown as an empty string, not as missing", async () => {
    const { client, values } = fakeClient();
    values.set("REGION", "");
    renderEnv(client);
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    fireEvent.click(screen.getByRole("button", { name: "Reveal REGION" }));
    expect(await within(row("REGION")).findByText("(empty string)")).toBeTruthy();
    expect(row("REGION").querySelector("pre.vc-env-secret")?.textContent).toBe("");
  });

  test("Save calls set with the exact value, reloads the list, clears the form, and hides that name's stale value", async () => {
    const { client, calls } = fakeClient();
    renderEnv(client);
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    fireEvent.click(screen.getByRole("button", { name: "Reveal API_TOKEN" }));
    await waitFor(() => expect(row("API_TOKEN").querySelector("pre.vc-env-secret")).not.toBeNull());

    setForm("API_TOKEN", "  test-value-new \n");
    await waitFor(() => expect(calls.set).toEqual([["API_TOKEN", "  test-value-new \n"]]));
    await waitFor(() => expect(calls.list).toBe(2));
    expect(screen.getByRole("status").textContent).toBe("Saved API_TOKEN to the table.");
    expect(row("API_TOKEN").querySelector("pre.vc-env-secret")).toBeNull();
    expect(document.body.textContent).not.toContain(SECRET_VALUE);
    expect((screen.getByLabelText("Name") as HTMLInputElement).value).toBe("");
    expect((screen.getByLabelText("Value") as HTMLTextAreaElement).value).toBe("");
    expectValueNowhereButTheScreen("test-value-new");
  });

  test("Save over a container variable says it overrides it", async () => {
    const { client, calls } = fakeClient();
    renderEnv(client);
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    fireEvent.click(screen.getByRole("button", { name: "Override REGION" }));
    fireEvent.change(screen.getByLabelText("Value"), { target: { value: "test-value-eu" } });
    fireEvent.click(screen.getByRole("button", { name: "Save to table" }));
    await waitFor(() => expect(calls.set).toEqual([["REGION", "test-value-eu"]]));
    expect((await screen.findByRole("status")).textContent).toContain("overrides the container value");
  });

  test("an invalid name is caught in the form and nothing is sent", async () => {
    const { client, calls } = fakeClient();
    renderEnv(client);
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    for (const name of ["1ABC", "A-B", "", ".."]) {
      setForm(name, "test-value");
      expect((await screen.findByRole("alert")).textContent).toContain("starts with a letter");
    }
    expect(calls.set).toEqual([]);
    // Surrounding spaces in the name are dropped; the value is kept exactly.
    setForm("  NEW_VAR ", " test-value ");
    await waitFor(() => expect(calls.set).toEqual([["NEW_VAR", " test-value "]]));
  });

  test("Remove from table asks first, then calls remove, reloads, and hides that value", async () => {
    const { client, calls } = fakeClient();
    renderEnv(client);
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    fireEvent.click(screen.getByRole("button", { name: "Reveal LOG_LEVEL" }));
    await waitFor(() => expect(row("LOG_LEVEL").querySelector("pre.vc-env-secret")?.textContent).toBe("test-value-debug"));

    fireEvent.click(screen.getByRole("button", { name: "Remove LOG_LEVEL from table" }));
    const confirm = within(screen.getByRole("group", { name: "Confirm removing LOG_LEVEL" }));
    expect(confirm.getByText(/The container value applies again/)).toBeTruthy();
    fireEvent.click(confirm.getByRole("button", { name: "Cancel" }));
    expect(calls.remove).toEqual([]);

    fireEvent.click(screen.getByRole("button", { name: "Remove LOG_LEVEL from table" }));
    fireEvent.click(within(screen.getByRole("group", { name: "Confirm removing LOG_LEVEL" })).getByRole("button", { name: "Remove" }));
    await waitFor(() => expect(calls.remove).toEqual(["LOG_LEVEL"]));
    await waitFor(() => expect(calls.list).toBe(2));
    expect(screen.getByRole("status").textContent).toBe("Removed LOG_LEVEL from the table. Scenes see the container value again.");
    expect(document.body.textContent).not.toContain("test-value-debug");
  });

  test("engine errors are shown exactly as returned", async () => {
    // Reveal: 404 `does not exist`.
    const reveal = fakeClient(ROWS, { get: new EnvRequestError("not_found", 404, "does not exist") });
    renderEnv(reveal.client);
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    fireEvent.click(screen.getByRole("button", { name: "Reveal API_TOKEN" }));
    const revealAlert = await within(row("API_TOKEN")).findByRole("alert");
    expect(revealAlert.querySelector("pre")?.textContent).toBe("does not exist");
    cleanup();

    // Set: 400 from the engine.
    const tooBig = "API_TOKEN: the value exceeds 8192 bytes";
    const set = fakeClient(ROWS, { set: new EnvRequestError("bad_request", 400, tooBig) });
    renderEnv(set.client);
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    setForm("API_TOKEN", "test-value");
    const setAlert = await screen.findByRole("alert");
    expect(setAlert.textContent).toContain("API_TOKEN was not saved.");
    expect(setAlert.querySelector("pre")?.textContent).toBe(tooBig);
    // The form keeps what was typed so it can be fixed.
    expect((screen.getByLabelText("Value") as HTMLTextAreaElement).value).toBe("test-value");
    cleanup();

    // Set: saved but not applied on this replica. The list is read again anyway.
    const replica = fakeClient(ROWS, { set: new EnvRequestError("engine", 500, "saved; could not be applied on this replica") });
    renderEnv(replica.client);
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    setForm("API_TOKEN", "test-value");
    expect((await screen.findByRole("alert")).querySelector("pre")?.textContent).toBe("saved; could not be applied on this replica");
    await waitFor(() => expect(replica.calls.list).toBe(2));
    cleanup();

    // Remove: 404 `it is not in the table` (someone removed it first).
    const remove = fakeClient(ROWS, { remove: new EnvRequestError("not_found", 404, "it is not in the table") });
    renderEnv(remove.client);
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    fireEvent.click(screen.getByRole("button", { name: "Remove API_TOKEN from table" }));
    fireEvent.click(screen.getByRole("button", { name: "Remove" }));
    const removeAlert = await screen.findByRole("alert");
    expect(removeAlert.textContent).toContain("API_TOKEN was not removed.");
    expect(removeAlert.querySelector("pre")?.textContent).toBe("it is not in the table");
  });

  test("empty and list error states", async () => {
    renderEnv(fakeClient([]).client);
    expect(await screen.findByText(/No variables yet/)).toBeTruthy();
    expect(document.querySelector("table")).toBeNull();
    cleanup();
    renderEnv(fakeClient(ROWS, { list: new EnvRequestError("unreachable", 502, "The console cannot reach the engine.") }).client);
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("The variables could not be loaded.");
    expect(alert.textContent).toContain("The console cannot reach the engine.");
    expect(document.querySelector("table")).toBeNull();
  });

  test("Refresh reads the list again and hides every revealed value", async () => {
    const { client, calls } = fakeClient();
    renderEnv(client);
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    fireEvent.click(screen.getByRole("button", { name: "Reveal REGION" }));
    await waitFor(() => expect(row("REGION").querySelector("pre.vc-env-secret")).not.toBeNull());
    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    expect(document.querySelector("pre.vc-env-secret")).toBeNull();
    await waitFor(() => expect(calls.list).toBe(2));
  });
});

describe("env vars page through the console server", () => {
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

  test("list, reveal, set, and remove reach the engine only from the server", async () => {
    const engine = envEngine();
    const { app } = testServer(engine);
    const transport = browserFetch(app);
    const signedIn = createSessionClient({ fetch: transport });
    expect((await signedIn.signIn(ADMIN_TOKEN)).ok).toBe(true);

    go("/env");
    render(<ConsoleApp console={createOssConsole({ env: { fetch: transport } })} session={signedIn} />);
    await waitFor(() => expect(bodyRows()).toHaveLength(2));
    expect(document.body.textContent).not.toContain("test-value");
    // The list did not ask for any value.
    expect(engine.requests.filter((request) => /\/admin\/env\/./.test(request.url))).toEqual([]);

    fireEvent.click(screen.getByRole("button", { name: "Reveal API_TOKEN" }));
    await waitFor(() => expect(row("API_TOKEN").querySelector("pre.vc-env-secret")?.textContent).toBe(SECRET_VALUE));

    setForm("NEW_VAR", "test-value-new");
    await waitFor(() => expect(engine.table.get("NEW_VAR")?.value).toBe("test-value-new"));
    await waitFor(() => expect(bodyRows().map((item) => item.dataset.envName)).toEqual(["API_TOKEN", "NEW_VAR", "REGION"]));
    const put = engine.requests.find((request) => request.method === "PUT");
    expect(put?.url).toBe("http://engine.test:8787/admin/env/NEW_VAR");
    expect(put?.body).toBe(JSON.stringify({ value: "test-value-new" }));

    fireEvent.click(screen.getByRole("button", { name: "Remove API_TOKEN from table" }));
    fireEvent.click(screen.getByRole("button", { name: "Remove" }));
    await waitFor(() => expect(bodyRows().map((item) => item.dataset.envName)).toEqual(["NEW_VAR", "REGION"]));
    expect(engine.table.has("API_TOKEN")).toBe(false);
    expect(document.body.textContent).not.toContain(SECRET_VALUE);

    // Every engine call came from the server; the token and the values never reached the URL.
    for (const request of engine.requests) {
      expect(request.url.startsWith("http://engine.test:8787/admin/")).toBe(true);
      expect(request.url).not.toContain("test-value");
    }
    expect(document.body.innerHTML).not.toContain(ADMIN_TOKEN);
    expectValueNowhereButTheScreen("test-value");
  });
});

describe("env vars page options for a host", () => {
  const REASON = "Set by the host. Change it in your project settings.";

  function renderWith(client: EnvClient, options: Omit<EnvPageOptions, "client">) {
    go("/env");
    return render(<ConsoleApp console={createConsole({ modules: [envModule({ client, ...options })] })} session={session} />);
  }

  test("defaults: no banner and no locked row", async () => {
    const { client } = fakeClient();
    renderEnv(client);
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    expect(screen.queryByRole("note")).toBeNull();
    expect(document.querySelector(".vc-page-notice, .vc-env-locked")).toBeNull();
    for (const name of ["API_TOKEN", "LOG_LEVEL", "REGION"]) {
      expect(within(row(name)).getByRole("button", { name: `Reveal ${name}` })).toBeTruthy();
    }
  });

  test("lockedNames makes a row read-only with the reason: no reveal, set, or remove", async () => {
    const { client, calls } = fakeClient();
    renderWith(client, { lockedNames: (name) => (name === "API_TOKEN" || name === "REGION" ? REASON : null) });
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    for (const name of ["API_TOKEN", "REGION"]) {
      const locked = within(row(name));
      expect(locked.queryByRole("button")).toBeNull();
      expect(locked.getByRole("note", { name: `${name} is read-only: ${REASON}` }).textContent).toBe(REASON);
    }
    // An unlocked row keeps its buttons.
    expect(within(row("LOG_LEVEL")).getAllByRole("button").map((button) => button.textContent)).toEqual(["Reveal", "Edit", "Remove from table"]);
    expect(calls.get).toEqual([]);
  });

  test("saving a locked name is refused in the form and nothing is sent", async () => {
    const { client, calls } = fakeClient();
    renderWith(client, { lockedNames: (name) => (name.startsWith("HOST_") ? REASON : null) });
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    setForm(" HOST_URL ", "test-value");
    expect((await screen.findByRole("alert")).textContent).toBe(REASON);
    expect(calls.set).toEqual([]);
    setForm("OTHER", "test-value");
    await waitFor(() => expect(calls.set).toEqual([["OTHER", "test-value"]]));
  });

  test("notice shows a banner at the top of the page", async () => {
    const { client } = fakeClient();
    renderWith(client, {
      notice: (
        <p>
          Changes apply to <strong>every</strong> environment.
        </p>
      ),
    });
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    const banner = screen.getByRole("note", { name: "Notice" });
    expect(banner.textContent).toBe("Changes apply to every environment.");
    expect(banner.querySelector("strong")?.textContent).toBe("every");
    expect(document.querySelector(".vc-page-env")?.firstElementChild).toBe(banner);
  });
});

describe("env vars page, read-only", () => {
  const NOTE = "Variables are managed elsewhere. This page lists their names and sources but cannot show, set, or remove them.";

  function renderReadOnly(client: EnvClient, options: Omit<EnvPageOptions, "client" | "readOnly"> = {}) {
    go("/env");
    return render(<ConsoleApp console={createConsole({ modules: [envModule({ client, readOnly: true, ...options })] })} session={session} />);
  }

  test("default: the form, reveal, and actions are shown", async () => {
    const { client } = fakeClient();
    renderEnv(client);
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    expect(screen.getByRole("form", { name: "Set a variable" })).toBeTruthy();
    expect(screen.queryByText(NOTE)).toBeNull();
    expect(document.querySelectorAll("thead th")).toHaveLength(5);
  });

  test("lists names and sources with a note, and no reveal, set, edit, or remove", async () => {
    const { client, calls } = fakeClient();
    renderReadOnly(client);
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    expect(screen.getByRole("note").textContent).toBe(NOTE);
    expect(screen.queryByRole("form", { name: "Set a variable" })).toBeNull();
    expect(document.querySelectorAll("thead th")).toHaveLength(3);
    for (const name of ["API_TOKEN", "LOG_LEVEL", "REGION"]) {
      expect(row(name).querySelectorAll("td")).toHaveLength(3);
      expect(within(row(name)).queryByRole("button")).toBeNull();
    }
    const page = document.querySelector<HTMLElement>(".vc-page-env");
    expect(within(page!).getAllByRole("button").map((button) => button.textContent)).toEqual(["Refresh"]);

    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    await waitFor(() => expect(calls.list).toBe(2));
    expect(calls.get).toEqual([]);
    expect(calls.set).toEqual([]);
    expect(calls.remove).toEqual([]);
    expect(document.body.textContent).not.toContain(SECRET_VALUE);
  });

  test("an empty list does not point to the form", async () => {
    const { client } = fakeClient([]);
    renderReadOnly(client);
    expect(await screen.findByText("No variables yet.")).toBeTruthy();
  });

  test("works with a notice and lockedNames: still nothing to change", async () => {
    const { client } = fakeClient();
    renderReadOnly(client, { notice: <p>Hosted.</p>, lockedNames: () => "Set by the host." });
    await waitFor(() => expect(bodyRows()).toHaveLength(3));
    expect(screen.getByRole("note", { name: "Notice" }).textContent).toBe("Hosted.");
    expect(within(document.querySelector<HTMLElement>(".vc-page-env")!).getAllByRole("button").map((button) => button.textContent)).toEqual(["Refresh"]);
    expect(document.querySelector(".vc-env-locked")).toBeNull();
  });
});
