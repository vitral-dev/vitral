import { readFileSync } from "node:fs";
import { join } from "node:path";
import { afterEach, expect, test } from "bun:test";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { useState } from "react";
import { COPY_ROW_CAP, checkRowsRequest, parseRowsResponse, parseTablesResponse, partialEmail, SECRET_MASK, t, type Cell, type Messages, type RowsRequest, type TablesResponse } from "../src/core";
import { DataBrowser, htmlDataBrowserUI, JsonViewer, TableRail, DataBrowserRequestError, type DataBrowserAdapter } from "../src/react";
import { findMeasuredGrid } from "./grid";

const en = JSON.parse(readFileSync(join(import.meta.dir, "../messages/en.json"), "utf8")) as Messages;
const tablesPath = join(import.meta.dir, "../contract/fixtures/tables-response.json");
const rowsPath = join(import.meta.dir, "../contract/fixtures/rows-response.json");

afterEach(() => {
  cleanup();
});

function loadTables(): TablesResponse {
  const parsed = parseTablesResponse(JSON.parse(readFileSync(tablesPath, "utf8")));
  if (!parsed) throw new Error("tables fixture");
  return parsed;
}

function loadRows() {
  const parsed = parseRowsResponse(JSON.parse(readFileSync(rowsPath, "utf8")));
  if (!parsed) throw new Error("rows fixture");
  return parsed;
}

function rowValue(id = "s01ARZ3NDEKTSV4RRFFQ69G5FAV") {
  return { id, tenantId: "acme", values: { title: "INSPECTOR-FULL-TITLE", blob: "FULL-BLOB-VALUE" }, bytes: 32 };
}

function browserAdapter(overrides: Partial<DataBrowserAdapter> = {}): DataBrowserAdapter {
  const tables = loadTables();
  const rows = loadRows();
  return {
    tables: async () => tables,
    rows: async () => rows,
    row: async (_table, id) => rowValue(id),
    count: async () => ({ value: 2, exact: true, capped: false }),
    ...overrides,
  };
}

function Harness({
  adapter,
  initial,
  history,
  context,
}: {
  adapter: DataBrowserAdapter;
  initial: string;
  history: string[];
  context?: { userCanWrite: boolean; editingEnabled: boolean };
}) {
  const [url, setUrl] = useState(initial);
  return (
    <>
      <output data-testid="url">{url}</output>
      <DataBrowser
        adapter={adapter}
        ui={htmlDataBrowserUI}
        messages={en}
        locale="en"
        url={url}
        capabilitiesContext={context}
        onUrlChange={(params, mode) => {
          history.push(mode);
          setUrl(params.toString());
        }}
      />
    </>
  );
}

function mount(adapter: DataBrowserAdapter, initial = "table=deals", context?: { userCanWrite: boolean; editingEnabled: boolean }) {
  const history: string[] = [];
  const view = render(<Harness adapter={adapter} initial={initial} history={history} context={context} />);
  return { history, ...view };
}

function urlText() {
  return screen.getByTestId("url").textContent ?? "";
}

const RAW_PASSWORD = "raw-password-hunter2";
const RAW_API_KEY = "raw-apikey-sk_live_999";
const RAW_EMAIL = "leak-user@secret-host.example";
const EMAIL_PREVIEW = partialEmail(RAW_EMAIL) ?? "";

function installClipboard(): string[] {
  const writes: string[] = [];
  Object.defineProperty(navigator, "clipboard", {
    configurable: true,
    value: {
      writeText: async (text: string) => {
        writes.push(text);
      },
    },
  });
  return writes;
}

function pressKey(target: Element, init: KeyboardEventInit = {}): KeyboardEvent {
  const event = new KeyboardEvent("keydown", { key: "c", bubbles: true, cancelable: true, ...init });
  act(() => {
    target.dispatchEvent(event);
  });
  return event;
}

function expectNoRaw(extra = "") {
  const blob = `${document.body.innerHTML}\n${extra}`;
  expect(blob.includes(RAW_PASSWORD)).toBe(false);
  expect(blob.includes(RAW_API_KEY)).toBe(false);
  expect(blob.includes(RAW_EMAIL)).toBe(false);
}

function secretCatalog(): TablesResponse {
  const tables = loadTables();
  const deals = tables.tables[0];
  const template = deals?.columns.find((column) => column.name === "title");
  if (!deals || !template) throw new Error("deals fixture");
  for (const name of ["password", "apiKey", "email"]) deals.columns.push({ ...template, name });
  return tables;
}

function secretPage(id = "row-secret"): { columns: string[]; rows: { id: string; cells: Cell[] }[]; nextCursor: null; elapsedMs: number } {
  return {
    columns: ["title", "password", "apiKey", "email"],
    rows: [{ id, cells: ["visible-title", RAW_PASSWORD, RAW_API_KEY, RAW_EMAIL] }],
    nextCursor: null,
    elapsedMs: 1,
  };
}

async function exportCsv() {
  const summary = document.querySelector("summary[aria-label='Query actions']");
  if (!summary) throw new Error("query menu");
  fireEvent.click(summary);
  fireEvent.click(screen.getByRole("menuitem", { name: "Export CSV" }));
}

function railGroup(name: string): HTMLElement {
  const heading = screen.getByRole("heading", { name });
  const section = heading.closest("section");
  if (!section) throw new Error(name);
  return section;
}

test("groups the rail into schema, undeclared, and system", async () => {
  const tables = loadTables();
  const template = tables.tables.find((table) => table.name === "legacy_logs");
  if (!template) throw new Error("legacy_logs fixture");
  const hidden = structuredClone(template);
  hidden.name = "_auth";
  hidden.access = "hidden";
  const documents = structuredClone(template);
  documents.name = "_documents";
  documents.access = "read_only";
  tables.tables.push(hidden, documents);
  mount(browserAdapter({ tables: async () => tables }));
  expect(await screen.findByRole("heading", { name: "With schema" })).toBeTruthy();
  const schema = railGroup("With schema");
  const undeclared = railGroup("Without schema");
  const system = railGroup("System");
  expect(within(schema).getByRole("button", { name: /deals/ }).textContent).toContain("340");
  expect(within(schema).queryByRole("button", { name: /members/ })).toBeNull();
  expect(within(undeclared).getByRole("button", { name: /legacy_logs/ })).toBeTruthy();
  expect(within(undeclared).queryByRole("button", { name: /members/ })).toBeNull();
  const members = within(system).getByRole("button", { name: /^members/ });
  expect(members.textContent).toContain("Protected");
  expect(within(system).getByRole("button", { name: /All documents/ }).textContent).toContain("Protected");
  expect(screen.queryByRole("button", { name: /_auth/ })).toBeNull();
  expect(screen.getByRole("searchbox", { name: "Search tables" })).toBeTruthy();
});

test("the rail omits a hidden table even when a group lists it", () => {
  const tables = loadTables();
  const deals = tables.tables.find((table) => table.name === "deals");
  const logs = tables.tables.find((table) => table.name === "legacy_logs");
  const members = tables.tables.find((table) => table.name === "members");
  if (!deals || !logs || !members) throw new Error("tables fixture");
  const hidden = structuredClone(logs);
  hidden.name = "_auth";
  hidden.access = "hidden";
  render(
    <TableRail
      ui={htmlDataBrowserUI}
      tx={(key, vars) => t(en, key, vars)}
      locale="en"
      groups={{ schema: [deals, hidden], undeclared: [logs], system: [members] }}
      query=""
      onQuery={() => undefined}
      searchId="rail-search"
      onSelect={() => undefined}
    />,
  );
  expect(screen.getByRole("button", { name: /deals/ })).toBeTruthy();
  expect(screen.getByRole("button", { name: /^members/ }).textContent).toContain("Protected");
  expect(screen.queryByRole("button", { name: /_auth/ })).toBeNull();
});

test("loads the first page and the next keyset page", async () => {
  const calls: Array<string | undefined> = [];
  const first = loadRows();
  first.nextCursor = "cursor-2";
  const adapter = browserAdapter({
    rows: async (_table, request) => {
      calls.push(request.cursor);
      if (request.cursor) {
        return {
          columns: ["title"],
          rows: [{ id: "s01PAGE2ROW", cells: ["page-two"] }],
          nextCursor: null,
          elapsedMs: 1,
        };
      }
      return first;
    },
  });
  mount(adapter);
  expect(await screen.findByRole("grid", { name: "deals rows" })).toBeTruthy();
  await waitFor(() => expect(calls.some((cursor) => cursor === "cursor-2")).toBe(true));
  expect(await screen.findByText("page-two")).toBeTruthy();
  expect(screen.getByText("Loaded 1 more rows")).toBeTruthy();
  expect(calls[0]).toBeUndefined();
  expect(calls).toContain("cursor-2");
});

test("builds a valid filter and writes it to the URL", async () => {
  const calls: RowsRequest[] = [];
  const adapter = browserAdapter({
    rows: async (_table, request) => {
      calls.push(request);
      return loadRows();
    },
  });
  const { history } = mount(adapter);
  await screen.findByText("hello");
  fireEvent.click(screen.getByRole("button", { name: "Add filter" }));
  fireEvent.change(screen.getByRole("combobox", { name: "Column" }), { target: { value: "title" } });
  fireEvent.change(screen.getByRole("combobox", { name: "Operator" }), { target: { value: "eq" } });
  fireEvent.change(screen.getByRole("textbox", { name: "Value" }), { target: { value: "zzz" } });
  fireEvent.click(screen.getByRole("button", { name: "Apply filter" }));
  await waitFor(() => expect(urlText()).toContain("f=title.eq.zzz"));
  expect(urlText().includes("mode=")).toBe(false);
  expect(history.at(-1)).toBe("replace");
  const sent = calls.at(-1);
  expect(sent).toBeTruthy();
  const checked = checkRowsRequest(sent!, loadTables().tables[0]!.columns);
  expect(checked.ok).toBe(true);
  if (checked.ok) expect(checked.request.filters).toEqual([{ column: "title", op: "eq", value: "zzz" }]);
  expect(document.querySelector("[data-cost]")?.getAttribute("data-cost")).toBe("indexed");
  expect(document.querySelector("[data-cost]")?.textContent).toBe("Indexed");
});

test("a contains filter shows the scan cost", async () => {
  mount(browserAdapter());
  await screen.findByText("hello");
  fireEvent.click(screen.getByRole("button", { name: "Add filter" }));
  fireEvent.change(screen.getByRole("combobox", { name: "Column" }), { target: { value: "title" } });
  fireEvent.change(screen.getByRole("combobox", { name: "Operator" }), { target: { value: "contains" } });
  fireEvent.change(screen.getByRole("textbox", { name: "Value" }), { target: { value: "hel" } });
  fireEvent.click(screen.getByRole("button", { name: "Apply filter" }));
  await waitFor(() => expect(document.querySelector("[data-cost]")?.getAttribute("data-cost")).toBe("scan"));
  expect(screen.getByText("Reads the whole table · 5 s max")).toBeTruthy();
  expect(screen.getByText("A contains filter reads the whole table.")).toBeTruthy();
});

test("sorts from a column header and returns to id", async () => {
  const { history } = mount(browserAdapter());
  await screen.findByRole("columnheader", { name: "amount" });
  expect(document.querySelector("[data-cost]")?.textContent).toBe("Indexed");
  fireEvent.click(screen.getByRole("columnheader", { name: "amount" }));
  await waitFor(() => expect(urlText()).toContain("sort=amount.asc"));
  expect(document.querySelector("[data-cost]")?.getAttribute("data-cost")).toBe("scan");
  expect(history.at(-1)).toBe("replace");
  // A sort reloads the page, so the grid remounts and measures its viewport
  // before the later columns are painted. Wait for the header to return.
  fireEvent.click(await screen.findByRole("columnheader", { name: "amount" }));
  await waitFor(() => expect(urlText()).toContain("sort=amount.desc"));
  fireEvent.click(await screen.findByRole("columnheader", { name: "amount" }));
  await waitFor(() => expect(urlText().includes("sort=")).toBe(false));
});

test("opens the inspector from a row and loads the full document", async () => {
  const seen: string[] = [];
  mount(
    browserAdapter({
      row: async (_table, id) => {
        seen.push(id);
        return rowValue(id);
      },
    }),
  );
  fireEvent.click(await screen.findByText("hello"));
  expect(await screen.findByText("INSPECTOR-FULL-TITLE")).toBeTruthy();
  expect(screen.getByRole("complementary", { name: "Inspector" })).toBeTruthy();
  expect(screen.queryByRole("dialog", { name: "Inspector" })).toBeNull();
  expect(seen[0]).toBe("s01ARZ3NDEKTSV4RRFFQ69G5FAV");
  expect(urlText()).toContain("row=");
  fireEvent.keyDown(document, { key: "Escape" });
  await waitFor(() => expect(urlText().includes("row=")).toBe(false));
  expect(screen.queryByText("INSPECTOR-FULL-TITLE")).toBeNull();
});

test("loads a truncated value from the row endpoint", async () => {
  const seen: string[] = [];
  mount(
    browserAdapter({
      row: async (_table, id) => {
        seen.push(id);
        return rowValue(id);
      },
    }),
  );
  const button = await screen.findAllByRole("button", { name: "Load full value" });
  fireEvent.click(button[0]!);
  expect((await screen.findAllByText("FULL-BLOB-VALUE")).length).toBeGreaterThan(0);
  expect(seen[0]).toBe("s01ARZ3NDEKTSV4RRFFQ69G5FAV");
});

test("shows a mask and reveal calls the adapter", async () => {
  const revealed: string[] = [];
  const adapter = browserAdapter({
    rows: async () => ({
      columns: ["email", "apiKey"],
      rows: [
        {
          id: "row-mask",
          cells: [
            { t: "masked", kind: "email", preview: "j•••@d•••.com" },
            { t: "masked", kind: "secret" },
          ],
        },
      ],
      nextCursor: null,
      elapsedMs: 1,
    }),
    reveal: async (request) => {
      revealed.push(request.column);
      return "revealed-secret";
    },
  });
  mount(adapter);
  await findMeasuredGrid("deals rows");
  expect(screen.getByText("j•••@d•••.com")).toBeTruthy();
  expect(screen.getByText(SECRET_MASK)).toBeTruthy();
  expect(screen.getByText("Hidden value")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Reveal apiKey" }));
  expect(await screen.findByText("revealed-secret")).toBeTruthy();
  expect(revealed).toEqual(["apiKey"]);
});

test("shows loading, empty, no matches, timeout, and one busy retry", async () => {
  let resolveRows: (value: ReturnType<typeof loadRows>) => void = () => {};
  const pending = new Promise<ReturnType<typeof loadRows>>((resolve) => {
    resolveRows = resolve;
  });
  const loading = mount(browserAdapter({ rows: () => pending }));
  const status = await screen.findByRole("status", { name: "Loading rows" });
  expect(status.getAttribute("aria-busy")).toBe("true");
  expect(status.querySelectorAll("[data-slot=skeleton]")).toHaveLength(8);
  resolveRows(loadRows());
  expect(await screen.findByText("hello")).toBeTruthy();
  loading.unmount();

  mount(browserAdapter({ rows: async () => ({ columns: ["title"], rows: [], nextCursor: null, elapsedMs: 1 }) }));
  expect(await screen.findByText("This table has no rows yet.")).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Clear filters" })).toBeNull();
  expect(screen.queryByRole("button", { name: "New document" })).toBeNull();
  cleanup();

  const { history } = mount(browserAdapter({ rows: async () => ({ columns: ["title"], rows: [], nextCursor: null, elapsedMs: 1 }) }), "table=deals&f=title.eq.missing");
  expect(await screen.findByText("No rows match these filters.")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Clear filters" }));
  await waitFor(() => expect(urlText().includes("f=")).toBe(false));
  expect(history.at(-1)).toBe("replace");
  cleanup();

  mount(
    browserAdapter({
      rows: async () => {
        throw new DataBrowserRequestError("query_timeout");
      },
    }),
    "table=deals&sort=amount.desc",
  );
  expect(await screen.findByText(/took too long/)).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Sort by ID" }));
  await waitFor(() => expect(urlText().includes("sort=")).toBe(false));
  expect(screen.getByRole("button", { name: "Narrow by tenant" })).toBeTruthy();
  cleanup();

  let busyCalls = 0;
  mount(
    browserAdapter({
      rows: async () => {
        busyCalls += 1;
        if (busyCalls === 1) throw new DataBrowserRequestError("busy", { retryAfter: 0 });
        return loadRows();
      },
    }),
  );
  expect(await screen.findByText("hello")).toBeTruthy();
  expect(busyCalls).toBe(2);
});

test("an empty catalog shows defineTable and no create action", async () => {
  mount(
    browserAdapter({
      tables: async () => ({ tables: [], skipped: [], serverTime: "2026-11-12T00:00:00Z" }),
    }),
    "",
  );
  expect(await screen.findByText("Define a table with defineTable to see it here.")).toBeTruthy();
  expect(screen.getByText(/defineTable\("tasks"/)).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Create table" })).toBeNull();
  expect(screen.queryByRole("button", { name: "New document" })).toBeNull();
});

test("keyboard shortcuts move through the read UI", async () => {
  let rowCalls = 0;
  const { history } = mount(
    browserAdapter({
      rows: async () => {
        rowCalls += 1;
        return loadRows();
      },
    }),
  );
  await screen.findByText("hello");
  fireEvent.keyDown(document, { key: "?" });
  expect(screen.getByRole("dialog", { name: "Keyboard shortcuts" })).toBeTruthy();
  fireEvent.keyDown(document, { key: "Escape" });
  expect(screen.queryByRole("dialog", { name: "Keyboard shortcuts" })).toBeNull();
  fireEvent.keyDown(document, { key: "k", ctrlKey: true });
  const palette = screen.getByRole("dialog", { name: "Jump to a table or column" });
  expect(within(palette).getByRole("option", { name: /deals · title/ })).toBeTruthy();
  fireEvent.click(within(palette).getByRole("option", { name: /legacy_logs/ }));
  await waitFor(() => expect(urlText()).toContain("table=legacy_logs"));
  expect(history).toContain("push");
  fireEvent.keyDown(document, { key: "Escape" });
  fireEvent.keyDown(document, { key: "[" });
  await waitFor(() => expect(urlText()).toContain("table=deals"));
  fireEvent.keyDown(document, { key: "/" });
  expect(document.activeElement).toBe(screen.getByRole("searchbox", { name: "Search tables" }));
  (document.activeElement as HTMLElement | null)?.blur();
  const before = rowCalls;
  fireEvent.keyDown(document, { key: "r" });
  await waitFor(() => expect(rowCalls).toBeGreaterThan(before));
  await screen.findByText("hello");
  fireEvent.keyDown(document, { key: "Enter" });
  expect(await screen.findByText("INSPECTOR-FULL-TITLE")).toBeTruthy();
  fireEvent.keyDown(document, { key: "i" });
  await waitFor(() => expect(screen.queryByText("INSPECTOR-FULL-TITLE")).toBeNull());
  expect(urlText().includes("mode=")).toBe(false);
});

test("view-only hides write controls even when the catalog says writes", async () => {
  const tables = loadTables();
  tables.capabilities = { writes: true };
  mount(browserAdapter({ tables: async () => tables }), "table=deals", { userCanWrite: true, editingEnabled: true });
  await screen.findByText("hello");
  expect(screen.queryByRole("button", { name: "New document" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Apply" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Delete" })).toBeNull();
  expect(screen.getByText("Read-only")).toBeTruthy();
  expect(screen.getByText("This deployment needs an update before you can edit. You can still view data.")).toBeTruthy();
  expect(document.querySelector("[data-slot=mode-switch]")).toBeTruthy();
  const tray = document.querySelector("[data-slot=tray]");
  expect(tray).toBeTruthy();
  expect(tray?.getAttribute("data-empty")).toBe("true");
  expect(tray?.textContent?.includes("Apply")).toBe(false);
  expect(urlText().includes("mode=")).toBe(false);
});

test("schema is read-only and activity is a placeholder", async () => {
  mount(browserAdapter());
  await screen.findByRole("grid", { name: "deals rows" });
  const grid = screen.getByRole("grid", { name: "deals rows" });
  expect(grid.getAttribute("aria-rowcount")).toBe("2");
  fireEvent.click(screen.getByRole("tab", { name: "Schema" }));
  expect(await screen.findByText("ownerId")).toBeTruthy();
  expect(screen.getByText("by_owner")).toBeTruthy();
  expect(screen.getByText("Strict")).toBeTruthy();
  expect(screen.getByRole("button", { name: "Copy defineTable" })).toBeTruthy();
  expect(screen.queryByRole("grid", { name: "Rows" })).toBeNull();
  fireEvent.click(screen.getByRole("tab", { name: "Activity" }));
  expect(screen.getByText("Activity arrives with the write audit. There is nothing to show yet.")).toBeTruthy();
  expect(screen.queryByRole("grid", { name: "Rows" })).toBeNull();
});

test("pages a long JSON array and copies a path", async () => {
  const copied: string[] = [];
  const value = Array.from({ length: 201 }, (_, index) => index);
  render(<JsonViewer value={value} label="JSON" ui={htmlDataBrowserUI} tx={(key, vars) => t(en, key, vars)} onCopy={(text) => copied.push(text)} />);
  expect(screen.queryByText("200")).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Show 1 more" }));
  expect(screen.getByText("200")).toBeTruthy();
  fireEvent.click(screen.getAllByRole("button", { name: "Copy path" })[0]!);
  expect(copied[0]).toBe("$");
});

test("copy keeps the mask", async () => {
  const writes: string[] = [];
  Object.defineProperty(navigator, "clipboard", {
    configurable: true,
    value: { writeText: async (text: string) => { writes.push(text); } },
  });
  mount(
    browserAdapter({
      rows: async () => ({
        columns: ["apiKey"],
        rows: [{ id: "row-mask", cells: [{ t: "masked", kind: "secret" }] }],
        nextCursor: null,
        elapsedMs: 1,
      }),
    }),
  );
  expect(await screen.findByText(SECRET_MASK)).toBeTruthy();
  const mask = screen.getByText(SECRET_MASK);
  fireEvent.click(mask);
  const copied = pressKey(mask, { ctrlKey: true });
  expect(copied.defaultPrevented).toBe(true);
  await waitFor(() => expect(writes.some((text) => text.includes(SECRET_MASK))).toBe(true));
  expect(writes.some((text) => text.includes("raw-secret"))).toBe(false);
  const outside = pressKey(screen.getByRole("heading", { name: "Data browser" }), { ctrlKey: true });
  expect(outside.defaultPrevented).toBe(false);
});

test("ctrl or meta C outside the grid leaves the browser copy alone", async () => {
  const writes = installClipboard();
  mount(browserAdapter());
  await screen.findByText("hello");
  const heading = screen.getByRole("heading", { name: "Data browser" });
  for (const init of [{ ctrlKey: true }, { metaKey: true }, { ctrlKey: true, shiftKey: true, key: "C" }] as const) {
    const event = pressKey(heading, init);
    expect(event.defaultPrevented).toBe(false);
  }
  expect(writes).toEqual([]);

  const header = screen.getByRole("columnheader", { name: "title" });
  const idle = pressKey(header, { ctrlKey: true });
  expect(idle.defaultPrevented).toBe(false);
  expect(writes).toEqual([]);

  const box = screen.getAllByRole("checkbox").at(-1);
  if (!box) throw new Error("row checkbox");
  fireEvent.click(box);
  const selectCopy = pressKey(box, { ctrlKey: true });
  expect(selectCopy.defaultPrevented).toBe(false);
  expect(writes).toEqual([]);

  fireEvent.click(screen.getByRole("tab", { name: "Schema" }));
  const snippet = await screen.findByText((_content, element) => element?.tagName === "PRE" && (element.textContent ?? "").includes("defineTable"));
  const schemaCopy = pressKey(snippet, { ctrlKey: true });
  expect(schemaCopy.defaultPrevented).toBe(false);
  expect(writes).toEqual([]);

  fireEvent.click(screen.getByRole("tab", { name: "Data" }));
  const title = await screen.findByText("hello");
  fireEvent.click(title);
  const cellCopy = pressKey(title, { metaKey: true });
  expect(cellCopy.defaultPrevented).toBe(true);
  await waitFor(() => expect(writes).toContain("hello"));
});

async function assertRawSecretsStayHidden(row: DataBrowserAdapter["row"]) {
  const writes = installClipboard();
  mount(
    browserAdapter({
      tables: async () => secretCatalog(),
      rows: async () => secretPage(),
      row,
    }),
  );
  expect(EMAIL_PREVIEW).toBe("l•••@s•••.example");
  // Every secret column must be in the DOM before expectNoRaw means anything.
  const grid = await findMeasuredGrid("deals rows");
  expect(within(grid).getByText("visible-title")).toBeTruthy();
  expect(within(grid).getByText(EMAIL_PREVIEW)).toBeTruthy();
  expect(within(grid).getAllByText(SECRET_MASK).length).toBeGreaterThanOrEqual(2);
  expectNoRaw();

  fireEvent.click(screen.getByText("visible-title"));
  const inspector = await screen.findByRole("complementary", { name: "Inspector" });
  expect(within(inspector).getByText(EMAIL_PREVIEW)).toBeTruthy();
  expect(within(inspector).getAllByText(SECRET_MASK).length).toBeGreaterThanOrEqual(2);
  expect(within(inspector).getByRole("button", { name: "Reveal password" })).toBeTruthy();
  expect(within(inspector).getByRole("button", { name: "Reveal apiKey" })).toBeTruthy();
  expect(within(inspector).getByRole("button", { name: "Reveal email" })).toBeTruthy();
  const fields = within(inspector).getByRole("tab", { name: "Fields" });
  const json = within(inspector).getByRole("tab", { name: "JSON" });
  expect(fields.getAttribute("aria-selected")).toBe("true");
  expect(json.getAttribute("aria-selected")).toBe("false");
  expectNoRaw();

  fireEvent.click(json);
  await waitFor(() => expect(json.getAttribute("aria-selected")).toBe("true"));
  expect(fields.getAttribute("aria-selected")).toBe("false");
  expectNoRaw();

  // The grid cell, not the inspector copy: ⌘C copies the active grid cell.
  const email = within(await findMeasuredGrid("deals rows")).getByText(EMAIL_PREVIEW);
  fireEvent.click(email);
  const cellCopy = pressKey(email, { ctrlKey: true });
  expect(cellCopy.defaultPrevented).toBe(true);
  await waitFor(() => expect(writes.at(-1)).toBe(EMAIL_PREVIEW));
  const rowCopy = pressKey(email, { ctrlKey: true, shiftKey: true, key: "C" });
  expect(rowCopy.defaultPrevented).toBe(true);
  await waitFor(() => expect((writes.at(-1) ?? "").includes(SECRET_MASK)).toBe(true));
  await exportCsv();
  await waitFor(() => expect((writes.at(-1) ?? "").includes(EMAIL_PREVIEW)).toBe(true));
  expectNoRaw(writes.join("\n"));
}

test("raw secret page cells stay masked while row() never resolves", async () => {
  await assertRawSecretsStayHidden(() => new Promise(() => {}));
  expect(await screen.findByText("Loading row")).toBeTruthy();
  expectNoRaw();
});

test("raw secret page cells stay masked when row() rejects", async () => {
  await assertRawSecretsStayHidden(async () => {
    throw new DataBrowserRequestError("row_too_large");
  });
  expect(await screen.findByText("This row is larger than 4 MiB.")).toBeTruthy();
  expectNoRaw();
});

test("a revealed value is shown, forgotten on navigation, and left out of every copy", async () => {
  const writes = installClipboard();
  const revealed = "revealed-secret-value";
  let revealCalls = 0;
  const pending: Array<(cell: Cell) => void> = [];
  mount(
    browserAdapter({
      tables: async () => secretCatalog(),
      rows: async () => ({
        columns: ["title", "apiKey"],
        rows: [
          { id: "row-a", cells: ["alpha", RAW_API_KEY] },
          { id: "row-b", cells: ["beta", "other-raw-apikey-zzzz"] },
        ],
        nextCursor: null,
        elapsedMs: 1,
      }),
      row: async (_table, id) => ({
        id,
        tenantId: "acme",
        bytes: 8,
        values: { title: id === "row-a" ? "alpha" : "beta", apiKey: id === "row-a" ? RAW_API_KEY : "other-raw-apikey-zzzz" },
      }),
      reveal: () => {
        revealCalls += 1;
        return new Promise((resolve) => pending.push(resolve));
      },
    }),
  );
  const grid = await findMeasuredGrid("deals rows");
  expectNoRaw();
  fireEvent.click(within(grid).getAllByRole("button", { name: "Reveal apiKey" })[0]!);
  pending[0]?.(revealed);
  expect(await within(grid).findByText(revealed)).toBeTruthy();
  expectNoRaw();

  const shown = within(grid).getByText(revealed);
  const cellCopy = pressKey(shown, { ctrlKey: true });
  expect(cellCopy.defaultPrevented).toBe(true);
  await waitFor(() => expect(writes.at(-1)).toBe(SECRET_MASK));
  expect(writes.join("\n").includes(revealed)).toBe(false);

  fireEvent.click(await screen.findByRole("button", { name: "Copy as JSON" }));
  await waitFor(() => expect((writes.at(-1) ?? "").includes(SECRET_MASK)).toBe(true));
  expect(writes.at(-1)?.includes(revealed)).toBe(false);
  expect(writes.at(-1)?.includes(RAW_API_KEY)).toBe(false);

  await exportCsv();
  await waitFor(() => expect((writes.at(-1) ?? "").includes("alpha")).toBe(true));
  expect(writes.at(-1)?.includes(revealed)).toBe(false);
  expect(writes.at(-1)?.includes(RAW_API_KEY)).toBe(false);
  expect(writes.at(-1)?.includes("other-raw-apikey-zzzz")).toBe(false);

  fireEvent.click(screen.getByText("beta"));
  await waitFor(() => expect(screen.queryByText(revealed)).toBeNull());

  fireEvent.click(within(screen.getByRole("grid", { name: "deals rows" })).getAllByRole("button", { name: "Reveal apiKey" })[0]!);
  fireEvent.click(screen.getByRole("button", { name: "Add filter" }));
  fireEvent.change(screen.getByRole("combobox", { name: "Column" }), { target: { value: "title" } });
  fireEvent.change(screen.getByRole("combobox", { name: "Operator" }), { target: { value: "eq" } });
  fireEvent.change(screen.getByRole("textbox", { name: "Value" }), { target: { value: "zzz" } });
  fireEvent.click(screen.getByRole("button", { name: "Apply filter" }));
  await waitFor(() => expect(urlText()).toContain("f=title.eq.zzz"));
  pending.at(-1)?.("revealed-late-value");
  await act(async () => {
    await Promise.resolve();
  });
  expect(screen.queryByText(revealed)).toBeNull();
  expect(screen.queryByText("revealed-late-value")).toBeNull();
  expect(revealCalls).toBe(2);
});

test("a revealed value is forgotten when the table changes", async () => {
  let resolveReveal: (cell: Cell) => void = () => {};
  mount(
    browserAdapter({
      rows: async () => ({
        columns: ["apiKey"],
        rows: [{ id: "row-mask", cells: [RAW_API_KEY] }],
        nextCursor: null,
        elapsedMs: 1,
      }),
      reveal: () => new Promise((resolve) => {
        resolveReveal = resolve;
      }),
    }),
  );
  fireEvent.click(await screen.findByRole("button", { name: "Reveal apiKey" }));
  resolveReveal("revealed-secret-value");
  expect(await screen.findByText("revealed-secret-value")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: /legacy_logs/ }));
  await waitFor(() => expect(urlText()).toContain("table=legacy_logs"));
  expect(screen.queryByText("revealed-secret-value")).toBeNull();
  fireEvent.click(await screen.findByRole("button", { name: "Reveal apiKey" }));
  fireEvent.click(screen.getByRole("button", { name: /deals/ }));
  await waitFor(() => expect(urlText()).toContain("table=deals"));
  resolveReveal("revealed-after-table");
  await act(async () => {
    await Promise.resolve();
  });
  expect(screen.queryByText("revealed-after-table")).toBeNull();
  expect(screen.queryByText("revealed-secret-value")).toBeNull();
  expect(document.body.innerHTML.includes(RAW_API_KEY)).toBe(false);
});

test("a count started for the previous filter does not replace the next one", async () => {
  const pending: Array<(value: { value: number; exact: boolean; capped: boolean }) => void> = [];
  mount(
    browserAdapter({
      count: () => new Promise((resolve) => pending.push(resolve)),
    }),
  );
  await screen.findByText("hello");
  fireEvent.click(screen.getByRole("button", { name: "Count exactly" }));
  expect(pending).toHaveLength(1);
  fireEvent.click(screen.getByRole("button", { name: "Add filter" }));
  fireEvent.change(screen.getByRole("combobox", { name: "Column" }), { target: { value: "title" } });
  fireEvent.change(screen.getByRole("combobox", { name: "Operator" }), { target: { value: "eq" } });
  fireEvent.change(screen.getByRole("textbox", { name: "Value" }), { target: { value: "zzz" } });
  fireEvent.click(screen.getByRole("button", { name: "Apply filter" }));
  await waitFor(() => expect(urlText()).toContain("f=title.eq.zzz"));
  pending[0]?.({ value: 4242, exact: true, capped: false });
  await act(async () => {
    await Promise.resolve();
  });
  expect(screen.queryByText("4,242")).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Count exactly" }));
  expect(pending.length).toBeGreaterThanOrEqual(2);
  pending.at(-1)?.({ value: 17, exact: true, capped: false });
  expect(await screen.findByText("17")).toBeTruthy();
  expect(screen.queryByText("4,242")).toBeNull();
});

test("CSV export over the cap copies the first rows and says so", async () => {
  const writes = installClipboard();
  const total = COPY_ROW_CAP + 1;
  mount(
    browserAdapter({
      rows: async () => ({
        columns: ["title"],
        rows: Array.from({ length: total }, (_, index) => ({ id: `row-${index}`, cells: [`value-${index}`] })),
        nextCursor: null,
        elapsedMs: 1,
      }),
    }),
  );
  expect(await screen.findByText("value-0")).toBeTruthy();
  await exportCsv();
  await waitFor(() => expect(writes.length).toBe(1));
  const csv = writes[0] ?? "";
  expect(csv.includes("value-0")).toBe(true);
  expect(csv.includes(`value-${COPY_ROW_CAP - 1}`)).toBe(true);
  expect(csv.includes(`value-${COPY_ROW_CAP}`)).toBe(false);
  expect(csv.split("\r\n")).toHaveLength(COPY_ROW_CAP + 1);
  expect(screen.getByText(`Export stopped at ${COPY_ROW_CAP} rows.`)).toBeTruthy();
});

test("exactly 5000 rows is not capped unless another page exists", async () => {
  const rows = Array.from({ length: 5000 }, (_, index) => ({ id: `r${index}`, cells: ["x"] }));
  const done = mount(
    browserAdapter({
      rows: async () => ({ columns: ["title"], rows, nextCursor: null, elapsedMs: 1 }),
    }),
  );
  const grid = await screen.findByRole("grid", { name: "deals rows" });
  expect(grid.getAttribute("aria-rowcount")).toBe("5000");
  expect(screen.queryByText(/Showing the first/)).toBeNull();
  done.unmount();

  let calls = 0;
  mount(
    browserAdapter({
      rows: async () => {
        calls += 1;
        return { columns: ["title"], rows, nextCursor: "more", elapsedMs: 1 };
      },
    }),
  );
  expect(await screen.findByText("Showing the first 5000 rows. Add a filter to narrow it down.")).toBeTruthy();
  expect(calls).toBe(1);
}, 20000);
