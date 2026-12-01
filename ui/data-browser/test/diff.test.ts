import { expect, test } from "bun:test";
import {
  diffPending,
  emptyPending,
  formatFieldDiff,
  pendingKey,
  reducePending,
  toWriteBatch,
  type EditScalar,
  type PendingEntry,
  type PendingState,
  type RowCtx,
  type WriteColumn,
} from "../src/core";
import { SECRET_MASK } from "../src/core/mask";

const columns: WriteColumn[] = [
  { name: "title", kind: "string", optional: false },
  { name: "amount", kind: "number", optional: true },
  { name: "count", kind: "int64", optional: true },
  { name: "note", kind: "string", optional: true },
  { name: "apiKey", kind: "string", optional: true },
];

function ctx(name = "deals"): RowCtx {
  return {
    capabilities: { name, canRead: true, canEdit: true, canInsert: true, canDelete: true },
    columns,
  };
}

function str(value: string): EditScalar {
  return { t: "string", v: value };
}

function base(entries: PendingEntry[]): PendingState {
  return { entries, hydrated: {}, nextSeq: entries.length + 1, undo: [], redo: [] };
}

function patch(table: string, id: string, seq: number, set: Record<string, EditScalar>, unset: string[] = []): PendingEntry {
  return {
    key: pendingKey(table, id),
    seq,
    table,
    id,
    op: "patch",
    expectedVersion: 7,
    set,
    unset,
    maskedFields: [],
  };
}

test("the review diff is field before and after, and a masked field is bullets on both sides", () => {
  const oldSecret = "raw-secret-DIFF-OLD";
  const nextSecret = "raw-secret-DIFF-NEW";
  let state = reducePending(emptyPending(), {
    type: "hydrate",
    input: { table: "deals", id: "deal-1", version: 4, values: { title: "a", note: "n", apiKey: oldSecret } },
  }).state;
  state = reducePending(state, { type: "setField", ctx: ctx(), id: "deal-1", field: "title", value: str("b") }).state;
  state = reducePending(state, { type: "unsetField", ctx: ctx(), id: "deal-1", field: "note" }).state;
  state = reducePending(state, { type: "setField", ctx: ctx(), id: "deal-1", field: "apiKey", value: str(nextSecret) }).state;
  const diff = diffPending(state);
  expect(diff).toHaveLength(1);
  const fields = diff[0]?.fields ?? [];
  expect(fields.find((field) => field.field === "title")).toMatchObject({ before: "a", after: "b", masked: false, unset: false });
  expect(fields.find((field) => field.field === "note")).toMatchObject({ before: "n", after: "", unset: true, masked: false });
  const masked = fields.find((field) => field.field === "apiKey");
  expect(masked?.before).toBe(SECRET_MASK);
  expect(masked?.after).toBe(SECRET_MASK);
  expect(formatFieldDiff(masked!)).toBe(`${SECRET_MASK} → ${SECRET_MASK}`);
  const shown = JSON.stringify(diff);
  expect(shown).not.toContain(oldSecret);
  expect(shown).not.toContain(nextSecret);
});

test("batches split per table, inserts omit id, and numbers follow the engine", () => {
  const state = base([
    patch("deals", "deal-1", 1, { amount: { t: "decimal", v: "1.50", kind: "number" }, count: { t: "decimal", v: "12", kind: "int64" } }),
    {
      key: pendingKey("orders", "local-1"),
      seq: 2,
      table: "orders",
      id: "local-1",
      op: "insert",
      tenantId: "acme",
      fields: { title: str("new") },
      maskedFields: [],
    },
    patch("deals", "deal-2", 3, {}, ["note"]),
    {
      key: pendingKey("deals", "deal-3"),
      seq: 4,
      table: "deals",
      id: "deal-3",
      op: "delete",
      expectedVersion: 3,
      maskedFields: [],
    },
    {
      key: pendingKey("deals", "deal-4"),
      seq: 5,
      table: "deals",
      id: "deal-4",
      op: "delete",
      maskedFields: [],
    },
    {
      key: pendingKey("deals", "deal-5"),
      seq: 6,
      table: "deals",
      id: "deal-5",
      op: "replace",
      expectedVersion: 2,
      document: { title: "reemplazo" },
      maskedFields: [],
    },
  ]);
  const result = toWriteBatch(state);
  expect(result.ok).toBe(true);
  if (!result.ok) return;
  expect(result.batches.map((batch) => batch.table)).toEqual(["deals", "orders"]);
  const deals = result.batches[0]?.request.ops ?? [];
  expect(deals.map((op) => op.op)).toEqual(["patch", "patch", "delete", "delete", "replace"]);
  const first = deals[0];
  if (first?.op !== "patch") throw new Error("expected patch");
  expect(first.set).toEqual({ amount: 1.5, count: 12 });
  expect(first.expectedVersion).toBe(7);
  const cleared = deals[1];
  if (cleared?.op !== "patch") throw new Error("expected unset patch");
  expect(cleared.unset).toEqual(["note"]);
  expect(cleared.set).toBeUndefined();
  const gone = deals[2];
  const missing = deals[3];
  if (gone?.op !== "delete" || missing?.op !== "delete") throw new Error("expected deletes");
  expect(gone.expectedVersion).toBe(3);
  expect(missing).not.toHaveProperty("expectedVersion");
  const replaced = deals[4];
  if (replaced?.op !== "replace") throw new Error("expected replace");
  expect(replaced.document).toEqual({ title: "reemplazo" });
  expect(replaced.document).not.toHaveProperty("id");
  const orders = result.batches[1]?.request.ops[0];
  if (orders?.op !== "insert") throw new Error("expected insert");
  expect(orders.document).toEqual({ tenantId: "acme", title: "new" });
  expect(orders.document).not.toHaveProperty("id");
  expect(orders).not.toHaveProperty("id");
});

test("a patch is not sent as replace, and a bad int64 fails the whole batch", () => {
  const ok = toWriteBatch(base([patch("deals", "deal-1", 1, { title: str("b") })]));
  expect(ok.ok).toBe(true);
  if (!ok.ok) return;
  expect(ok.batches[0]?.request.ops[0]?.op).toBe("patch");
  const huge = toWriteBatch(
    base([patch("deals", "deal-1", 1, { count: { t: "decimal", v: "9007199254740993", kind: "int64" } })]),
  );
  expect(huge).toMatchObject({ ok: false, code: "invalid_number", messageKey: "write.int64Invalid" });
  const fraction = toWriteBatch(base([patch("deals", "deal-1", 1, { count: { t: "decimal", v: "1.5", kind: "int64" } })]));
  expect(fraction).toMatchObject({ ok: false, code: "invalid_number" });
});

test("500 ops in one table are sent, and 501 fails with no partial batch", () => {
  const entries: PendingEntry[] = Array.from({ length: 500 }, (_, index) => ({
    key: pendingKey("deals", `id-${index}`),
    seq: index + 1,
    table: "deals",
    id: `id-${index}`,
    op: "delete" as const,
    maskedFields: [],
  }));
  const ok = toWriteBatch(base(entries));
  expect(ok.ok).toBe(true);
  if (!ok.ok) return;
  expect(ok.batches[0]?.request.ops).toHaveLength(500);
  const extra: PendingEntry = {
    key: pendingKey("orders", "order-1"),
    seq: 501,
    table: "orders",
    id: "order-1",
    op: "delete",
    maskedFields: [],
  };
  const over = toWriteBatch(base([...entries, { ...entries[0]!, key: pendingKey("deals", "id-500"), id: "id-500", seq: 502 }, extra]));
  expect(over).toMatchObject({ ok: false, code: "too_many_ops", messageKey: "write.tooMany" });
  expect(over).not.toHaveProperty("batches");
});

test("replace on a vector table is refused, and a huge body is refused", () => {
  const replaceEntry: PendingEntry = {
    key: pendingKey("deals", "deal-1"),
    seq: 1,
    table: "deals",
    id: "deal-1",
    op: "replace",
    expectedVersion: 2,
    document: { title: "b" },
    maskedFields: [],
  };
  expect(toWriteBatch(base([replaceEntry]), { vectorTables: ["deals"] })).toMatchObject({
    ok: false,
    code: "vector_replace",
    messageKey: "write.vectorReplace",
  });
  const huge: PendingEntry = {
    ...replaceEntry,
    document: { title: "x".repeat(1_200_000) },
  };
  expect(toWriteBatch(base([huge]))).toMatchObject({ ok: false, code: "body_too_large" });
});
