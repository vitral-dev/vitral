import { readFileSync } from "node:fs";
import { join } from "node:path";
import { afterEach, expect, test } from "bun:test";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { useState } from "react";
import type { CapabilitiesContext, LiteralValue, TablesResponse, WriteCallOptions, WriteRequest } from "../src/core";
import { parseRowsResponse, parseTablesResponse, SECRET_MASK, t, type Cell, type Messages } from "../src/core";
import { DataBrowser, DataBrowserWriteError, htmlDataBrowserUI, type DataBrowserAdapter } from "../src/react";
import type { DataBrowserWriteAdapter } from "../src/core";
import { findMeasuredGrid } from "./grid";

const en = JSON.parse(readFileSync(join(import.meta.dir, "../messages/en.json"), "utf8")) as Messages;
const tablesPath = join(import.meta.dir, "../contract/fixtures/tables-response.json");
const rowsPath = join(import.meta.dir, "../contract/fixtures/rows-response.json");
const writeOk = JSON.parse(readFileSync(join(import.meta.dir, "../contract/fixtures/writes-response.json"), "utf8")) as {
  results: { id: string; version: number }[];
  commit: number;
  auditId: string;
};
const conflictBody = JSON.parse(readFileSync(join(import.meta.dir, "../contract/fixtures/writes-error-version-conflict.json"), "utf8")) as {
  error: { code: string; opIndex: number; currentVersion: number };
};
const rowFixture = JSON.parse(readFileSync(join(import.meta.dir, "../contract/fixtures/row-response.json"), "utf8")) as { version: number };

const RAW_PASSWORD = "raw-password-hunter2";
const NEW_SECRET = "new-secret-value";
const ROW_ID = "s01ARZ3NDEKTSV4RRFFQ69G5FAV";
const WRITE_CONTEXT: CapabilitiesContext = { userCanWrite: true, editingEnabled: true };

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

function writableTables(): TablesResponse {
  const tables = loadTables();
  tables.capabilities = { writes: true, version: true };
  return tables;
}

function dealRow(id: string, values: Record<string, unknown> = { title: "hello" }, version = rowFixture.version) {
  return { id, tenantId: "acme", values, bytes: 16, version };
}

function applied(id: string, version = writeOk.results[0]!.version) {
  return { results: [{ id, version }], commit: writeOk.commit, auditId: writeOk.auditId };
}

type WriteCall = { table: string; batch: WriteRequest; options?: WriteCallOptions };

function recordingWrites(impl?: (call: WriteCall, index: number) => Promise<unknown> | unknown): { calls: WriteCall[]; adapter: DataBrowserWriteAdapter } {
  const calls: WriteCall[] = [];
  const adapter: DataBrowserWriteAdapter = {
    writes: async (table, batch, options) => {
      const call = { table, batch, options };
      calls.push(call);
      if (impl) return impl(call, calls.length - 1) as never;
      const id = batch.ops[0] && "id" in batch.ops[0] ? batch.ops[0].id : "assigned-id";
      return applied(id);
    },
  };
  return { calls, adapter };
}

function Harness(props: {
  adapter: DataBrowserAdapter;
  writeAdapter?: DataBrowserWriteAdapter;
  initial: string;
  context?: CapabilitiesContext;
  editIdleMs?: number;
  vectorTables?: readonly string[];
  literals?: Readonly<Record<string, readonly LiteralValue[]>>;
  environment?: "production" | "oss";
}) {
  const [url, setUrl] = useState(props.initial);
  return (
    <>
      <output data-testid="url">{url}</output>
      <DataBrowser
        adapter={props.adapter}
        writeAdapter={props.writeAdapter}
        ui={htmlDataBrowserUI}
        messages={en}
        locale="en"
        url={url}
        capabilitiesContext={props.context}
        editIdleMs={props.editIdleMs}
        vectorTables={props.vectorTables}
        literals={props.literals}
        writeEnvironment={props.environment}
        onUrlChange={(params) => setUrl(params.toString())}
      />
    </>
  );
}

function mount(options: {
  rows?: DataBrowserAdapter["rows"];
  row?: DataBrowserAdapter["row"];
  tables?: TablesResponse;
  writeAdapter?: DataBrowserWriteAdapter;
  initial?: string;
  context?: CapabilitiesContext;
  editIdleMs?: number;
  vectorTables?: readonly string[];
  literals?: Readonly<Record<string, readonly LiteralValue[]>>;
  environment?: "production" | "oss";
  reveal?: DataBrowserAdapter["reveal"];
}) {
  const tables = options.tables ?? writableTables();
  const adapter: DataBrowserAdapter = {
    tables: async () => tables,
    rows: options.rows ?? (async () => loadRows()),
    row: options.row ?? (async (_table, id) => dealRow(id)),
    count: async () => ({ value: 2, exact: true, capped: false }),
    reveal: options.reveal,
  };
  return render(
    <Harness
      adapter={adapter}
      writeAdapter={options.writeAdapter}
      initial={options.initial ?? "table=deals"}
      context={options.context ?? WRITE_CONTEXT}
      editIdleMs={options.editIdleMs}
      vectorTables={options.vectorTables}
      literals={options.literals}
      environment={options.environment}
    />,
  );
}

function urlText() {
  return screen.getByTestId("url").textContent ?? "";
}

async function openEdit() {
  // Tests reach later columns (a reveal button, a cell to edit) right after this.
  await findMeasuredGrid("deals rows");
  fireEvent.click(screen.getByRole("button", { name: "Edit" }));
  expect(document.querySelector(".vdb")?.getAttribute("data-mode")).toBe("edit");
}

async function openRowForm() {
  await openEdit();
  fireEvent.keyDown(document, { key: "Enter" });
  const title = await screen.findByRole("textbox", { name: "title" });
  await waitFor(() => expect((title as HTMLInputElement).value).toBe("hello"));
  return title;
}

function expectNoSecret(extra = "") {
  const blob = `${document.body.innerHTML}\n${extra}`;
  expect(blob.includes(RAW_PASSWORD)).toBe(false);
  expect(blob.includes(NEW_SECRET)).toBe(false);
}

test("stays view-only without a write adapter or without capability", async () => {
  const { calls, adapter } = recordingWrites();
  mount({ writeAdapter: undefined, context: WRITE_CONTEXT, tables: writableTables() });
  await screen.findByText("hello");
  expect(screen.queryByRole("button", { name: "Edit" })).toBeNull();
  expect(screen.getByText("Read-only")).toBeTruthy();
  expect(screen.getByText("This deployment needs an update before you can edit. You can still view data.")).toBeTruthy();
  expect(screen.queryByRole("button", { name: "New document" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Apply" })).toBeNull();
  expect(document.querySelector("[data-slot=tray]")?.getAttribute("data-empty")).toBe("true");
  expect(urlText().includes("mode=")).toBe(false);

  cleanup();
  mount({ writeAdapter: adapter, context: { userCanWrite: false, editingEnabled: false }, tables: writableTables() });
  await screen.findByText("hello");
  expect(screen.queryByRole("button", { name: "Edit" })).toBeNull();
  expect(screen.getByText("Read-only")).toBeTruthy();
  expect(calls).toHaveLength(0);
});

test("mode defaults to view, stays out of the URL, and returns to view when idle", async () => {
  const { adapter } = recordingWrites();
  mount({ writeAdapter: adapter, editIdleMs: 80 });
  await screen.findByText("hello");
  const view = screen.getByRole("button", { name: "View" });
  expect(view.getAttribute("aria-pressed")).toBe("true");
  expect(document.querySelector(".vdb")?.getAttribute("data-mode")).toBe("view");
  expect(document.querySelector(".vdb-top")?.getAttribute("data-editing")).toBe("false");
  fireEvent.click(screen.getByRole("button", { name: "Edit" }));
  expect(screen.getByRole("button", { name: "Edit" }).getAttribute("aria-pressed")).toBe("true");
  expect(document.querySelector(".vdb-top")?.getAttribute("data-editing")).toBe("true");
  expect(urlText().includes("mode=")).toBe(false);
  await waitFor(() => expect(document.querySelector(".vdb")?.getAttribute("data-mode")).toBe("view"));
  expect(urlText().includes("mode=")).toBe(false);
  fireEvent.keyDown(document, { key: "e", shiftKey: true, metaKey: true });
  expect(document.querySelector(".vdb")?.getAttribute("data-mode")).toBe("edit");
  fireEvent.keyDown(document, { key: "e", shiftKey: true, metaKey: true });
  expect(document.querySelector(".vdb")?.getAttribute("data-mode")).toBe("view");
});

test("inline edit lands in the tray and apply sends the hydrated version", async () => {
  const { calls, adapter } = recordingWrites();
  mount({ writeAdapter: adapter });
  await openEdit();
  const gridCell = screen.getByRole("gridcell", { name: "hello" });
  fireEvent.click(gridCell);
  fireEvent.keyDown(document, { key: "Enter" });
  const editor = await screen.findByRole("textbox", { name: "Edit the cell title" });
  await waitFor(() => expect((editor as HTMLInputElement).value).toBe("hello"));
  fireEvent.change(editor, { target: { value: "next" } });
  fireEvent.blur(editor);
  expect(calls).toHaveLength(0);
  const tray = document.querySelector("[data-slot=tray]");
  expect(tray?.getAttribute("data-empty")).toBe("false");
  expect(tray?.getAttribute("aria-live")).toBe("polite");
  expect(tray?.textContent).toContain("hello → next");
  expect(tray?.textContent).toContain("This write does not run app functions.");
  expect(tray?.textContent).toContain("Undo lives in this tab. Reloading drops it.");
  fireEvent.click(screen.getByRole("button", { name: "Apply" }));
  await waitFor(() => expect(calls).toHaveLength(1));
  const op = calls[0]!.batch.ops[0];
  expect(calls[0]!.table).toBe("deals");
  expect(op).toEqual({ op: "patch", id: ROW_ID, expectedVersion: rowFixture.version, set: { title: "next" } });
  expect(calls[0]!.options).toBeUndefined();
  expect(urlText().includes("mode=")).toBe(false);
});

test("local undo and redo stay in the tray until apply", async () => {
  const { calls, adapter } = recordingWrites();
  mount({ writeAdapter: adapter });
  const title = await openRowForm();
  fireEvent.change(title, { target: { value: "next" } });
  fireEvent.blur(title);
  await screen.findByRole("button", { name: "Apply" });
  expect(calls).toHaveLength(0);
  fireEvent.keyDown(document, { key: "z", metaKey: true });
  await waitFor(() => expect(document.querySelector("[data-slot=tray]")?.getAttribute("data-empty")).toBe("true"));
  fireEvent.keyDown(document, { key: "z", metaKey: true, shiftKey: true });
  await screen.findByRole("button", { name: "Apply" });
  expect(calls).toHaveLength(0);
});

test("masked replace never shows or sends the previous secret", async () => {
  const tables = writableTables();
  const deals = tables.tables.find((table) => table.name === "deals");
  const template = deals?.columns.find((column) => column.name === "title");
  if (!deals || !template) throw new Error("deals");
  deals.columns.push({ ...template, name: "password" });
  const { calls, adapter } = recordingWrites();
  mount({
    tables,
    writeAdapter: adapter,
    rows: async () => ({
      columns: ["title", "password"],
      rows: [{ id: ROW_ID, cells: ["hello", RAW_PASSWORD] }],
      nextCursor: null,
      elapsedMs: 1,
    }),
    row: async (_table, id) => dealRow(id, { title: "hello", password: RAW_PASSWORD }),
  });
  await openEdit();
  expectNoSecret();
  const reveal = screen.getByRole("button", { name: "Reveal password" });
  const cell = reveal.closest("[role=gridcell]");
  if (!cell) throw new Error("password cell");
  fireEvent.click(cell);
  fireEvent.keyDown(document, { key: "Enter" });
  const editor = await screen.findByRole("textbox", { name: "Edit the cell password" });
  expect((editor as HTMLInputElement).value).toBe("");
  fireEvent.change(editor, { target: { value: NEW_SECRET } });
  fireEvent.blur(editor);
  await screen.findByText("•••• → ••••");
  expectNoSecret();
  fireEvent.click(screen.getByRole("button", { name: "Apply" }));
  await waitFor(() => expect(calls).toHaveLength(1));
  const op = calls[0]!.batch.ops[0];
  expect(op?.op).toBe("patch");
  if (op?.op === "patch") {
    expect(op.expectedVersion).toBe(rowFixture.version);
    expect(op.set).toEqual({ password: NEW_SECRET });
  }
  expect(JSON.stringify(calls[0]!.batch).includes(RAW_PASSWORD)).toBe(false);
  expectNoSecret(JSON.stringify(calls.map((call) => ({ ...call, batch: { ops: call.batch.ops.map((item) => (item.op === "patch" ? { ...item, set: {} } : item)) } }))));
});

test("edit as JSON validates syntax and refuses a vector table", async () => {
  const { calls, adapter } = recordingWrites();
  mount({ writeAdapter: adapter, vectorTables: ["deals"] });
  await openRowForm();
  const blocked = screen.getByRole("button", { name: "Edit as JSON" });
  expect(blocked.hasAttribute("disabled")).toBe(true);
  expect(screen.getByText("A table with vectors cannot be replaced as JSON.")).toBeTruthy();
  expect(screen.queryByRole("textbox", { name: "Document JSON" })).toBeNull();
  expect(calls).toHaveLength(0);

  cleanup();
  const second = recordingWrites();
  mount({ writeAdapter: second.adapter });
  await openRowForm();
  fireEvent.click(screen.getByRole("button", { name: "Edit as JSON" }));
  const json = await screen.findByRole("textbox", { name: "Document JSON" });
  fireEvent.change(json, { target: { value: "{nope" } });
  fireEvent.click(screen.getByRole("button", { name: "Stage JSON" }));
  await waitFor(() => expect(screen.getAllByText("That JSON is not valid.").length).toBeGreaterThan(0));
  expect(second.calls).toHaveLength(0);
  fireEvent.change(json, { target: { value: '{"title":"from-json"}' } });
  fireEvent.click(screen.getByRole("button", { name: "Stage JSON" }));
  await screen.findByRole("button", { name: "Apply" });
  fireEvent.click(screen.getByRole("button", { name: "Apply" }));
  await waitFor(() => expect(second.calls).toHaveLength(1));
  const op = second.calls[0]!.batch.ops[0];
  expect(op?.op).toBe("replace");
  if (op?.op === "replace") {
    expect(op.expectedVersion).toBe(rowFixture.version);
    expect(op.document).toEqual({ title: "from-json" });
    expect("id" in op.document).toBe(false);
  }
});

test("edit as JSON stays closed until masked fields are revealed", async () => {
  const tables = writableTables();
  const deals = tables.tables.find((table) => table.name === "deals");
  const template = deals?.columns.find((column) => column.name === "title");
  if (!deals || !template) throw new Error("deals");
  deals.columns.push({ ...template, name: "password" });
  const { adapter } = recordingWrites();
  mount({
    tables,
    writeAdapter: adapter,
    rows: async () => ({
      columns: ["title", "password"],
      rows: [{ id: ROW_ID, cells: ["hello", RAW_PASSWORD] as Cell[] }],
      nextCursor: null,
      elapsedMs: 1,
    }),
    row: async (_table, id) => dealRow(id, { title: "hello", password: RAW_PASSWORD }),
  });
  await openRowForm();
  const blocked = screen.getByRole("button", { name: "Edit as JSON" });
  expect(blocked.hasAttribute("disabled")).toBe(true);
  expect(screen.getByText("Reveal hidden fields before editing the document as JSON.")).toBeTruthy();
  expect(screen.queryByRole("textbox", { name: "Document JSON" })).toBeNull();
  expectNoSecret();
});

test("delete selection asks for the table name in production", async () => {
  const { calls, adapter } = recordingWrites(async (call) => ({
    results: call.batch.ops.map((op) => ({ id: "id" in op ? op.id : "x", version: 4 })),
    commit: writeOk.commit,
    auditId: writeOk.auditId,
  }));
  mount({ writeAdapter: adapter });
  await openEdit();
  fireEvent.click(screen.getByRole("checkbox", { name: "Select All" }));
  fireEvent.click(screen.getByRole("button", { name: "Delete" }));
  const review = await screen.findByRole("button", { name: "Review" });
  expect(calls).toHaveLength(0);
  fireEvent.click(review);
  const dialog = await screen.findByRole("dialog", { name: "Review and apply" });
  expect(dialog.getAttribute("aria-modal")).toBe("true");
  expect(dialog.contains(document.activeElement)).toBe(true);
  expect(within(dialog).getByText("This write does not run app functions.")).toBeTruthy();
  expect(within(dialog).getByText("Deleting a document does not remove its files.")).toBeTruthy();
  const typed = within(dialog).getByRole("textbox", { name: "Type deals" });
  const apply = within(dialog).getByRole("button", { name: "Apply" });
  expect(apply.hasAttribute("disabled")).toBe(true);
  apply.focus();
  fireEvent.keyDown(dialog, { key: "Tab" });
  expect(document.activeElement).toBe(typed);
  fireEvent.change(typed, { target: { value: "nope" } });
  expect(apply.hasAttribute("disabled")).toBe(true);
  fireEvent.change(typed, { target: { value: "deals" } });
  expect(apply.hasAttribute("disabled")).toBe(false);
  fireEvent.keyDown(typed, { key: "Enter", metaKey: true });
  await waitFor(() => expect(calls).toHaveLength(1));
  const ops = calls[0]!.batch.ops;
  expect(ops).toHaveLength(2);
  expect(ops.every((op) => op.op === "delete" && op.expectedVersion === rowFixture.version)).toBe(true);
  expect(screen.getByRole("button", { name: "Undo last apply" }).hasAttribute("disabled")).toBe(true);
  expect(screen.getByText("A deleted document can't be put back with the same id.")).toBeTruthy();
  expect(screen.getByText("Undo lives in this tab. Reloading drops it.")).toBeTruthy();
});

test("more than 25 deletes warn, and 501 is refused whole", async () => {
  const { calls, adapter } = recordingWrites();
  const many = (count: number) => ({
    columns: ["title"],
    rows: Array.from({ length: count }, (_, index) => ({ id: `row-${index}`, cells: ["hello"] as Cell[] })),
    nextCursor: null,
    elapsedMs: 1,
  });
  mount({ writeAdapter: adapter, rows: async () => many(26) });
  await openEdit();
  fireEvent.click(screen.getByRole("checkbox", { name: "Select All" }));
  fireEvent.click(screen.getByRole("button", { name: "Delete" }));
  fireEvent.click(await screen.findByRole("button", { name: "Review" }));
  await waitFor(() => expect(screen.getAllByText("More than 25 deletes can't be undone from here.").length).toBeGreaterThan(0));
  expect(calls).toHaveLength(0);

  cleanup();
  const refused = recordingWrites();
  mount({ writeAdapter: refused.adapter, rows: async () => many(501) });
  await openEdit();
  fireEvent.click(screen.getByRole("checkbox", { name: "Select All" }));
  fireEvent.click(screen.getByRole("button", { name: "Delete" }));
  expect(await screen.findByText("A batch can hold at most 500 changes.")).toBeTruthy();
  expect(document.querySelector("[data-slot=tray]")?.getAttribute("data-empty")).toBe("true");
  expect(refused.calls).toHaveLength(0);
});

test("a version conflict can be reapplied or discarded", async () => {
  let failed = false;
  const { calls, adapter } = recordingWrites(async () => {
    if (!failed) {
      failed = true;
      throw new DataBrowserWriteError(409, conflictBody);
    }
    return applied(ROW_ID, conflictBody.error.currentVersion);
  });
  mount({
    writeAdapter: adapter,
    row: async () =>
      failed
        ? dealRow(ROW_ID, { title: "server-now", password: RAW_PASSWORD }, conflictBody.error.currentVersion)
        : dealRow(ROW_ID, { title: "hello" }),
  });
  const title = await openRowForm();
  fireEvent.change(title, { target: { value: "next" } });
  fireEvent.blur(title);
  fireEvent.click(await screen.findByRole("button", { name: "Apply" }));
  const dialog = await screen.findByRole("dialog", { name: "This document changed" });
  expect(within(dialog).getByText(/hello → next/)).toBeTruthy();
  expect(await within(dialog).findByText(/server-now/)).toBeTruthy();
  expectNoSecret();
  fireEvent.click(within(dialog).getByRole("button", { name: "Apply on top" }));
  await waitFor(() => expect(calls).toHaveLength(2));
  const again = calls[1]!.batch.ops[0];
  expect(again?.op).toBe("patch");
  if (again?.op === "patch") expect(again.expectedVersion).toBe(conflictBody.error.currentVersion);
  fireEvent.click(screen.getByRole("button", { name: "Undo last apply" }));
  await waitFor(() => expect(calls).toHaveLength(3));
  expect(calls[2]!.options).toEqual({ undoOf: writeOk.auditId });
  expect(calls[2]!.batch.ops[0]).toEqual({
    op: "patch",
    id: ROW_ID,
    expectedVersion: conflictBody.error.currentVersion,
    set: { title: "server-now" },
  });
  expect(JSON.stringify(calls[2]!.batch).includes("hello")).toBe(false);
  expect(JSON.stringify(calls[2]!.batch).includes(RAW_PASSWORD)).toBe(false);

  cleanup();
  failed = false;
  const discarded = recordingWrites(async () => {
    throw new DataBrowserWriteError(409, conflictBody);
  });
  mount({
    writeAdapter: discarded.adapter,
    row: async () => dealRow(ROW_ID, { title: "hello" }),
  });
  const field = await openRowForm();
  fireEvent.change(field, { target: { value: "next" } });
  fireEvent.blur(field);
  fireEvent.click(await screen.findByRole("button", { name: "Apply" }));
  const conflict = await screen.findByRole("dialog", { name: "This document changed" });
  fireEvent.keyDown(conflict, { key: "Escape" });
  await waitFor(() => expect(screen.queryByRole("dialog", { name: "This document changed" })).toBeNull());
  expect(screen.getByRole("button", { name: "Apply" })).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Apply" }));
  const againDialog = await screen.findByRole("dialog", { name: "This document changed" });
  fireEvent.click(within(againDialog).getByRole("button", { name: "Discard yours" }));
  await waitFor(() => expect(document.querySelector("[data-slot=tray]")?.getAttribute("data-empty")).toBe("true"));
  expect(discarded.calls).toHaveLength(2);
});

test("apply on top does not send until the refetched row is at currentVersion", async () => {
  let failed = false;
  const { calls, adapter } = recordingWrites(async () => {
    failed = true;
    throw new DataBrowserWriteError(409, conflictBody);
  });
  mount({
    writeAdapter: adapter,
    row: async () => dealRow(ROW_ID, { title: failed ? "server-now" : "hello" }, rowFixture.version),
  });
  const title = await openRowForm();
  fireEvent.change(title, { target: { value: "next" } });
  fireEvent.blur(title);
  fireEvent.click(await screen.findByRole("button", { name: "Apply" }));
  const dialog = await screen.findByRole("dialog", { name: "This document changed" });
  fireEvent.click(within(dialog).getByRole("button", { name: "Apply on top" }));
  expect(await screen.findByText("Load the row before you edit it.")).toBeTruthy();
  expect(calls).toHaveLength(1);
  expect(screen.getByRole("dialog", { name: "This document changed" })).toBeTruthy();
  expect(calls[0]!.batch.ops[0]).toMatchObject({ expectedVersion: rowFixture.version });
});

const NESTED_EMAIL = "j\u2022\u2022\u2022@d\u2022\u2022\u2022.com";
const NESTED_SECRET = "nested-secret-SHOULD-NOT-COPY";

function nestedTables() {
  const tables = writableTables();
  const deals = tables.tables.find((table) => table.name === "deals");
  const template = deals?.columns.find((column) => column.name === "title");
  if (!deals || !template) throw new Error("deals");
  deals.columns.push({ ...template, name: "contacts", kind: "array", sqlType: "jsonb", optional: true });
  return tables;
}

function nestedValues(): Record<string, unknown> {
  return {
    title: "hello",
    contacts: [NESTED_EMAIL],
    meta: { password: NESTED_SECRET, name: "Ada" },
  };
}

test("nested masks require reveal and are not written back", async () => {
  const { calls, adapter } = recordingWrites();
  mount({
    tables: nestedTables(),
    writeAdapter: adapter,
    initial: "table=deals&tenant=acme",
    rows: async () => ({
      columns: ["title"],
      rows: [{ id: ROW_ID, cells: ["hello"] }],
      nextCursor: null,
      elapsedMs: 1,
    }),
    row: async (_table, id) => dealRow(id, nestedValues()),
  });
  await openRowForm();
  const blocked = screen.getByRole("button", { name: "Edit as JSON" });
  await waitFor(() => expect(blocked.hasAttribute("disabled")).toBe(true));
  expect(screen.getByText("Reveal hidden fields before editing the document as JSON.")).toBeTruthy();
  expect(screen.queryByRole("textbox", { name: "Document JSON" })).toBeNull();
  const meta = screen.getByRole("textbox", { name: "meta" }) as HTMLTextAreaElement;
  expect(meta.value).toBe("");
  expect(document.body.innerHTML.includes(NESTED_EMAIL)).toBe(false);
  expect(document.body.innerHTML.includes(NESTED_SECRET)).toBe(false);

  fireEvent.click(screen.getByRole("button", { name: "Duplicate" }));
  await screen.findByText("New document");
  fireEvent.click(await screen.findByRole("button", { name: "Apply" }));
  await waitFor(() => expect(calls).toHaveLength(1));
  const copy = calls[0]!.batch.ops[0];
  expect(copy?.op).toBe("insert");
  if (copy?.op === "insert") {
    expect(copy.document.title).toBe("hello");
    expect(copy.document).not.toHaveProperty("contacts");
    expect(copy.document).not.toHaveProperty("meta");
  }
  const wire = JSON.stringify(calls[0]!.batch);
  expect(wire.includes(NESTED_EMAIL)).toBe(false);
  expect(wire.includes(NESTED_SECRET)).toBe(false);
  expect(wire.includes("\u2022")).toBe(false);

  cleanup();
  const edited = recordingWrites();
  mount({
    tables: nestedTables(),
    writeAdapter: edited.adapter,
    rows: async () => ({
      columns: ["title"],
      rows: [{ id: ROW_ID, cells: ["hello"] }],
      nextCursor: null,
      elapsedMs: 1,
    }),
    row: async (_table, id) => dealRow(id, nestedValues()),
  });
  await openRowForm();
  const field = screen.getByRole("textbox", { name: "meta" }) as HTMLTextAreaElement;
  await waitFor(() => expect(field.value).toBe(""));
  fireEvent.change(field, { target: { value: '{"name":"Ada"}' } });
  fireEvent.blur(field);
  fireEvent.click(await screen.findByRole("button", { name: "Apply" }));
  await waitFor(() => expect(edited.calls).toHaveLength(1));
  const patched = edited.calls[0]!.batch.ops[0];
  expect(patched?.op).toBe("patch");
  if (patched?.op === "patch") expect(patched.set).toEqual({ meta: { name: "Ada" } });
  const sent = JSON.stringify(edited.calls[0]!.batch);
  expect(sent.includes(NESTED_EMAIL)).toBe(false);
  expect(sent.includes(NESTED_SECRET)).toBe(false);
  expect(sent.includes("\u2022")).toBe(false);
  expect(screen.getByRole("button", { name: "Undo last apply" }).hasAttribute("disabled")).toBe(true);
  expect(screen.getByText("Some fields could not be restored.")).toBeTruthy();
  expect(edited.calls).toHaveLength(1);
});

test("edit as JSON and inline editors keep a string 5 distinct from a number 5", async () => {
  const tables = writableTables();
  const deals = tables.tables.find((table) => table.name === "deals");
  const template = deals?.columns.find((column) => column.name === "title");
  if (!deals || !template) throw new Error("deals");
  deals.columns.push({ ...template, name: "code", kind: "string", optional: true });
  const { calls, adapter } = recordingWrites();
  mount({
    tables,
    writeAdapter: adapter,
    rows: async () => ({
      columns: ["title", "code"],
      rows: [{ id: ROW_ID, cells: ["hello", "5"] as Cell[] }],
      nextCursor: null,
      elapsedMs: 1,
    }),
    row: async (_table, id) => dealRow(id, { title: "hello", code: "5", amount: 5 }),
  });
  await openRowForm();
  const amount = screen.getByRole("textbox", { name: "amount" }) as HTMLInputElement;
  await waitFor(() => expect(amount.value).toBe("5"));
  fireEvent.change(amount, { target: { value: "5" } });
  fireEvent.blur(amount);
  expect(document.querySelector("[data-slot=tray]")?.getAttribute("data-empty")).toBe("true");

  fireEvent.click(screen.getByRole("button", { name: "Edit as JSON" }));
  const json = (await screen.findByRole("textbox", { name: "Document JSON" })) as HTMLTextAreaElement;
  const parsed = JSON.parse(json.value) as { code: unknown; amount: unknown; title: unknown };
  expect(parsed.code).toBe("5");
  expect(typeof parsed.code).toBe("string");
  expect(parsed.amount).toBe(5);
  expect(typeof parsed.amount).toBe("number");
  expect(json.value.includes('"amount": "5"')).toBe(false);
  fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
  await waitFor(() => expect(screen.queryByRole("textbox", { name: "Document JSON" })).toBeNull());

  await openEdit();
  fireEvent.click(screen.getByRole("gridcell", { name: "5" }));
  fireEvent.keyDown(document, { key: "Enter" });
  const editor = (await screen.findByRole("textbox", { name: "Edit the cell code" })) as HTMLInputElement;
  expect(editor.value).toBe("5");
  fireEvent.change(editor, { target: { value: "6" } });
  fireEvent.blur(editor);
  fireEvent.click(await screen.findByRole("button", { name: "Apply" }));
  await waitFor(() => expect(calls).toHaveLength(1));
  const op = calls[0]!.batch.ops[0];
  expect(op?.op).toBe("patch");
  if (op?.op === "patch") {
    expect(op.set).toEqual({ code: "6" });
    expect(typeof op.set?.code).toBe("string");
  }
});

test("insert and duplicate send no id", async () => {
  const { calls, adapter } = recordingWrites(async () => ({
    results: [{ id: "assigned-id", version: 1 }],
    commit: writeOk.commit,
    auditId: writeOk.auditId,
  }));
  mount({ writeAdapter: adapter, initial: "table=deals&tenant=acme" });
  await openEdit();
  fireEvent.click(screen.getByRole("button", { name: "New document" }));
  const title = await screen.findByRole("textbox", { name: "title" });
  const tenant = screen.getByRole("textbox", { name: "tenantId" }) as HTMLInputElement;
  expect(tenant.value).toBe("acme");
  expect(tenant.disabled).toBe(true);
  fireEvent.change(title, { target: { value: "new" } });
  fireEvent.blur(title);
  fireEvent.click(await screen.findByRole("button", { name: "Apply" }));
  await waitFor(() => expect(calls).toHaveLength(1));
  const inserted = calls[0]!.batch.ops[0];
  expect(inserted?.op).toBe("insert");
  if (inserted?.op === "insert") {
    expect(inserted.document).toEqual({ tenantId: "acme", title: "new" });
    expect("id" in inserted.document).toBe(false);
  }
  fireEvent.click(screen.getByRole("button", { name: "Undo last apply" }));
  await waitFor(() => expect(calls).toHaveLength(2));
  expect(calls[1]!.options).toEqual({ undoOf: writeOk.auditId });
  expect(calls[1]!.batch.ops[0]).toEqual({ op: "delete", id: "assigned-id", expectedVersion: 1 });

  cleanup();
  const duplicated = recordingWrites();
  mount({ writeAdapter: duplicated.adapter, initial: "table=deals&tenant=acme" });
  await openRowForm();
  fireEvent.click(screen.getByRole("button", { name: "Duplicate" }));
  await screen.findByText("New document");
  fireEvent.click(await screen.findByRole("button", { name: "Apply" }));
  await waitFor(() => expect(duplicated.calls).toHaveLength(1));
  const copy = duplicated.calls[0]!.batch.ops[0];
  expect(copy?.op).toBe("insert");
  if (copy?.op === "insert") {
    expect(copy.document.tenantId).toBe("acme");
    expect(copy.document.title).toBe("hello");
    expect("id" in copy.document).toBe(false);
  }
});

test("undo after apply sends a compensating batch", async () => {
  const { calls, adapter } = recordingWrites();
  mount({ writeAdapter: adapter });
  const title = await openRowForm();
  fireEvent.change(title, { target: { value: "next" } });
  fireEvent.blur(title);
  fireEvent.click(await screen.findByRole("button", { name: "Apply" }));
  await waitFor(() => expect(calls).toHaveLength(1));
  expect(screen.getByText("Undo lives in this tab. Reloading drops it.")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Undo last apply" }));
  await waitFor(() => expect(calls).toHaveLength(2));
  expect(calls[1]!.options).toEqual({ undoOf: writeOk.auditId });
  expect(calls[1]!.batch.ops[0]).toEqual({
    op: "patch",
    id: ROW_ID,
    expectedVersion: writeOk.results[0]!.version,
    set: { title: "hello" },
  });
});

test("activity renders audit field names only", async () => {
  const { adapter } = recordingWrites();
  adapter.audit = async (query) => {
    expect(query.limit).toBe(50);
    expect(query.table).toBe("deals");
    return {
      rows: [
        {
          id: "audit-1",
          at: "2026-01-02T03:04:05Z",
          keyKind: "admin",
          actor: "ana",
          action: "patch",
          table: "deals",
          docId: ROW_ID,
          versionBefore: 7,
          versionAfter: 8,
          commit: writeOk.commit,
          fields: ["title"],
        },
      ],
      nextCursor: null,
    };
  };
  mount({ writeAdapter: adapter });
  await screen.findByText("hello");
  fireEvent.click(screen.getByRole("tab", { name: "Activity" }));
  expect(await screen.findByText("title")).toBeTruthy();
  expect(screen.getByText("ana")).toBeTruthy();
  expect(screen.getByText("patch")).toBeTruthy();
  expect(screen.getByText(ROW_ID)).toBeTruthy();
  expect(screen.getByText(String(writeOk.commit))).toBeTruthy();
  expect(document.body.innerHTML.includes(RAW_PASSWORD)).toBe(false);

  cleanup();
  const leaked = recordingWrites();
  leaked.adapter.audit = async () => ({ rows: [], values: RAW_PASSWORD, nextCursor: null } as never);
  mount({ writeAdapter: leaked.adapter });
  await screen.findByText("hello");
  fireEvent.click(screen.getByRole("tab", { name: "Activity" }));
  expect(await screen.findByText("Something went wrong. Try again.")).toBeTruthy();
  expectNoSecret();
});

test("inspector edits number, int64, boolean, and literal", async () => {
  const tables = writableTables();
  const deals = tables.tables.find((table) => table.name === "deals");
  const template = deals?.columns.find((column) => column.name === "title");
  if (!deals || !template) throw new Error("deals");
  deals.columns.push({ ...template, name: "rank", kind: "int64", sqlType: "int8" });
  deals.columns.push({ ...template, name: "status", kind: "literal" });
  const { calls, adapter } = recordingWrites();
  mount({
    tables,
    writeAdapter: adapter,
    literals: { "deals.status": ["open", "lost"] },
    row: async (_table, id) => dealRow(id, { title: "hello", amount: 1.5, rank: 12, open: true, status: "open" }),
  });
  await openRowForm();
  const amount = screen.getByRole("textbox", { name: "amount" }) as HTMLInputElement;
  await waitFor(() => expect(amount.value).toBe("1.5"));
  fireEvent.change(amount, { target: { value: "2.50" } });
  fireEvent.blur(amount);
  const rank = screen.getByRole("textbox", { name: "rank" }) as HTMLInputElement;
  await waitFor(() => expect(rank.value).toBe("12"));
  fireEvent.change(rank, { target: { value: "13" } });
  fireEvent.blur(rank);
  fireEvent.click(screen.getByRole("checkbox", { name: "open" }));
  fireEvent.change(screen.getByRole("combobox", { name: "status" }), { target: { value: "lost" } });
  fireEvent.click(await screen.findByRole("button", { name: "Apply" }));
  await waitFor(() => expect(calls).toHaveLength(1));
  const op = calls[0]!.batch.ops[0];
  expect(op?.op).toBe("patch");
  if (op?.op === "patch") {
    expect(op.expectedVersion).toBe(rowFixture.version);
    expect(op.set?.amount).toBe(2.5);
    expect(op.set?.rank).toBe(13);
    expect(op.set?.open).toBe(false);
    expect(op.set?.status).toBe("lost");
  }
});

test("escape cancels an inline edit", async () => {
  const { calls, adapter } = recordingWrites();
  mount({ writeAdapter: adapter });
  await openEdit();
  fireEvent.click(screen.getByRole("gridcell", { name: "hello" }));
  fireEvent.keyDown(document, { key: "Enter" });
  const editor = await screen.findByRole("textbox", { name: "Edit the cell title" });
  fireEvent.change(editor, { target: { value: "next" } });
  fireEvent.keyDown(editor, { key: "Escape" });
  await waitFor(() => expect(screen.queryByRole("textbox", { name: "Edit the cell title" })).toBeNull());
  expect(document.querySelector("[data-slot=tray]")?.getAttribute("data-empty")).toBe("true");
  expect(calls).toHaveLength(0);
});

function dealsColumn(tables: TablesResponse, name: string, kind: "string" | "number" = "string", optional = true) {
  const deals = tables.tables.find((table) => table.name === "deals");
  const template = deals?.columns.find((column) => column.name === "title");
  if (!deals || !template) throw new Error("deals");
  deals.columns.push({ ...template, name, kind, optional });
}

/** Tray line is `tenantId:  → acme`. Read that row only, so the token is not the buttons that follow it. */
function trayTenant(): string | null {
  const line = [...document.querySelectorAll("[data-slot=tray] li")]
    .map((item) => item.textContent ?? "")
    .find((text) => text.trimStart().startsWith("tenantId:"));
  if (!line) return null;
  return line.match(/→\s*([A-Za-z0-9_.-]+)/)?.[1] ?? null;
}

test("blur does not stage a field unless its text changed", async () => {
  const tables = writableTables();
  dealsColumn(tables, "password");
  dealsColumn(tables, "note");
  const { calls, adapter } = recordingWrites();
  mount({
    tables,
    writeAdapter: adapter,
    rows: async () => ({
      columns: ["title", "password", "amount"],
      rows: [{ id: ROW_ID, cells: ["hello", RAW_PASSWORD, "12"] as Cell[] }],
      nextCursor: null,
      elapsedMs: 1,
    }),
    row: async (_table, id) => dealRow(id, { title: "hello", password: RAW_PASSWORD, amount: "12" }),
  });
  const title = await openRowForm();
  fireEvent.change(title, { target: { value: "next" } });
  fireEvent.blur(title);
  const password = screen.getByRole("textbox", { name: "password" }) as HTMLInputElement;
  expect(password.value).toBe("");
  password.focus();
  fireEvent.keyDown(password, { key: "Tab" });
  fireEvent.blur(password);
  const note = screen.getByRole("textbox", { name: "note" }) as HTMLInputElement;
  expect(note.value).toBe("");
  fireEvent.blur(note);
  const amount = screen.getByRole("textbox", { name: "amount" }) as HTMLInputElement;
  await waitFor(() => expect(amount.value).toBe("12"));
  fireEvent.change(amount, { target: { value: "12" } });
  fireEvent.blur(amount);
  expect(document.body.textContent?.includes("•••• → ••••")).toBe(false);
  expectNoSecret();
  fireEvent.click(await screen.findByRole("button", { name: "Apply" }));
  await waitFor(() => expect(calls).toHaveLength(1));
  const patched = calls[0]!.batch.ops[0];
  expect(patched?.op).toBe("patch");
  if (patched?.op === "patch") expect(patched.set).toEqual({ title: "next" });

  cleanup();
  const inline = recordingWrites();
  const inlineTables = writableTables();
  dealsColumn(inlineTables, "password");
  mount({
    tables: inlineTables,
    writeAdapter: inline.adapter,
    rows: async () => ({
      columns: ["title", "password"],
      rows: [{ id: ROW_ID, cells: ["hello", RAW_PASSWORD] as Cell[] }],
      nextCursor: null,
      elapsedMs: 1,
    }),
    row: async (_table, id) => dealRow(id, { title: "hello", password: RAW_PASSWORD }),
  });
  await openEdit();
  const reveal = screen.getByRole("button", { name: "Reveal password" });
  const cell = reveal.closest("[role=gridcell]");
  if (!cell) throw new Error("password cell");
  fireEvent.click(cell);
  fireEvent.keyDown(document, { key: "Enter" });
  const editor = (await screen.findByRole("textbox", { name: "Edit the cell password" })) as HTMLInputElement;
  expect(editor.value).toBe("");
  fireEvent.blur(editor);
  await waitFor(() => expect(screen.queryByRole("textbox", { name: "Edit the cell password" })).toBeNull());
  expect(document.querySelector("[data-slot=tray]")?.getAttribute("data-empty")).toBe("true");
  expect(document.body.textContent?.includes("•••• → ••••")).toBe(false);
  expect(inline.calls).toHaveLength(0);
  expectNoSecret();

  cleanup();
  const created = recordingWrites();
  mount({ writeAdapter: created.adapter, initial: "table=deals&tenant=acme" });
  await openEdit();
  fireEvent.click(screen.getByRole("button", { name: "New document" }));
  const newTitle = (await screen.findByRole("textbox", { name: "title" })) as HTMLInputElement;
  const owner = screen.getByRole("textbox", { name: "ownerId" }) as HTMLInputElement;
  expect(newTitle.value).toBe("");
  expect(owner.value).toBe("");
  fireEvent.blur(newTitle);
  fireEvent.blur(owner);
  fireEvent.click(await screen.findByRole("button", { name: "Apply" }));
  await waitFor(() => expect(created.calls).toHaveLength(1));
  const inserted = created.calls[0]!.batch.ops[0];
  expect(inserted?.op).toBe("insert");
  if (inserted?.op === "insert") expect(inserted.document).toEqual({ tenantId: "acme" });
});

test("a second production delete starts with an empty table name", async () => {
  const { calls, adapter } = recordingWrites(async (call) => ({
    results: call.batch.ops.map((op) => ({ id: "id" in op ? op.id : "x", version: 4 })),
    commit: writeOk.commit,
    auditId: writeOk.auditId,
  }));
  mount({ writeAdapter: adapter, environment: "production" });
  await openEdit();
  const selectAll = () => screen.getByRole("checkbox", { name: "Select All" }) as HTMLInputElement;
  if (!selectAll().checked) fireEvent.click(selectAll());
  fireEvent.click(screen.getByRole("button", { name: "Delete" }));
  fireEvent.click(await screen.findByRole("button", { name: "Review" }));
  const first = await screen.findByRole("dialog", { name: "Review and apply" });
  const firstTyped = within(first).getByRole("textbox", { name: "Type deals" });
  fireEvent.change(firstTyped, { target: { value: "deals" } });
  fireEvent.keyDown(first, { key: "Enter", metaKey: true });
  await waitFor(() => expect(calls).toHaveLength(1));
  await waitFor(() => expect(screen.queryByRole("dialog", { name: "Review and apply" })).toBeNull());
  await screen.findByRole("grid", { name: "deals rows" });

  if (!selectAll().checked) fireEvent.click(selectAll());
  fireEvent.click(screen.getByRole("button", { name: "Delete" }));
  fireEvent.click(await screen.findByRole("button", { name: "Review" }));
  const second = await screen.findByRole("dialog", { name: "Review and apply" });
  const typed = within(second).getByRole("textbox", { name: "Type deals" }) as HTMLInputElement;
  const apply = within(second).getByRole("button", { name: "Apply" });
  expect(typed.value).toBe("");
  expect(apply.hasAttribute("disabled")).toBe(true);
  fireEvent.keyDown(second, { key: "Enter", metaKey: true });
  expect(calls).toHaveLength(1);
  fireEvent.change(typed, { target: { value: "deals" } });
  expect(apply.hasAttribute("disabled")).toBe(false);
  fireEvent.keyDown(second, { key: "Enter", metaKey: true });
  await waitFor(() => expect(calls).toHaveLength(2));
  expect(calls[1]!.batch.ops.every((op) => op.op === "delete")).toBe(true);
});

test("edit form and edit as JSON stay closed when the table cannot be edited", async () => {
  const tables = writableTables();
  const deals = tables.tables.find((table) => table.name === "deals");
  if (!deals) throw new Error("deals");
  tables.tables.push({ ...deals, name: "notes", estimatedRows: null });
  const { adapter } = recordingWrites();
  mount({
    tables,
    writeAdapter: adapter,
    context: { ...WRITE_CONTEXT, protectedTables: ["notes"] },
    rows: async () => loadRows(),
  });
  await openEdit();

  async function openTableRow(name: RegExp, gridName: string) {
    fireEvent.click(screen.getByRole("button", { name }));
    const grid = await screen.findByRole("grid", { name: gridName });
    // The grid label updates before a row is focused. Enter opens nothing until then.
    const cell = await within(grid).findByRole("gridcell", { name: "hello" });
    cell.focus();
    fireEvent.click(cell);
    fireEvent.keyDown(document, { key: "Enter" });
    await screen.findByRole("tab", { name: "Fields" });
  }

  await openTableRow(/^members/, "members rows");
  expect(screen.queryByRole("button", { name: "Edit as JSON" })).toBeNull();
  expect(screen.queryByRole("textbox", { name: "title" })).toBeNull();
  expect(screen.queryByRole("button", { name: "New document" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Delete" })).toBeNull();

  await openTableRow(/legacy_logs/, "legacy_logs rows");
  expect(screen.queryByRole("button", { name: "Edit as JSON" })).toBeNull();
  expect(screen.queryByRole("textbox", { name: "title" })).toBeNull();
  expect(screen.queryByRole("button", { name: "New document" })).toBeNull();
  expect(screen.getByRole("button", { name: "Delete" })).toBeTruthy();
  expect(screen.getByRole("tab", { name: "Fields" })).toBeTruthy();

  await openTableRow(/^notes/, "notes rows");
  expect(screen.queryByRole("button", { name: "Edit as JSON" })).toBeNull();
  expect(screen.queryByRole("textbox", { name: "title" })).toBeNull();
  expect(screen.queryByRole("button", { name: "New document" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Delete" })).toBeNull();
  expect(screen.getByRole("tab", { name: "Fields" })).toBeTruthy();

  fireEvent.click(screen.getByRole("button", { name: /deals/ }));
  const dealsGrid = await screen.findByRole("grid", { name: "deals rows" });
  const dealsCell = await within(dealsGrid).findByRole("gridcell", { name: "hello" });
  dealsCell.focus();
  fireEvent.click(dealsCell);
  fireEvent.keyDown(document, { key: "Enter" });
  await screen.findByRole("textbox", { name: "title" });
  expect(screen.getByRole("button", { name: "Edit as JSON" })).toBeTruthy();
  expect(screen.getByRole("button", { name: "New document" })).toBeTruthy();
  expect(screen.queryByRole("tab", { name: "Fields" })).toBeNull();
});

test("a new document without a tenant scope keeps tenantId editable until apply", async () => {
  const { calls, adapter } = recordingWrites();
  mount({ writeAdapter: adapter, initial: "table=deals" });
  await openEdit();
  fireEvent.click(screen.getByRole("button", { name: "New document" }));
  const tenant = (await screen.findByRole("textbox", { name: "tenantId" })) as HTMLInputElement;
  expect(tenant.disabled).toBe(false);
  expect(tenant.value).toBe("");
  fireEvent.change(tenant, { target: { value: "a" } });
  expect(tenant.disabled).toBe(false);
  expect(tenant.value).toBe("a");
  expect(document.querySelector("[data-slot=tray]")?.getAttribute("data-empty")).toBe("true");
  expect(trayTenant()).toBeNull();
  fireEvent.change(tenant, { target: { value: "acme" } });
  expect(tenant.disabled).toBe(false);
  expect(document.querySelector("[data-slot=tray]")?.getAttribute("data-empty")).toBe("true");
  fireEvent.blur(tenant);
  await waitFor(() => expect(trayTenant()).toBe("acme"));
  expect(tenant.disabled).toBe(false);
  const title = screen.getByRole("textbox", { name: "title" }) as HTMLInputElement;
  fireEvent.change(title, { target: { value: "next" } });
  fireEvent.blur(title);
  fireEvent.change(tenant, { target: { value: "has space" } });
  fireEvent.blur(tenant);
  expect(screen.getAllByText('tenantId must be 1–64 letters, digits, "_", ".", or "-".').length).toBeGreaterThan(0);
  expect(trayTenant()).toBe("acme");
  expect(tenant.disabled).toBe(false);
  expect(tenant.value).toBe("has space");
  fireEvent.click(screen.getByRole("button", { name: "Apply" }));
  expect(calls).toHaveLength(0);
  fireEvent.change(tenant, { target: { value: "globex" } });
  expect(tenant.disabled).toBe(false);
  expect(trayTenant()).toBe("acme");
  fireEvent.click(screen.getByRole("button", { name: "Apply" }));
  await waitFor(() => expect(calls).toHaveLength(1));
  const inserted = calls[0]!.batch.ops[0];
  expect(inserted?.op).toBe("insert");
  if (inserted?.op === "insert") expect(inserted.document).toEqual({ tenantId: "globex", title: "next" });
});

test("a cleared draft is not written when the tenant is set later", async () => {
  const tables = writableTables();
  dealsColumn(tables, "password");
  const { calls, adapter } = recordingWrites();
  mount({ tables, writeAdapter: adapter, initial: "table=deals" });
  await openEdit();
  fireEvent.click(screen.getByRole("button", { name: "New document" }));
  const title = (await screen.findByRole("textbox", { name: "title" })) as HTMLInputElement;
  const secret = "draft-secret-value";
  fireEvent.change(title, { target: { value: "x" } });
  fireEvent.blur(title);
  await waitFor(() => expect(title.value).toBe("x"));
  fireEvent.change(title, { target: { value: "" } });
  fireEvent.blur(title);
  await waitFor(() => expect(title.value).toBe(""));

  const password = screen.getByRole("textbox", { name: "password" }) as HTMLInputElement;
  fireEvent.change(password, { target: { value: secret } });
  fireEvent.blur(password);
  await waitFor(() => expect(password.value).toBe(secret));
  fireEvent.change(password, { target: { value: "" } });
  fireEvent.blur(password);
  await waitFor(() => expect(password.value).toBe(""));

  const open = screen.getByRole("checkbox", { name: "open" }) as HTMLInputElement;
  fireEvent.click(open);
  await waitFor(() => expect(open.checked).toBe(true));
  fireEvent.click(open);
  await waitFor(() => expect(open.checked).toBe(false));

  const tenant = screen.getByRole("textbox", { name: "tenantId" }) as HTMLInputElement;
  fireEvent.change(tenant, { target: { value: "acme" } });
  fireEvent.keyDown(tenant, { key: "Enter", metaKey: true });
  await waitFor(() => expect(calls).toHaveLength(1));
  const inserted = calls[0]!.batch.ops[0];
  expect(inserted?.op).toBe("insert");
  if (inserted?.op === "insert") expect(inserted.document).toEqual({ tenantId: "acme" });
  expect(JSON.stringify(calls[0]!.batch).includes(secret)).toBe(false);
  expect(JSON.stringify(calls[0]!.batch).includes('"title"')).toBe(false);
});
