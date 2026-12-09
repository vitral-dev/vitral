// Loaded by ui.test.ts after the DOM is registered. Not a test file on its own.
//
// The Keys page: both lists without key texts, revoked rows apart, create
// with the one-time key panel (copy, dismiss, refresh, leaving the page),
// revoke with a confirmation, error texts as the engine returned them, and
// that a key never reaches the URL or storage; then one pass through the
// real console server with a fake engine.

import { afterEach, describe, expect, test } from "bun:test";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import {
  createSessionClient,
  KeysRequestError,
  type ApiKeyEntry,
  type CreateApiKeyInput,
  type CreateDataBrowserKeyInput,
  type DataBrowserKeyEntry,
  type FetchLike,
  type KeysClient,
} from "../src/client";
import { createOssConsole } from "../src/oss";
import { createConsole } from "../src/registry";
import { ConsoleApp } from "../src/ui/shell";
import { envModule } from "../src/ui/pages/env";
import { keysModule, type KeyClipboard, type KeysPageOptions } from "../src/ui/pages/keys";
import {
  fakeId,
  fakeKeyText,
  fakePrefix,
  initialApiKeys,
  initialDataBrowserKeys,
  keysEngine,
  OLD_API_KEY_TEXT,
  OLD_DATA_BROWSER_KEY_TEXT,
} from "./keys-engine";
import { ADMIN_TOKEN, engineJson, ORIGIN, testServer } from "./helpers";

const NEW_API_KEY = fakeKeyText("vtk", 0xa1);
const NEW_DATA_BROWSER_KEY = fakeKeyText("vak", 0xb1);
/** Any full key text: the mark plus 64 hex. A prefix is 8 hex, so it never matches. */
const FULL_KEY = /v[at]k_[0-9a-f]{64}/;

type Failure = {
  listApi?: unknown;
  listDataBrowser?: unknown;
  createApi?: unknown;
  createDataBrowser?: unknown;
  revokeApi?: unknown;
  revokeDataBrowser?: unknown;
};

function fakeClient(failures: Failure = {}, start: { api?: ApiKeyEntry[]; dataBrowser?: DataBrowserKeyEntry[] } = {}) {
  const api = start.api ?? initialApiKeys();
  const dataBrowser = start.dataBrowser ?? initialDataBrowserKeys();
  const calls = {
    listApi: 0,
    listDataBrowser: 0,
    createApi: [] as CreateApiKeyInput[],
    createDataBrowser: [] as CreateDataBrowserKeyInput[],
    revokeApi: [] as string[],
    revokeDataBrowser: [] as string[],
  };
  const client: KeysClient = {
    async listApiKeys() {
      calls.listApi += 1;
      if (failures.listApi) throw failures.listApi;
      return api.map((row) => ({ ...row }));
    },
    async listDataBrowserKeys() {
      calls.listDataBrowser += 1;
      if (failures.listDataBrowser) throw failures.listDataBrowser;
      return dataBrowser.map((row) => ({ ...row, scopes: [...row.scopes] }));
    },
    async createApiKey(input) {
      calls.createApi.push(input);
      if (failures.createApi) throw failures.createApi;
      const id = fakeId("A", 50 + calls.createApi.length);
      const prefix = fakePrefix(NEW_API_KEY);
      api.push({ id, project: "vitral_test", name: input.name, prefix, tenant: input.tenant ?? null, createdAt: "2026-12-01T12:00:00+00:00", revokedAt: null, lastUsedAt: null });
      return { id, name: input.name, prefix, key: NEW_API_KEY };
    },
    async createDataBrowserKey(input) {
      calls.createDataBrowser.push(input);
      if (failures.createDataBrowser) throw failures.createDataBrowser;
      const id = fakeId("B", 50 + calls.createDataBrowser.length);
      const prefix = fakePrefix(NEW_DATA_BROWSER_KEY);
      dataBrowser.push({ id, name: input.name, prefix, scopes: [input.scope], createdAt: "2026-12-01T12:00:00+00:00", revokedAt: null });
      return { id, name: input.name, prefix, scopes: [input.scope], key: NEW_DATA_BROWSER_KEY };
    },
    async revokeApiKey(idOrName) {
      calls.revokeApi.push(idOrName);
      if (failures.revokeApi) throw failures.revokeApi;
      const row = api.find((item) => item.id === idOrName);
      if (!row) throw new KeysRequestError("not_found", 404, "does not exist");
      row.revokedAt ??= "2026-12-01T13:00:00+00:00";
      return { ...row };
    },
    async revokeDataBrowserKey(idOrName) {
      calls.revokeDataBrowser.push(idOrName);
      if (failures.revokeDataBrowser) throw failures.revokeDataBrowser;
      const row = dataBrowser.find((item) => item.id === idOrName);
      if (!row) throw new KeysRequestError("not_found", 404, "does not exist");
      row.revokedAt ??= "2026-12-01T13:00:00+00:00";
      return { ...row };
    },
  };
  return { client, calls, api, dataBrowser };
}

function fakeClipboard(fail = false) {
  const written: string[] = [];
  const clipboard: KeyClipboard = {
    async writeText(text) {
      if (fail) throw new Error("denied");
      written.push(text);
    },
  };
  return { clipboard, written };
}

function go(path: string) {
  window.history.replaceState(null, "", path);
}

const session = createSessionClient({ fetch: async () => engineJson(200, { authenticated: true }) });

function renderKeys(client: KeysClient, clipboard: KeyClipboard = fakeClipboard().clipboard) {
  go("/keys");
  return render(<ConsoleApp console={createConsole({ modules: [keysModule({ client, clipboard })] })} session={session} />);
}

function table(name: "API keys" | "Data-browser keys"): HTMLElement {
  return screen.getByRole("table", { name });
}

function rowsOf(name: "API keys" | "Data-browser keys"): HTMLElement[] {
  return [...table(name).querySelectorAll<HTMLElement>("tbody tr")];
}

function row(id: string): HTMLElement {
  const found = document.querySelector<HTMLElement>(`tr[data-key-id="${id}"]`);
  if (!found) throw new Error(`no row ${id}`);
  return found;
}

async function loaded(api = 3, dataBrowser = 2) {
  await waitFor(() => {
    expect(rowsOf("API keys")).toHaveLength(api);
    expect(rowsOf("Data-browser keys")).toHaveLength(dataBrowser);
  });
}

/** Every place a key text must never be written. */
function expectKeyNowhereButThePanel(key: string) {
  expect(window.location.href).not.toContain(key);
  expect(decodeURIComponent(window.location.href)).not.toContain(key);
  for (const storage of [window.localStorage, window.sessionStorage]) {
    for (let index = 0; index < storage.length; index += 1) {
      const name = storage.key(index) ?? "";
      expect(`${name}=${storage.getItem(name)}`).not.toContain(key);
    }
  }
  for (const name of ["API keys", "Data-browser keys"] as const) {
    const element = screen.queryByRole("table", { name });
    if (element) expect(element.innerHTML).not.toMatch(FULL_KEY);
  }
}

function createApi(name: string, tenant = "") {
  const form = screen.getByRole("form", { name: "Create an API key" });
  fireEvent.change(within(form).getByLabelText("Name"), { target: { value: name } });
  fireEvent.change(within(form).getByLabelText("Tenant (optional)"), { target: { value: tenant } });
  fireEvent.click(within(form).getByRole("button", { name: "Create API key" }));
}

function createDataBrowser(name: string, scope: string) {
  const form = screen.getByRole("form", { name: "Create a data-browser key" });
  fireEvent.change(within(form).getByLabelText("Name"), { target: { value: name } });
  fireEvent.change(within(form).getByLabelText("Scope"), { target: { value: scope } });
  fireEvent.click(within(form).getByRole("button", { name: "Create data-browser key" }));
}

afterEach(() => {
  cleanup();
  go("/");
});

describe("keys page", () => {
  test("the OSS console lists Keys after Env vars (then SQL readers and Metrics) and keeps /data home", async () => {
    go("/keys");
    const { client } = fakeClient();
    const definition = createOssConsole({ keys: { client } });
    expect(definition.home).toBe("/data");
    render(<ConsoleApp console={definition} session={session} />);
    const nav = screen.getByRole("navigation", { name: "Console" });
    const links = within(nav).getAllByRole("link");
    expect(links.map((link) => link.textContent)).toEqual(["Data browser", "Logs", "Env vars", "Keys", "SQL readers", "Metrics"]);
    expect(links[3]?.getAttribute("aria-current")).toBe("page");
    expect(screen.getAllByRole("heading", { level: 1 }).map((heading) => heading.textContent)).toEqual(["Keys"]);
    expect(screen.getAllByRole("heading", { level: 2 }).map((heading) => heading.textContent)).toEqual(["API keys", "Data-browser keys"]);
    expect(document.title).toBe("Keys · Vitral console");
    await loaded();
  });

  test("both lists show name, prefix, dates, tenant or scope, and status, with no key text", async () => {
    const { client } = fakeClient();
    renderKeys(client);
    expect(screen.getAllByText("Loading…").length).toBeGreaterThan(0);
    await loaded();

    const headers = (name: "API keys" | "Data-browser keys") => [...table(name).querySelectorAll("thead th")].map((cell) => cell.textContent);
    expect(headers("API keys")).toEqual(["Name", "Prefix", "Tenant", "Created (UTC)", "Last used (UTC)", "Status", "Actions"]);
    expect(headers("Data-browser keys")).toEqual(["Name", "Prefix", "Scope", "Created (UTC)", "Status", "Actions"]);

    const cells = (id: string) => [...row(id).querySelectorAll("td")].map((cell) => cell.textContent);
    expect(cells(fakeId("A", 1)).slice(0, 6)).toEqual(["backend", `${fakePrefix(OLD_API_KEY_TEXT)}…`, "All tenants", "2026-11-01 09:00:00", "2026-12-01 08:30:00", "Active"]);
    expect(cells(fakeId("A", 2)).slice(0, 6)).toEqual(["old-worker", `${fakePrefix(fakeKeyText("vtk", 2))}…`, "acme", "2026-10-01 09:00:00", "Never", "Revoked 2026-11-15 12:00:00"]);
    expect(cells(fakeId("A", 3))[2]).toBe("acme");
    expect(cells(fakeId("B", 1)).slice(0, 5)).toEqual(["browser-read", `${fakePrefix(OLD_DATA_BROWSER_KEY_TEXT)}…`, "data:read", "2026-11-02 09:00:00", "Active"]);
    expect(cells(fakeId("B", 2)).slice(0, 5)).toEqual(["auth-desk", `${fakePrefix(fakeKeyText("vak", 2))}…`, "auth:admin", "2026-11-03 09:00:00", "Revoked 2026-11-25 09:00:00"]);
    expect(row(fakeId("A", 1)).querySelector("time")?.getAttribute("datetime")).toBe("2026-11-01T09:00:00.123456+00:00");

    // Revoked rows are marked and offer no Revoke; active rows do.
    for (const id of [fakeId("A", 2), fakeId("B", 2)]) {
      expect(row(id).classList.contains("vc-keys-row-revoked")).toBe(true);
      expect(row(id).dataset.revoked).toBe("true");
      expect(within(row(id)).queryByRole("button")).toBeNull();
    }
    for (const id of [fakeId("A", 1), fakeId("A", 3), fakeId("B", 1)]) {
      expect(row(id).dataset.revoked).toBe("false");
      expect(within(row(id)).getAllByRole("button").map((button) => button.textContent)).toEqual(["Revoke"]);
    }

    // No key text anywhere, and no one-time panel.
    expect(document.body.innerHTML).not.toMatch(FULL_KEY);
    expect(document.querySelector(".vc-keys-secret")).toBeNull();
    // The note that the two families are not interchangeable.
    const note = screen.getByText(/They are not interchangeable/);
    expect(note.textContent).toContain("/api/query");
    expect(note.textContent).toContain("/admin/data/*");
    expect(note.textContent).toContain("/admin/auth/*");
  });

  test("create API key shows the key once with a warning; Copy copies it; Dismiss removes it from the document", async () => {
    const { client, calls } = fakeClient();
    const { clipboard, written } = fakeClipboard();
    renderKeys(client, clipboard);
    await loaded();

    createApi("  ci-runner ", " acme ");
    const panel = await screen.findByRole("region", { name: "New API key" });
    expect(calls.createApi).toEqual([{ name: "ci-runner", tenant: "acme" }]);
    expect(panel.querySelector("pre.vc-keys-secret")?.textContent).toBe(NEW_API_KEY);
    expect(within(panel).getByRole("note").textContent).toContain("It will not be shown again");
    expect(panel.textContent).toContain("ci-runner");

    // The list is read again, the new row shows only its prefix, and the form is cleared.
    await waitFor(() => expect(calls.listApi).toBe(2));
    await loaded(4, 2);
    expect(within(table("API keys")).getByText("ci-runner")).toBeTruthy();
    expect(table("API keys").textContent).not.toContain(NEW_API_KEY);
    expect((within(screen.getByRole("form", { name: "Create an API key" })).getByLabelText("Name") as HTMLInputElement).value).toBe("");
    expect(screen.getByRole("status", { name: "Status of API keys" }).textContent).toBe("Created the API key ci-runner.");
    expectKeyNowhereButThePanel(NEW_API_KEY);
    expect(window.location.pathname).toBe("/keys");
    expect(window.location.search).toBe("");
    expect(window.location.hash).toBe("");

    fireEvent.click(within(panel).getByRole("button", { name: "Copy key" }));
    await waitFor(() => expect(written).toEqual([NEW_API_KEY]));
    expect(within(panel).getByRole("status").textContent).toBe("Copied to the clipboard.");

    fireEvent.click(within(panel).getByRole("button", { name: "Dismiss" }));
    expect(screen.queryByRole("region", { name: "New API key" })).toBeNull();
    expect(document.body.innerHTML).not.toContain(NEW_API_KEY);
    expect(document.body.innerHTML).not.toMatch(FULL_KEY);
    expectKeyNowhereButThePanel(NEW_API_KEY);
  });

  test("an API key without a tenant is project-wide; an empty name is caught in the form", async () => {
    const { client, calls } = fakeClient();
    renderKeys(client);
    await loaded();
    createApi("   ");
    expect((await screen.findByRole("alert")).textContent).toBe("Enter a name for the key.");
    expect(calls.createApi).toEqual([]);
    createApi("backend-2");
    await waitFor(() => expect(calls.createApi).toEqual([{ name: "backend-2" }]));
    expect(await screen.findByRole("region", { name: "New API key" })).toBeTruthy();
  });

  test("create data-browser key needs a scope, then shows the key once; Refresh drops it", async () => {
    const { client, calls } = fakeClient();
    renderKeys(client);
    await loaded();

    createDataBrowser("browser-write", "");
    expect((await screen.findByRole("alert")).textContent).toBe("Choose a scope.");
    expect(calls.createDataBrowser).toEqual([]);

    createDataBrowser("browser-write", "data:write");
    const panel = await screen.findByRole("region", { name: "New data-browser key" });
    expect(calls.createDataBrowser).toEqual([{ name: "browser-write", scope: "data:write" }]);
    expect(panel.querySelector("pre.vc-keys-secret")?.textContent).toBe(NEW_DATA_BROWSER_KEY);
    await loaded(3, 3);
    expect(table("Data-browser keys").textContent).not.toContain(NEW_DATA_BROWSER_KEY);
    expectKeyNowhereButThePanel(NEW_DATA_BROWSER_KEY);
    // Only one family's panel.
    expect(screen.queryByRole("region", { name: "New API key" })).toBeNull();

    const lists = calls.listDataBrowser;
    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    expect(screen.queryByRole("region", { name: "New data-browser key" })).toBeNull();
    expect(document.body.innerHTML).not.toContain(NEW_DATA_BROWSER_KEY);
    await waitFor(() => expect(calls.listDataBrowser).toBe(lists + 1));
  });

  test("a second create replaces the first panel, and a failed copy says so", async () => {
    const { client } = fakeClient();
    renderKeys(client, fakeClipboard(true).clipboard);
    await loaded();
    createApi("first");
    const panel = await screen.findByRole("region", { name: "New API key" });
    fireEvent.click(within(panel).getByRole("button", { name: "Copy key" }));
    expect((await within(panel).findByText(/Could not copy/)).textContent).toBe("Could not copy. Select the key and copy it by hand.");

    createDataBrowser("second", "data:read");
    await screen.findByRole("region", { name: "New data-browser key" });
    expect(screen.queryByRole("region", { name: "New API key" })).toBeNull();
    expect(document.body.innerHTML).not.toContain(NEW_API_KEY);
  });

  test("leaving the page drops the key; coming back does not show it", async () => {
    const { client } = fakeClient();
    go("/keys");
    const definition = createConsole({ modules: [keysModule({ client, clipboard: fakeClipboard().clipboard }), envModule({ client: emptyEnv })] });
    render(<ConsoleApp console={definition} session={session} />);
    await loaded();
    createApi("ci");
    await screen.findByRole("region", { name: "New API key" });

    const nav = screen.getByRole("navigation", { name: "Console" });
    fireEvent.click(within(nav).getByRole("link", { name: "Env vars" }));
    await screen.findByRole("heading", { level: 1, name: "Env vars" });
    expect(document.body.innerHTML).not.toContain(NEW_API_KEY);

    fireEvent.click(within(nav).getByRole("link", { name: "Keys" }));
    await screen.findByRole("heading", { level: 1, name: "Keys" });
    await loaded(4, 2);
    expect(screen.queryByRole("region", { name: "New API key" })).toBeNull();
    expect(document.body.innerHTML).not.toContain(NEW_API_KEY);
    expectKeyNowhereButThePanel(NEW_API_KEY);
  });

  test("Revoke asks first, then revokes by id, reloads, and the row turns revoked without a Revoke button", async () => {
    const { client, calls } = fakeClient();
    renderKeys(client);
    await loaded();

    fireEvent.click(screen.getByRole("button", { name: "Revoke backend" }));
    const confirm = within(screen.getByRole("group", { name: "Confirm revoking backend" }));
    expect(confirm.getByText(/Calls with it fail from now on/)).toBeTruthy();
    fireEvent.click(confirm.getByRole("button", { name: "Cancel" }));
    expect(calls.revokeApi).toEqual([]);
    expect(screen.queryByRole("group", { name: "Confirm revoking backend" })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Revoke backend" }));
    fireEvent.click(within(screen.getByRole("group", { name: "Confirm revoking backend" })).getByRole("button", { name: "Revoke" }));
    await waitFor(() => expect(calls.revokeApi).toEqual([fakeId("A", 1)]));
    await waitFor(() => expect(calls.listApi).toBe(2));
    await waitFor(() => expect(row(fakeId("A", 1)).dataset.revoked).toBe("true"));
    expect(within(row(fakeId("A", 1))).queryByRole("button")).toBeNull();
    expect(row(fakeId("A", 1)).textContent).toContain("Revoked 2026-12-01 13:00:00");
    expect(screen.getByRole("status", { name: "Status of API keys" }).textContent).toBe("Revoked the API key backend. Calls with it fail from now on.");

    // The data-browser family revokes through its own call.
    fireEvent.click(screen.getByRole("button", { name: "Revoke browser-read" }));
    fireEvent.click(within(screen.getByRole("group", { name: "Confirm revoking browser-read" })).getByRole("button", { name: "Revoke" }));
    await waitFor(() => expect(calls.revokeDataBrowser).toEqual([fakeId("B", 1)]));
    expect(calls.revokeApi).toEqual([fakeId("A", 1)]);
  });

  test("revoking the key whose text is on screen drops the panel", async () => {
    const { client, calls } = fakeClient();
    renderKeys(client);
    await loaded();
    createApi("short-lived");
    await screen.findByRole("region", { name: "New API key" });
    await loaded(4, 2);
    const id = fakeId("A", 51);
    fireEvent.click(screen.getByRole("button", { name: "Revoke short-lived" }));
    fireEvent.click(within(screen.getByRole("group", { name: "Confirm revoking short-lived" })).getByRole("button", { name: "Revoke" }));
    await waitFor(() => expect(calls.revokeApi).toEqual([id]));
    expect(screen.queryByRole("region", { name: "New API key" })).toBeNull();
    expect(document.body.innerHTML).not.toContain(NEW_API_KEY);
  });

  test("engine errors are shown exactly as returned", async () => {
    // Create: 409, name taken.
    const taken = "an active key with that name already exists";
    const create = fakeClient({ createApi: new KeysRequestError("conflict", 409, taken) });
    renderKeys(create.client);
    await loaded();
    createApi("backend");
    const createAlert = await screen.findByRole("alert");
    expect(createAlert.textContent).toContain("The API key backend was not created.");
    expect(createAlert.querySelector("pre")?.textContent).toBe(taken);
    expect(screen.queryByRole("region", { name: "New API key" })).toBeNull();
    // The form keeps what was typed so it can be fixed.
    expect((within(screen.getByRole("form", { name: "Create an API key" })).getByLabelText("Name") as HTMLInputElement).value).toBe("backend");
    cleanup();

    // Create: 400 `invalid scope`.
    const scope = fakeClient({ createDataBrowser: new KeysRequestError("bad_request", 400, "invalid scope") });
    renderKeys(scope.client);
    await loaded();
    createDataBrowser("x", "data:read");
    expect((await screen.findByRole("alert")).querySelector("pre")?.textContent).toBe("invalid scope");
    cleanup();

    // Revoke: 404 `does not exist` (someone revoked it first), and 409.
    for (const [error, text] of [
      [new KeysRequestError("not_found", 404, "does not exist"), "does not exist"],
      [new KeysRequestError("conflict", 409, "matches one key's id and another key's name"), "matches one key's id and another key's name"],
    ] as const) {
      const revoke = fakeClient({ revokeDataBrowser: error });
      renderKeys(revoke.client);
      await loaded();
      fireEvent.click(screen.getByRole("button", { name: "Revoke browser-read" }));
      fireEvent.click(screen.getByRole("button", { name: "Revoke" }));
      const alert = await screen.findByRole("alert");
      expect(alert.textContent).toContain("The data-browser key browser-read was not revoked.");
      expect(alert.querySelector("pre")?.textContent).toBe(text);
      // The list is read again anyway.
      await waitFor(() => expect(revoke.calls.listDataBrowser).toBe(2));
      cleanup();
    }
  });

  test("empty and list error states, per family", async () => {
    renderKeys(fakeClient({}, { api: [], dataBrowser: [] }).client);
    expect(await screen.findByText(/No API keys yet/)).toBeTruthy();
    expect(await screen.findByText(/No data-browser keys yet/)).toBeTruthy();
    expect(document.querySelector("table")).toBeNull();
    cleanup();

    renderKeys(fakeClient({ listApi: new KeysRequestError("unreachable", 502, "The console cannot reach the engine.") }).client);
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("The API keys could not be loaded.");
    expect(alert.textContent).toContain("The console cannot reach the engine.");
    expect(screen.queryByRole("table", { name: "API keys" })).toBeNull();
    // The other family still loads.
    await waitFor(() => expect(rowsOf("Data-browser keys")).toHaveLength(2));
  });
});

const emptyEnv = {
  async list() {
    return [];
  },
  async get(): Promise<never> {
    throw new Error("unused");
  },
  async set() {},
  async remove() {},
};

describe("keys page through the console server", () => {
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

  test("list, create, and revoke reach the engine only from the server, and the key stays out of the list and URLs", async () => {
    // The engine leaks a key text in its lists: the page must still not show it.
    const engine = keysEngine({ leakInList: true });
    const { app } = testServer(engine);
    const transport = browserFetch(app);
    const signedIn = createSessionClient({ fetch: transport });
    expect((await signedIn.signIn(ADMIN_TOKEN)).ok).toBe(true);
    const { clipboard, written } = fakeClipboard();

    go("/keys");
    render(<ConsoleApp console={createOssConsole({ keys: { fetch: transport, clipboard } })} session={signedIn} />);
    await loaded();
    expect(document.body.innerHTML).not.toMatch(FULL_KEY);

    createApi("ci-runner", "acme");
    const panel = await screen.findByRole("region", { name: "New API key" });
    const issued = engine.issued[0] ?? "-";
    expect(issued.startsWith("vtk_")).toBe(true);
    expect(panel.querySelector("pre.vc-keys-secret")?.textContent).toBe(issued);
    await loaded(4, 2);
    // The engine now leaks this key in every listed row; the table still shows only prefixes.
    expect(table("API keys").innerHTML).not.toMatch(FULL_KEY);
    fireEvent.click(within(panel).getByRole("button", { name: "Copy key" }));
    await waitFor(() => expect(written).toEqual([issued]));

    const post = engine.requests.find((request) => request.method === "POST");
    expect(post?.url).toBe("http://engine.test:8787/admin/keys");
    expect(post?.body).toBe(JSON.stringify({ name: "ci-runner", tenant: "acme" }));

    createDataBrowser("desk", "auth:admin");
    const dataBrowserPanel = await screen.findByRole("region", { name: "New data-browser key" });
    const issuedDataBrowser = engine.issued[1] ?? "-";
    expect(dataBrowserPanel.querySelector("pre.vc-keys-secret")?.textContent).toBe(issuedDataBrowser);
    expect(document.body.innerHTML).not.toContain(issued);
    await loaded(4, 3);
    expect(engine.dataBrowserKeys.at(-1)?.scopes).toEqual(["auth:admin"]);

    fireEvent.click(within(dataBrowserPanel).getByRole("button", { name: "Dismiss" }));
    expect(document.body.innerHTML).not.toMatch(FULL_KEY);

    fireEvent.click(screen.getByRole("button", { name: "Revoke tenant-sync" }));
    fireEvent.click(within(screen.getByRole("group", { name: "Confirm revoking tenant-sync" })).getByRole("button", { name: "Revoke" }));
    await waitFor(() => expect(row(fakeId("A", 3)).dataset.revoked).toBe("true"));
    const remove = engine.requests.find((request) => request.method === "DELETE");
    expect(remove?.url).toBe(`http://engine.test:8787/admin/keys/${fakeId("A", 3)}`);
    expect(engine.apiKeys.find((item) => item.name === "tenant-sync")?.revokedAt).not.toBeNull();

    // Every engine call came from the server; no key text or token in any URL or on the page.
    for (const request of engine.requests) {
      expect(request.url.startsWith("http://engine.test:8787/admin/")).toBe(true);
      expect(request.url).not.toMatch(FULL_KEY);
    }
    expect(document.body.innerHTML).not.toContain(ADMIN_TOKEN);
    for (const key of engine.issued) expectKeyNowhereButThePanel(key);
  });
});

describe("keys page options for a host", () => {
  function renderWith(client: KeysClient, options: Omit<KeysPageOptions, "client" | "clipboard">) {
    go("/keys");
    return render(
      <ConsoleApp console={createConsole({ modules: [keysModule({ client, clipboard: fakeClipboard().clipboard, ...options })] })} session={session} />,
    );
  }

  test("defaults: the tenant field, the data-browser section, and Revoke on every active row", async () => {
    const { client, calls } = fakeClient();
    renderKeys(client);
    await loaded();
    const form = screen.getByRole("form", { name: "Create an API key" });
    expect(within(form).getByLabelText("Tenant (optional)")).toBeTruthy();
    expect(screen.getAllByRole("heading", { level: 2 }).map((heading) => heading.textContent)).toEqual(["API keys", "Data-browser keys"]);
    expect(calls.listDataBrowser).toBe(1);
    expect(document.querySelector(".vc-keys-read-only")).toBeNull();
    expect(screen.queryByRole("note")).toBeNull();
  });

  test("fixedTenant hides the tenant field, always sends that tenant, and lists only its keys", async () => {
    const { client, calls } = fakeClient();
    renderWith(client, { fixedTenant: "acme" });
    // `backend` (no tenant) is not listed; the two `acme` keys are.
    await loaded(2, 2);
    expect(rowsOf("API keys").map((item) => item.dataset.keyId)).toEqual([fakeId("A", 2), fakeId("A", 3)]);
    const form = screen.getByRole("form", { name: "Create an API key" });
    expect(within(form).queryByLabelText("Tenant (optional)")).toBeNull();
    expect(form.textContent).toContain("scoped to tenant acme");

    fireEvent.change(within(form).getByLabelText("Name"), { target: { value: " ci " } });
    fireEvent.click(within(form).getByRole("button", { name: "Create API key" }));
    await screen.findByRole("region", { name: "New API key" });
    expect(calls.createApi).toEqual([{ name: "ci", tenant: "acme" }]);
    await loaded(3, 2);
  });

  test("fixedTenant with no keys of that tenant says so", async () => {
    const { client } = fakeClient();
    renderWith(client, { fixedTenant: "beta" });
    expect(await screen.findByText("No API keys for tenant beta yet. Create one above.")).toBeTruthy();
  });

  test("dataBrowserKeys: false hides that section and never calls its endpoints", async () => {
    const { client, calls } = fakeClient();
    renderWith(client, { dataBrowserKeys: false });
    await waitFor(() => expect(rowsOf("API keys")).toHaveLength(3));
    expect(screen.getAllByRole("heading", { level: 2 }).map((heading) => heading.textContent)).toEqual(["API keys"]);
    expect(screen.queryByRole("form", { name: "Create a data-browser key" })).toBeNull();
    expect(screen.queryByRole("table", { name: "Data-browser keys" })).toBeNull();
    expect(screen.queryByText(/They are not interchangeable/)).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    await waitFor(() => expect(calls.listApi).toBe(2));
    expect(calls.listDataBrowser).toBe(0);
    expect(calls.createDataBrowser).toEqual([]);
    expect(calls.revokeDataBrowser).toEqual([]);
  });

  test("reservedNames makes those rows read-only with the reason and refuses creating that name", async () => {
    const { client, calls } = fakeClient();
    const reason = "Managed by the host; it cannot be changed here.";
    renderWith(client, { reservedNames: (name) => (name === "backend" || name === "browser-read" ? reason : null) });
    await loaded();
    for (const id of [fakeId("A", 1), fakeId("B", 1)]) {
      expect(within(row(id)).queryByRole("button")).toBeNull();
      expect(within(row(id)).getByRole("note", { name: `Read-only: ${reason}` }).textContent).toBe(reason);
    }
    // Other active rows keep Revoke.
    expect(within(row(fakeId("A", 3))).getAllByRole("button").map((button) => button.textContent)).toEqual(["Revoke"]);

    createApi(" backend ");
    expect((await screen.findByRole("alert")).textContent).toBe(reason);
    createDataBrowser("browser-read", "data:read");
    await waitFor(() => expect(screen.getAllByRole("alert").map((alert) => alert.textContent)).toEqual([reason, reason]));
    expect(calls.createApi).toEqual([]);
    expect(calls.createDataBrowser).toEqual([]);
    expect(calls.revokeApi).toEqual([]);
  });
});
