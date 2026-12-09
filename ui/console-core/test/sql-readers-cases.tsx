// Loaded by ui.test.ts after the DOM is registered. Not a test file on its own.
//
// The SQL readers page: the list without passwords, the hardening warning,
// create with the one-time password panel (copy, dismiss, refresh, leaving
// the page), allowed IPs, revoke with a confirmation, error texts as the
// engine returned them, and that a password never reaches the URL or
// storage; then one pass through the real console server with a fake engine.

import { afterEach, describe, expect, test } from "bun:test";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import {
  createSessionClient,
  SqlReadersRequestError,
  type CreateSqlReaderInput,
  type FetchLike,
  type SqlHardening,
  type SqlReaderEntry,
  type SqlReadersClient,
} from "../src/client";
import { createOssConsole } from "../src/oss";
import { createConsole } from "../src/registry";
import { ConsoleApp } from "../src/ui/shell";
import { envModule } from "../src/ui/pages/env";
import { sqlReadersModule, type SqlReaderClipboard } from "../src/ui/pages/sql-readers";
import { DATABASE, existsError, fakePassword, initialReaders, missingError, OLD_PASSWORD, sqlReadersEngine, UNHARDENED_ERROR } from "./sql-readers-engine";
import { ADMIN_TOKEN, engineJson, ORIGIN, testServer } from "./helpers";

const NEW_PASSWORD = fakePassword(77);
const METABASE = `${DATABASE}_metabase`;
const AGENCY = `${DATABASE}_agency`;
const RESTORED = `${DATABASE}_restored`;

type Failure = { list?: unknown; create?: unknown; setAllowedIps?: unknown; revoke?: unknown };

function fakeClient(failures: Failure = {}, start: { readers?: SqlReaderEntry[]; hardening?: SqlHardening | null } = {}) {
  const readers = start.readers ?? initialReaders();
  const hardening = start.hardening === undefined ? { status: "ok", missing: [] } : start.hardening;
  const calls = {
    list: 0,
    create: [] as CreateSqlReaderInput[],
    setAllowedIps: [] as [string, string[]][],
    revoke: [] as string[],
  };
  const client: SqlReadersClient = {
    async list() {
      calls.list += 1;
      if (failures.list) throw failures.list;
      return { readers: readers.map((row) => ({ ...row, tenants: row.tenants && [...row.tenants], allowedIps: [...row.allowedIps] })), hardening };
    },
    async create(input) {
      calls.create.push(input);
      if (failures.create) throw failures.create;
      const role = `${DATABASE}_${input.name}`;
      const tenants = input.tenants && input.tenants.length > 0 ? input.tenants : null;
      const allowedIps = (input.allowedIps ?? []).map((ip) => (ip.includes("/") ? ip : `${ip}/32`));
      readers.push({ role, tenants, allowedIps, createdAt: "2026-12-01T12:00:00+00:00", roleExists: true, login: true });
      return { role, password: NEW_PASSWORD, database: DATABASE, schema: "vitral_read", tenants, allowedIps, connections: input.connections ?? 5, skipped: [] };
    },
    async setAllowedIps(name, allowedIps) {
      calls.setAllowedIps.push([name, allowedIps]);
      if (failures.setAllowedIps) throw failures.setAllowedIps;
      const row = readers.find((item) => item.role === name || item.role === `${DATABASE}_${name}`);
      if (!row) throw new SqlReadersRequestError("not_found", 404, missingError(name));
      row.allowedIps = allowedIps.map((ip) => (ip.includes("/") ? ip : `${ip}/32`));
      return { ...row };
    },
    async revoke(name) {
      calls.revoke.push(name);
      if (failures.revoke) throw failures.revoke;
      const index = readers.findIndex((item) => item.role === name || item.role === `${DATABASE}_${name}`);
      if (index < 0) throw new SqlReadersRequestError("not_found", 404, missingError(name));
      const [row] = readers.splice(index, 1);
      return { role: row?.role ?? name, revoked: true };
    },
  };
  return { client, calls, readers };
}

function fakeClipboard(fail = false) {
  const written: string[] = [];
  const clipboard: SqlReaderClipboard = {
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

function renderReaders(client: SqlReadersClient, clipboard: SqlReaderClipboard = fakeClipboard().clipboard) {
  go("/sql-readers");
  return render(<ConsoleApp console={createConsole({ modules: [sqlReadersModule({ client, clipboard })] })} session={session} />);
}

function table(): HTMLElement {
  return screen.getByRole("table", { name: "SQL readers" });
}

function rows(): HTMLElement[] {
  return [...table().querySelectorAll<HTMLElement>("tbody tr")];
}

function row(role: string): HTMLElement {
  const found = document.querySelector<HTMLElement>(`tr[data-role="${role}"]`);
  if (!found) throw new Error(`no row ${role}`);
  return found;
}

async function loaded(count = 3) {
  await waitFor(() => expect(rows()).toHaveLength(count));
}

/** Every place a password must never be written. */
function expectPasswordNowhereButThePanel(password: string) {
  expect(window.location.href).not.toContain(password);
  expect(decodeURIComponent(window.location.href)).not.toContain(password);
  for (const storage of [window.localStorage, window.sessionStorage]) {
    for (let index = 0; index < storage.length; index += 1) {
      const name = storage.key(index) ?? "";
      expect(`${name}=${storage.getItem(name)}`).not.toContain(password);
    }
  }
  const element = screen.queryByRole("table", { name: "SQL readers" });
  if (element) expect(element.innerHTML).not.toContain("test-password-not-real");
}

function fillCreate(fields: { name: string; tenants?: string; allowedIps?: string; connections?: string }) {
  const form = screen.getByRole("form", { name: "Create a SQL reader" });
  fireEvent.change(within(form).getByLabelText("Name"), { target: { value: fields.name } });
  if (fields.tenants !== undefined) fireEvent.change(within(form).getByLabelText("Tenants (optional)"), { target: { value: fields.tenants } });
  if (fields.allowedIps !== undefined) fireEvent.change(within(form).getByLabelText("Allowed IPs (optional)"), { target: { value: fields.allowedIps } });
  if (fields.connections !== undefined) fireEvent.change(within(form).getByLabelText("Connections"), { target: { value: fields.connections } });
  fireEvent.click(within(form).getByRole("button", { name: "Create reader" }));
}

function confirmRevoke(role: string) {
  fireEvent.click(screen.getByRole("button", { name: `Revoke ${role}` }));
  fireEvent.click(within(screen.getByRole("group", { name: `Confirm revoking ${role}` })).getByRole("button", { name: "Revoke" }));
}

function editIps(role: string, text: string) {
  fireEvent.click(screen.getByRole("button", { name: `Edit allowed IPs of ${role}` }));
  const form = screen.getByRole("form", { name: `Allowed IPs of ${role}` });
  fireEvent.change(within(form).getByLabelText("Allowed IPs"), { target: { value: text } });
  fireEvent.click(within(form).getByRole("button", { name: "Save" }));
}

afterEach(() => {
  cleanup();
  go("/");
});

describe("SQL readers page", () => {
  test("the OSS console lists SQL readers before Metrics and keeps /data home", async () => {
    go("/sql-readers");
    const { client } = fakeClient();
    const definition = createOssConsole({ sqlReaders: { client } });
    expect(definition.home).toBe("/data");
    render(<ConsoleApp console={definition} session={session} />);
    const nav = screen.getByRole("navigation", { name: "Console" });
    const links = within(nav).getAllByRole("link");
    expect(links.map((link) => link.textContent)).toEqual(["Data browser", "Logs", "Env vars", "Keys", "SQL readers", "Metrics"]);
    expect(links[4]?.getAttribute("aria-current")).toBe("page");
    expect(screen.getAllByRole("heading", { level: 1 }).map((heading) => heading.textContent)).toEqual(["SQL readers"]);
    expect(document.title).toBe("SQL readers · Vitral console");
    await loaded();
  });

  test("the list shows role, tenants, allowed IPs, creation, and status, with no password", async () => {
    const { client } = fakeClient();
    renderReaders(client);
    expect(screen.getByText("Loading…")).toBeTruthy();
    await loaded();

    expect([...table().querySelectorAll("thead th")].map((cell) => cell.textContent)).toEqual([
      "Role",
      "Tenants",
      "Allowed IPs",
      "Created (UTC)",
      "Status",
      "Actions",
    ]);
    const cells = (role: string) => [...row(role).querySelectorAll("td")].map((cell) => cell.textContent);
    expect(cells(METABASE).slice(0, 5)).toEqual([METABASE, "All tenants", "None", "2026-11-01 09:00:00", "Active"]);
    expect(cells(AGENCY).slice(0, 5)).toEqual([AGENCY, "acmebeta", "203.0.113.0/24198.51.100.7/32", "2026-11-10 10:00:00", "Active"]);
    expect(cells(RESTORED).slice(0, 5)).toEqual([RESTORED, "acme", "None", "2026-10-01 08:00:00", "Role missing"]);
    expect(row(METABASE).querySelector("time")?.getAttribute("datetime")).toBe("2026-11-01T09:00:00.123456+00:00");
    expect(within(row(METABASE)).getAllByRole("button").map((button) => button.textContent)).toEqual(["Edit IPs", "Revoke"]);

    // No password anywhere, no one-time panel, and no hardening warning when it is ok.
    expect(document.body.innerHTML).not.toContain("test-password-not-real");
    expect(document.body.innerHTML).not.toContain(OLD_PASSWORD);
    expect(document.querySelector(".vc-keys-secret")).toBeNull();
    expect(screen.queryByRole("note", { name: "Database hardening" })).toBeNull();
    // The read-only note.
    const note = screen.getByText(/Read-only Postgres logins for reporting tools/);
    expect(note.textContent).toContain("cannot write");
    expect(note.textContent).toContain("shown only once");
    // What the allowed IPs do: the SQL door admits a reader only from its networks.
    const ipsNote = screen.getByText(/The engine stores the allowed IPs of each reader/);
    expect(ipsNote.textContent).toContain("If you use vitral sql-door, it only admits a reader from the networks in its list, and an empty list admits none.");
    expect(ipsNote.textContent).toContain("pg_hba.conf");
  });

  test("a disabled login is marked", async () => {
    const readers = initialReaders();
    readers[0] = { ...readers[0]!, login: false };
    renderReaders(fakeClient({}, { readers }).client);
    await loaded();
    expect(row(METABASE).textContent).toContain("Login disabled");
  });

  test("a pending hardening shows a warning with what is missing and where to read more", async () => {
    renderReaders(fakeClient({}, { hardening: { status: "pending", missing: ["lo_import", "pg_advisory_lock"] } }).client);
    const warning = await screen.findByRole("note", { name: "Database hardening" });
    expect(warning.textContent).toContain("not hardened yet (status: pending)");
    expect(warning.textContent).toContain("vitral sql harden --print");
    expect(warning.textContent).toContain("When the engine's role is not a superuser, the superuser must also run it on template1.");
    expect(warning.textContent).toContain("docs/operations/sql-read.md");
    const missing = within(warning).getByRole("list", { name: "Missing hardening steps" });
    expect([...missing.querySelectorAll("li")].map((item) => item.textContent)).toEqual(["lo_import", "pg_advisory_lock"]);
    await loaded();
  });

  test("create shows the password once with the connection fields; Copy copies it; Dismiss removes it from the document", async () => {
    const { client, calls } = fakeClient();
    const { clipboard, written } = fakeClipboard();
    renderReaders(client, clipboard);
    await loaded();

    fillCreate({ name: " looker ", tenants: "acme\n beta \n", allowedIps: "203.0.113.9, 198.51.100.0/24", connections: "2" });
    const panel = await screen.findByRole("region", { name: "New SQL reader" });
    expect(calls.create).toEqual([{ name: "looker", tenants: ["acme", "beta"], allowedIps: ["203.0.113.9", "198.51.100.0/24"], connections: 2 }]);
    expect(panel.querySelector("pre.vc-keys-secret")?.textContent).toBe(NEW_PASSWORD);
    expect(within(panel).getByRole("note").textContent).toContain("It will not be shown again");
    const fields = Object.fromEntries(
      [...panel.querySelectorAll(".vc-sql-details > div")].map((item) => [item.querySelector("dt")?.textContent, item.querySelector("dd")?.textContent]),
    );
    expect(fields).toEqual({
      User: `${DATABASE}_looker`,
      Database: DATABASE,
      Schema: "vitral_read",
      Password: NEW_PASSWORD,
      Tenants: "acme, beta",
      "Allowed IPs": "203.0.113.9/32, 198.51.100.0/24",
      Connections: "2",
    });
    // Host and port are not in the API, and the page does not make them up.
    expect(panel.textContent).not.toMatch(/\bHost\b:|\bPort\b:/);
    expect(panel.textContent).toContain("the engine does not return them");

    // The list is read again, the new row has no password, and the form is reset.
    await waitFor(() => expect(calls.list).toBe(2));
    await loaded(4);
    expect(table().textContent).toContain(`${DATABASE}_looker`);
    expect(table().textContent).not.toContain(NEW_PASSWORD);
    const form = screen.getByRole("form", { name: "Create a SQL reader" });
    expect((within(form).getByLabelText("Name") as HTMLInputElement).value).toBe("");
    expect((within(form).getByLabelText("Connections") as HTMLInputElement).value).toBe("5");
    expect(screen.getByRole("status", { name: "Status of SQL readers" }).textContent).toBe(`Created the SQL reader ${DATABASE}_looker.`);
    expectPasswordNowhereButThePanel(NEW_PASSWORD);
    expect(window.location.pathname).toBe("/sql-readers");
    expect(window.location.search).toBe("");
    expect(window.location.hash).toBe("");

    fireEvent.click(within(panel).getByRole("button", { name: "Copy password" }));
    await waitFor(() => expect(written).toEqual([NEW_PASSWORD]));
    expect(within(panel).getByRole("status").textContent).toBe("Copied to the clipboard.");

    fireEvent.click(within(panel).getByRole("button", { name: "Dismiss" }));
    expect(screen.queryByRole("region", { name: "New SQL reader" })).toBeNull();
    expect(document.body.innerHTML).not.toContain(NEW_PASSWORD);
    expectPasswordNowhereButThePanel(NEW_PASSWORD);
  });

  test("the form sends the default 5 connections and refuses bad input before any request", async () => {
    const { client, calls } = fakeClient();
    renderReaders(client);
    await loaded();
    const cases: [Parameters<typeof fillCreate>[0], string][] = [
      [{ name: "   " }, "Enter a name for the reader."],
      [{ name: "vitral_browser" }, "vitral_browser is reserved for the data browser. Choose another name."],
      [{ name: "Bad-Name" }, "Use 1 to 32 lowercase letters, digits, or _, starting with a letter."],
      [{ name: "1st" }, "Use 1 to 32 lowercase letters, digits, or _, starting with a letter."],
      [{ name: "ok", connections: "0" }, "Connections must be a whole number from 1 to 100."],
      [{ name: "ok", connections: "101" }, "Connections must be a whole number from 1 to 100."],
      [{ name: "ok", connections: "2.5" }, "Connections must be a whole number from 1 to 100."],
      [{ name: "ok", connections: "5", allowedIps: Array.from({ length: 33 }, (_, i) => `192.0.2.${i}`).join("\n") }, "At most 32 networks per reader."],
    ];
    for (const [fields, message] of cases) {
      fillCreate(fields);
      expect((await screen.findByRole("alert")).textContent).toBe(message);
    }
    expect(calls.create).toEqual([]);

    fillCreate({ name: "plain", allowedIps: "", connections: "5" });
    await waitFor(() => expect(calls.create).toEqual([{ name: "plain", tenants: [], allowedIps: [], connections: 5 }]));
    expect(await screen.findByRole("region", { name: "New SQL reader" })).toBeTruthy();
  });

  test("Refresh drops the password; another create replaces it; a failed copy says so", async () => {
    const { client, calls } = fakeClient();
    renderReaders(client, fakeClipboard(true).clipboard);
    await loaded();
    fillCreate({ name: "first" });
    const panel = await screen.findByRole("region", { name: "New SQL reader" });
    fireEvent.click(within(panel).getByRole("button", { name: "Copy password" }));
    expect((await within(panel).findByText(/Could not copy/)).textContent).toBe("Could not copy. Select the password and copy it by hand.");

    const lists = calls.list;
    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    expect(screen.queryByRole("region", { name: "New SQL reader" })).toBeNull();
    expect(document.body.innerHTML).not.toContain(NEW_PASSWORD);
    await waitFor(() => expect(calls.list).toBe(lists + 1));
    await loaded(4);

    fillCreate({ name: "second" });
    const second = await screen.findByRole("region", { name: "New SQL reader" });
    expect(second.textContent).toContain(`${DATABASE}_second`);
    expect(second.textContent).not.toContain(`${DATABASE}_first`);
    expect(screen.getAllByRole("region", { name: "New SQL reader" })).toHaveLength(1);
  });

  test("leaving the page drops the password; coming back does not show it", async () => {
    const { client } = fakeClient();
    go("/sql-readers");
    const definition = createConsole({ modules: [sqlReadersModule({ client, clipboard: fakeClipboard().clipboard }), envModule({ client: emptyEnv })] });
    render(<ConsoleApp console={definition} session={session} />);
    await loaded();
    fillCreate({ name: "ci" });
    await screen.findByRole("region", { name: "New SQL reader" });

    const nav = screen.getByRole("navigation", { name: "Console" });
    fireEvent.click(within(nav).getByRole("link", { name: "Env vars" }));
    await screen.findByRole("heading", { level: 1, name: "Env vars" });
    expect(document.body.innerHTML).not.toContain(NEW_PASSWORD);

    fireEvent.click(within(nav).getByRole("link", { name: "SQL readers" }));
    await screen.findByRole("heading", { level: 1, name: "SQL readers" });
    await loaded(4);
    expect(screen.queryByRole("region", { name: "New SQL reader" })).toBeNull();
    expect(document.body.innerHTML).not.toContain(NEW_PASSWORD);
    expectPasswordNowhereButThePanel(NEW_PASSWORD);
  });

  test("Edit IPs saves a new list, can empty it, and Cancel sends nothing", async () => {
    const { client, calls } = fakeClient();
    renderReaders(client);
    await loaded();

    fireEvent.click(screen.getByRole("button", { name: `Edit allowed IPs of ${AGENCY}` }));
    const form = screen.getByRole("form", { name: `Allowed IPs of ${AGENCY}` });
    expect((within(form).getByLabelText("Allowed IPs") as HTMLTextAreaElement).value).toBe("203.0.113.0/24\n198.51.100.7/32");
    fireEvent.click(within(form).getByRole("button", { name: "Cancel" }));
    expect(screen.queryByRole("form", { name: `Allowed IPs of ${AGENCY}` })).toBeNull();
    expect(calls.setAllowedIps).toEqual([]);

    editIps(METABASE, "192.0.2.1\n198.51.100.0/24");
    await waitFor(() => expect(calls.setAllowedIps).toEqual([[METABASE, ["192.0.2.1", "198.51.100.0/24"]]]));
    await waitFor(() => expect(row(METABASE).textContent).toContain("192.0.2.1/32"));
    expect(screen.getByRole("status", { name: "Status of SQL readers" }).textContent).toBe(`Saved the allowed IPs of ${METABASE}.`);
    expect(screen.queryByRole("form", { name: `Allowed IPs of ${METABASE}` })).toBeNull();

    editIps(AGENCY, "   ");
    await waitFor(() => expect(calls.setAllowedIps.at(-1)).toEqual([AGENCY, []]));
    await waitFor(() => expect([...row(AGENCY).querySelectorAll("td")][2]?.textContent).toBe("None"));
    expect(screen.getByRole("status", { name: "Status of SQL readers" }).textContent).toBe(`Cleared the allowed IPs of ${AGENCY}.`);
    expect(calls.list).toBeGreaterThanOrEqual(3);
  });

  test("Revoke asks first, then revokes by role, reloads, and the row is gone", async () => {
    const { client, calls } = fakeClient();
    renderReaders(client);
    await loaded();

    fireEvent.click(screen.getByRole("button", { name: `Revoke ${METABASE}` }));
    const confirm = within(screen.getByRole("group", { name: `Confirm revoking ${METABASE}` }));
    expect(confirm.getByText(/This cannot be undone/)).toBeTruthy();
    fireEvent.click(confirm.getByRole("button", { name: "Cancel" }));
    expect(calls.revoke).toEqual([]);

    confirmRevoke(METABASE);
    await waitFor(() => expect(calls.revoke).toEqual([METABASE]));
    await loaded(2);
    expect(document.querySelector(`tr[data-role="${METABASE}"]`)).toBeNull();
    expect(screen.getByRole("status", { name: "Status of SQL readers" }).textContent).toBe(
      `Revoked the SQL reader ${METABASE}. Its role is dropped and its sessions are closed.`,
    );
  });

  test("a role that is also another reader's short name is acted on by its short name", async () => {
    const readers: SqlReaderEntry[] = [
      { role: "app_metabase", tenants: null, allowedIps: [], createdAt: "2026-11-01T00:00:00+00:00", roleExists: true, login: true },
      { role: "app_app_metabase", tenants: null, allowedIps: [], createdAt: "2026-11-02T00:00:00+00:00", roleExists: true, login: true },
    ];
    const { client, calls } = fakeClient({}, { readers });
    renderReaders(client);
    await loaded(2);
    editIps("app_metabase", "192.0.2.1");
    await waitFor(() => expect(calls.setAllowedIps).toEqual([["metabase", ["192.0.2.1"]]]));
    confirmRevoke("app_app_metabase");
    await waitFor(() => expect(calls.revoke).toEqual(["app_app_metabase"]));
  });

  test("revoking the reader whose password is on screen drops the panel", async () => {
    const { client, calls } = fakeClient();
    renderReaders(client);
    await loaded();
    fillCreate({ name: "short_lived" });
    await screen.findByRole("region", { name: "New SQL reader" });
    await loaded(4);
    confirmRevoke(`${DATABASE}_short_lived`);
    await waitFor(() => expect(calls.revoke).toEqual([`${DATABASE}_short_lived`]));
    expect(screen.queryByRole("region", { name: "New SQL reader" })).toBeNull();
    expect(document.body.innerHTML).not.toContain(NEW_PASSWORD);
  });

  test("engine errors are shown exactly as returned", async () => {
    // Create: 409, the role exists.
    const taken = existsError(METABASE);
    const create = fakeClient({ create: new SqlReadersRequestError("conflict", 409, taken) });
    renderReaders(create.client);
    await loaded();
    fillCreate({ name: "metabase" });
    const createAlert = await screen.findByRole("alert");
    expect(createAlert.textContent).toContain("The SQL reader metabase was not created.");
    expect(createAlert.querySelector("pre")?.textContent).toBe(taken);
    expect(screen.queryByRole("region", { name: "New SQL reader" })).toBeNull();
    // The form keeps what was typed so it can be fixed.
    expect((within(screen.getByRole("form", { name: "Create a SQL reader" })).getByLabelText("Name") as HTMLInputElement).value).toBe("metabase");
    cleanup();

    // Create: 409 on a database that is not hardened.
    const unhardened = fakeClient({ create: new SqlReadersRequestError("conflict", 409, UNHARDENED_ERROR) });
    renderReaders(unhardened.client);
    await loaded();
    fillCreate({ name: "fresh" });
    expect((await screen.findByRole("alert")).querySelector("pre")?.textContent).toBe(UNHARDENED_ERROR);
    cleanup();

    // Revoke: 404 (someone revoked it first). Allowed IPs: 400.
    const revoke = fakeClient({ revoke: new SqlReadersRequestError("not_found", 404, missingError(METABASE)) });
    renderReaders(revoke.client);
    await loaded();
    confirmRevoke(METABASE);
    const revokeAlert = await screen.findByRole("alert");
    expect(revokeAlert.textContent).toContain(`The SQL reader ${METABASE} was not revoked.`);
    expect(revokeAlert.querySelector("pre")?.textContent).toBe(missingError(METABASE));
    // The list is read again anyway.
    await waitFor(() => expect(revoke.calls.list).toBe(2));
    cleanup();

    const allow = fakeClient({ setAllowedIps: new SqlReadersRequestError("bad_request", 400, "invalid network: nope") });
    renderReaders(allow.client);
    await loaded();
    editIps(METABASE, "nope");
    const allowAlert = await screen.findByRole("alert");
    expect(allowAlert.textContent).toContain(`The allowed IPs of ${METABASE} were not saved.`);
    expect(allowAlert.querySelector("pre")?.textContent).toBe("invalid network: nope");
    // The editor stays open with what was typed.
    expect((within(screen.getByRole("form", { name: `Allowed IPs of ${METABASE}` })).getByLabelText("Allowed IPs") as HTMLTextAreaElement).value).toBe("nope");
  });

  test("empty and list error states", async () => {
    renderReaders(fakeClient({}, { readers: [] }).client);
    expect(await screen.findByText(/No SQL readers yet/)).toBeTruthy();
    expect(document.querySelector("table")).toBeNull();
    cleanup();

    renderReaders(fakeClient({ list: new SqlReadersRequestError("unreachable", 502, "The console cannot reach the engine.") }).client);
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("The SQL readers could not be loaded.");
    expect(alert.textContent).toContain("The console cannot reach the engine.");
    expect(screen.queryByRole("table", { name: "SQL readers" })).toBeNull();
    // The create form is still there.
    expect(screen.getByRole("form", { name: "Create a SQL reader" })).toBeTruthy();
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

describe("SQL readers page through the console server", () => {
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

  test("list, create, allowed IPs, and revoke reach the engine only from the server, and the password stays out of the list and URLs", async () => {
    // The engine leaks a password in its list: the page must still not show it.
    const engine = sqlReadersEngine({ leakInList: true });
    const { app } = testServer(engine);
    const transport = browserFetch(app);
    const signedIn = createSessionClient({ fetch: transport });
    expect((await signedIn.signIn(ADMIN_TOKEN)).ok).toBe(true);
    const { clipboard, written } = fakeClipboard();

    go("/sql-readers");
    render(<ConsoleApp console={createOssConsole({ sqlReaders: { fetch: transport, clipboard } })} session={signedIn} />);
    await loaded();
    expect(document.body.innerHTML).not.toContain(OLD_PASSWORD);

    fillCreate({ name: "looker", tenants: "acme", allowedIps: "203.0.113.9", connections: "3" });
    const panel = await screen.findByRole("region", { name: "New SQL reader" });
    const issued = engine.issued[0] ?? "-";
    expect(issued.startsWith("test-password-not-real-")).toBe(true);
    expect(panel.querySelector("pre.vc-keys-secret")?.textContent).toBe(issued);
    expect(within(panel).getByRole("list", { name: "Skipped tables and fields" }).textContent).toBe("_auth_x: reserved name of the _auth area");
    await loaded(4);
    // The engine now leaks this password in every listed row; the table still shows none.
    expect(table().innerHTML).not.toContain(issued);
    fireEvent.click(within(panel).getByRole("button", { name: "Copy password" }));
    await waitFor(() => expect(written).toEqual([issued]));

    const post = engine.requests.find((request) => request.method === "POST" && request.url.endsWith("/admin/sql-readers"));
    expect(post?.body).toBe(JSON.stringify({ name: "looker", tenants: ["acme"], allowedIps: ["203.0.113.9"], connections: 3 }));

    fireEvent.click(within(panel).getByRole("button", { name: "Dismiss" }));
    expect(document.body.innerHTML).not.toContain(issued);

    editIps(AGENCY, "");
    await waitFor(() => expect(engine.readers.find((item) => item.role === AGENCY)?.allowedIps).toEqual([]));
    const put = engine.requests.find((request) => request.method === "PUT");
    expect(put?.url).toBe(`http://engine.test:8787/admin/sql-readers/${AGENCY}/allowed-ips`);
    expect(put?.body).toBe(JSON.stringify({ allowedIps: [] }));

    confirmRevoke(RESTORED);
    await loaded(3);
    const remove = engine.requests.find((request) => request.method === "DELETE");
    expect(remove?.url).toBe(`http://engine.test:8787/admin/sql-readers/${RESTORED}`);
    expect(engine.readers.some((item) => item.role === RESTORED)).toBe(false);

    // A 404 from the engine is shown as returned.
    engine.readers.splice(engine.readers.findIndex((item) => item.role === METABASE), 1);
    confirmRevoke(METABASE);
    expect((await screen.findByRole("alert")).querySelector("pre")?.textContent).toBe(missingError(METABASE));

    // Every engine call came from the server; no password or token in any URL or on the page.
    for (const request of engine.requests) {
      expect(request.url.startsWith("http://engine.test:8787/admin/")).toBe(true);
      expect(request.url).not.toContain("test-password-not-real");
    }
    expect(document.body.innerHTML).not.toContain(ADMIN_TOKEN);
    expect(document.body.innerHTML).not.toContain("test-password-not-real");
    for (const password of engine.issued) expectPasswordNowhereButThePanel(password);
  });

  test("on the database `vitral`, the reader `browser` (role `vitral_browser`) can have its IPs edited and be revoked", async () => {
    // Sent as `vitral_browser`, the engine would read the data browser's reserved short name and answer 400.
    const engine = sqlReadersEngine({ database: "vitral" });
    engine.readers.push({ role: "vitral_browser", tenants: null, allowedIps: [], createdAt: "2026-11-20T00:00:00+00:00", roleExists: true, login: true });
    const { app } = testServer(engine);
    const transport = browserFetch(app);
    const signedIn = createSessionClient({ fetch: transport });
    expect((await signedIn.signIn(ADMIN_TOKEN)).ok).toBe(true);

    go("/sql-readers");
    render(<ConsoleApp console={createOssConsole({ sqlReaders: { fetch: transport, clipboard: fakeClipboard().clipboard } })} session={signedIn} />);
    await loaded(4);

    editIps("vitral_browser", "192.0.2.1");
    await waitFor(() => expect(engine.readers.find((item) => item.role === "vitral_browser")?.allowedIps).toEqual(["192.0.2.1/32"]));
    const put = engine.requests.find((request) => request.method === "PUT");
    expect(put?.url).toBe("http://engine.test:8787/admin/sql-readers/browser/allowed-ips");
    expect(screen.getByRole("status", { name: "Status of SQL readers" }).textContent).toBe("Saved the allowed IPs of vitral_browser.");

    confirmRevoke("vitral_browser");
    await loaded(3);
    const remove = engine.requests.find((request) => request.method === "DELETE");
    expect(remove?.url).toBe("http://engine.test:8787/admin/sql-readers/browser");
    expect(engine.readers.some((item) => item.role === "vitral_browser")).toBe(false);
    expect(screen.queryByRole("alert")).toBeNull();
  });
});

describe("SQL readers page with fixed tenants", () => {
  test("default: the tenants field is shown and what is typed there is sent", async () => {
    const { client, calls } = fakeClient();
    renderReaders(client);
    await loaded();
    expect(within(screen.getByRole("form", { name: "Create a SQL reader" })).getByLabelText("Tenants (optional)")).toBeTruthy();
    fillCreate({ name: "typed", tenants: "acme\nbeta" });
    await waitFor(() => expect(calls.create).toEqual([{ name: "typed", tenants: ["acme", "beta"], allowedIps: [], connections: 5 }]));
  });

  test("fixedTenants hides the tenants field and always sends those tenants", async () => {
    const { client, calls } = fakeClient();
    go("/sql-readers");
    render(
      <ConsoleApp
        console={createConsole({ modules: [sqlReadersModule({ client, clipboard: fakeClipboard().clipboard, fixedTenants: ["acme", "acme-eu"] })] })}
        session={session}
      />,
    );
    await loaded();
    const form = screen.getByRole("form", { name: "Create a SQL reader" });
    expect(within(form).queryByLabelText("Tenants (optional)")).toBeNull();
    expect(form.querySelector("textarea[name=tenants]")).toBeNull();
    expect(form.textContent).toContain("Readers created here see only these tenants: acme, acme-eu.");

    fillCreate({ name: "reports", allowedIps: "203.0.113.0/24" });
    await waitFor(() => expect(calls.create).toEqual([{ name: "reports", tenants: ["acme", "acme-eu"], allowedIps: ["203.0.113.0/24"], connections: 5 }]));
    expect(await screen.findByRole("region", { name: "New SQL reader" })).toBeTruthy();
  });
});

describe("SQL readers page, read-only", () => {
  const NOTE = "SQL readers are managed elsewhere. This page lists them but cannot create, change, or revoke them.";

  function renderReadOnly(client: SqlReadersClient) {
    go("/sql-readers");
    return render(<ConsoleApp console={createConsole({ modules: [sqlReadersModule({ client, clipboard: fakeClipboard().clipboard, readOnly: true })] })} session={session} />);
  }

  test("default: the create form, the actions column, and no read-only note", async () => {
    const { client } = fakeClient();
    renderReaders(client);
    await loaded();
    expect(screen.getByRole("form", { name: "Create a SQL reader" })).toBeTruthy();
    expect(within(table()).getByRole("columnheader", { name: "Actions" })).toBeTruthy();
    expect(screen.queryByText(NOTE)).toBeNull();
    expect(document.querySelector(".vc-page-read-only")).toBeNull();
  });

  test("lists readers with a note, and no create, allowed-IPs, or revoke controls", async () => {
    const { client, calls } = fakeClient();
    renderReadOnly(client);
    await loaded();
    expect(screen.getByRole("note").textContent).toBe(NOTE);
    expect(screen.queryByRole("form", { name: "Create a SQL reader" })).toBeNull();
    expect(screen.queryByRole("heading", { name: "Create a reader" })).toBeNull();
    expect(within(table()).getAllByRole("columnheader").map((header) => header.textContent)).toEqual(["Role", "Tenants", "Allowed IPs", "Created (UTC)", "Status"]);
    for (const role of [METABASE, AGENCY]) {
      expect(row(role).querySelectorAll("td")).toHaveLength(5);
      expect(within(row(role)).queryByRole("button")).toBeNull();
    }
    // The only button left on the page is Refresh.
    const main = document.querySelector<HTMLElement>(".vc-page-sql-readers");
    expect(within(main!).getAllByRole("button").map((button) => button.textContent)).toEqual(["Refresh"]);

    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    await waitFor(() => expect(calls.list).toBe(2));
    await loaded();
    expect(calls.create).toEqual([]);
    expect(calls.setAllowedIps).toEqual([]);
    expect(calls.revoke).toEqual([]);
  });

  test("an empty list does not point to a create form", async () => {
    const { client } = fakeClient({}, { readers: [] });
    renderReadOnly(client);
    expect((await screen.findByText("No SQL readers yet.")).textContent).toBe("No SQL readers yet.");
    expect(screen.queryByText(/Create one above/)).toBeNull();
  });

  test("the note comes from the catalog", async () => {
    const { client } = fakeClient();
    go("/sql-readers");
    render(
      <ConsoleApp
        console={createConsole({ modules: [sqlReadersModule({ client, readOnly: true, messages: { readOnly: "Readers are managed by the host." } })] })}
        session={session}
      />,
    );
    await loaded();
    expect(screen.getByRole("note").textContent).toBe("Readers are managed by the host.");
  });
});
