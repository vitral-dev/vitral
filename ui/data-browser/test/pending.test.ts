import { expect, test } from "bun:test";
import {
  DELETE_BEFORE_LIMIT,
  INT64_ABS_MAX,
  canonicalDecimal,
  diffPending,
  emptyPending,
  formatFieldDiff,
  pendingKey,
  reducePending,
  toWriteBatch,
  wireNumber,
  type EditScalar,
  type HydratedDocument,
  type PendingState,
  type RowCtx,
  type TableCapabilities,
  type WriteColumn,
} from "../src/core";
import { SECRET_MASK } from "../src/core/mask";

const columns: WriteColumn[] = [
  { name: "id", kind: "system", optional: false, system: true },
  { name: "tenantId", kind: "system", optional: false, system: true },
  { name: "title", kind: "string", optional: false },
  { name: "amount", kind: "number", optional: false },
  { name: "count", kind: "int64", optional: true },
  { name: "open", kind: "boolean", optional: false },
  { name: "note", kind: "string", optional: true },
  { name: "apiKey", kind: "string", optional: true },
  { name: "meta", kind: "object", optional: true },
  { name: "_doc", kind: "system", optional: false, system: true },
];

function caps(name: string, extra: Partial<TableCapabilities> = {}): TableCapabilities {
  return { name, canRead: true, canEdit: true, canInsert: true, canDelete: true, ...extra };
}

function ctx(extra: Partial<RowCtx> = {}, capabilities = caps("deals")): RowCtx {
  return { columns, ...extra, capabilities: extra.capabilities ?? capabilities };
}

function str(value: string): EditScalar {
  return { t: "string", v: value };
}

function num(value: string, kind: "number" | "int64" = "number"): EditScalar {
  return { t: "decimal", v: value, kind };
}

function go(state: PendingState, action: Parameters<typeof reducePending>[1]): PendingState {
  const result = reducePending(state, action);
  expect(result.refusal).toBeUndefined();
  expect(result.changed || action.type === "hydrate").toBe(true);
  return result.state;
}

function hydrate(
  state: PendingState,
  values: Record<string, unknown>,
  extra: { id?: string; version?: number; revealed?: string[]; typeMismatch?: string[] } = {},
): PendingState {
  const result = reducePending(state, {
    type: "hydrate",
    input: {
      table: "deals",
      id: extra.id ?? "deal-1",
      version: extra.version ?? 3,
      values,
      revealed: extra.revealed,
      typeMismatch: extra.typeMismatch,
    },
  });
  expect(result.changed).toBe(false);
  expect(result.refusal).toBeUndefined();
  return result.state;
}

function doc(state: PendingState, id = "deal-1"): HydratedDocument {
  const found = state.hydrated[pendingKey("deals", id)];
  if (!found) throw new Error(`missing hydration ${id}`);
  return found;
}

test("decimal text becomes a JSON number inside the engine cap", () => {
  expect(INT64_ABS_MAX).toBe(9_007_199_254_740_991);
  expect(canonicalDecimal("1e-2")).toBe("0.01");
  expect(canonicalDecimal("1.50")).toBe("1.5");
  expect(canonicalDecimal("1e2")).toBe("100");
  expect(canonicalDecimal("1.2300e-1")).toBe("0.123");
  expect(canonicalDecimal("-0")).toBe("0");
  expect(canonicalDecimal("9007199254740993")).toBe("9007199254740993");
  expect(wireNumber("9007199254740991", "int64")).toBe(9007199254740991);
  expect(wireNumber("9007199254740993", "int64")).toBeNull();
  expect(wireNumber("1.5", "int64")).toBeNull();
  expect(wireNumber("1.50", "number")).toBe(1.5);
  expect(wireNumber("1e2", "number")).toBe(100);
  expect(wireNumber("9007199254740993", "number")).toBeNull();
  expect(wireNumber("nope", "number")).toBeNull();
});

test("an edit waits for hydration, and hydration survives undo", () => {
  const bare = reducePending(emptyPending(), { type: "setField", ctx: ctx(), id: "deal-1", field: "title", value: str("b") });
  expect(bare.changed).toBe(false);
  expect(bare.refusal).toMatchObject({ code: "needs_hydration", messageKey: "write.hydrateFirst" });
  const missing = reducePending(emptyPending(), {
    type: "hydrate",
    input: { table: "deals", id: "deal-1", version: undefined, values: { title: "a" } },
  });
  expect(missing.refusal?.code).toBe("missing_version");
  let state = hydrate(emptyPending(), { title: "a", amount: 10 });
  expect(state.undo).toHaveLength(0);
  expect(doc(state).version).toBe(3);
  expect(doc(state).values.amount).toBe("10");
  state = go(state, { type: "setField", ctx: ctx(), id: "deal-1", field: "title", value: str("b") });
  state = go(state, { type: "undo" });
  expect(state.entries).toHaveLength(0);
  expect(doc(state).version).toBe(3);
  state = go(state, { type: "setField", ctx: ctx(), id: "deal-1", field: "title", value: str("c") });
  expect(state.entries[0]).toMatchObject({ op: "patch", expectedVersion: 3 });
});

test("equal edits collapse, and undo, redo, and discard stay on the tray", () => {
  let state = hydrate(emptyPending(), { title: "a", amount: 10, note: "n" });
  const same = reducePending(state, { type: "setField", ctx: ctx(), id: "deal-1", field: "title", value: str("a") });
  expect(same.changed).toBe(false);
  expect(same.state.entries).toHaveLength(0);
  expect(same.state.undo).toHaveLength(0);
  const rounded = reducePending(state, { type: "setField", ctx: ctx(), id: "deal-1", field: "amount", value: num("10.0") });
  expect(rounded.changed).toBe(false);
  state = go(state, { type: "setField", ctx: ctx(), id: "deal-1", field: "title", value: str("b") });
  expect(state.entries).toHaveLength(1);
  state = go(state, { type: "setField", ctx: ctx(), id: "deal-1", field: "title", value: str("a") });
  expect(state.entries).toHaveLength(0);
  state = go(state, { type: "undo" });
  expect(state.entries[0]).toMatchObject({ op: "patch" });
  state = go(state, { type: "redo" });
  expect(state.entries).toHaveLength(0);
  state = go(state, { type: "undo" });
  state = go(state, { type: "unsetField", ctx: ctx(), id: "deal-1", field: "note" });
  const patch = state.entries[0];
  if (patch?.op !== "patch") throw new Error("expected patch");
  expect(patch.unset).toEqual(["note"]);
  state = go(state, { type: "discard" });
  expect(state.entries).toHaveLength(0);
  state = go(state, { type: "undo" });
  expect(state.entries).toHaveLength(1);
  state = go(state, { type: "setField", ctx: ctx(), id: "deal-1", field: "title", value: str("z") });
  const blocked = reducePending(state, { type: "redo" });
  expect(blocked.refusal?.code).toBe("nothing_to_redo");
});

test("id, tenantId, system fields, and unknown fields are refused", () => {
  const state = hydrate(emptyPending(), { title: "a" });
  for (const field of ["id", "tenantId"] as const) {
    const result = reducePending(state, { type: "setField", ctx: ctx(), id: "deal-1", field, value: str("x") });
    expect(result.changed).toBe(false);
    expect(result.refusal).toMatchObject({ code: "immutable", messageKey: "write.immutable", field });
  }
  const system = reducePending(state, { type: "setField", ctx: ctx(), id: "deal-1", field: "_doc", value: str("x") });
  expect(system.refusal?.code).toBe("system");
  const unknown = reducePending(state, { type: "setField", ctx: ctx(), id: "deal-1", field: "missing", value: str("x") });
  expect(unknown.refusal).toMatchObject({ code: "unknown_field", messageKey: "write.unknownField" });
  expect(state.entries).toHaveLength(0);
});

test("a type mismatch is recorded and does not block the edit", () => {
  let state = hydrate(emptyPending(), { title: "a" }, { typeMismatch: ["title"] });
  expect(doc(state).typeMismatch).toEqual(["title"]);
  state = go(state, { type: "setField", ctx: ctx(), id: "deal-1", field: "title", value: str("b") });
  expect(state.entries).toHaveLength(1);
});

test("a masked field is replaced without keeping or showing the previous secret", () => {
  const oldSecret = "raw-secret-OLD-991";
  const nextSecret = "raw-secret-NEW-992";
  let state = hydrate(emptyPending(), { title: "a", apiKey: oldSecret });
  expect(JSON.stringify(doc(state))).not.toContain(oldSecret);
  expect(doc(state).masked).toContain("apiKey");
  state = go(state, { type: "setField", ctx: ctx(), id: "deal-1", field: "apiKey", value: str(nextSecret) });
  const entry = state.entries[0];
  if (entry?.op !== "patch") throw new Error("expected patch");
  expect(entry.set.apiKey).toEqual(str(nextSecret));
  expect(entry.maskedFields).toContain("apiKey");
  const diff = diffPending(state);
  const field = diff[0]?.fields.find((item) => item.field === "apiKey");
  expect(field).toEqual({ field: "apiKey", before: SECRET_MASK, after: SECRET_MASK, masked: true, unset: false });
  expect(formatFieldDiff(field!)).toBe(`${SECRET_MASK} → ${SECRET_MASK}`);
  const shown = JSON.stringify(diff);
  expect(shown).not.toContain(oldSecret);
  expect(shown).not.toContain(nextSecret);
  const batch = toWriteBatch(state);
  expect(batch.ok).toBe(true);
  const wire = JSON.stringify(batch);
  expect(wire).toContain(nextSecret);
  expect(wire).not.toContain(oldSecret);
  const blocked = reducePending(state, { type: "replaceDocument", ctx: ctx(), id: "deal-1", text: '{"title":"b"}' });
  expect(blocked.refusal).toMatchObject({ code: "reveal_required", messageKey: "write.revealJson" });
});

test("a revealed secret stays in memory and still does not appear in the diff", () => {
  const secret = "raw-secret-REVEALED-77";
  let state = hydrate(emptyPending(), { title: "a", apiKey: secret }, { revealed: ["apiKey"] });
  expect(doc(state).values.apiKey).toBe(secret);
  state = go(state, { type: "replaceDocument", ctx: ctx(), id: "deal-1", text: '{"title":"b","apiKey":"raw-secret-TYPED-78"}' });
  const shown = JSON.stringify(diffPending(state));
  expect(shown).not.toContain(secret);
  expect(shown).not.toContain("raw-secret-TYPED-78");
  expect(shown).toContain(SECRET_MASK);
});

test("vectors are not editable and replace is refused when the table has one", () => {
  const vectorColumns: WriteColumn[] = [...columns, { name: "embedding", kind: "array", optional: true, vector: true }];
  const vectorCtx = ctx({ columns: vectorColumns, hasVectorIndex: true });
  let state = hydrate(emptyPending(), { title: "a", embedding: [0.1, 0.2] });
  expect(doc(state).vectors).toContain("embedding");
  const field = reducePending(state, { type: "setField", ctx: vectorCtx, id: "deal-1", field: "embedding", value: str("1,2") });
  expect(field.refusal).toMatchObject({ code: "vector", messageKey: "write.vector" });
  const replaced = reducePending(state, { type: "replaceDocument", ctx: vectorCtx, id: "deal-1", text: '{"title":"b"}' });
  expect(replaced.refusal?.code).toBe("vector_replace");
  state = go(state, { type: "setField", ctx: vectorCtx, id: "deal-1", field: "title", value: str("b") });
  const batch = toWriteBatch(state, { vectorTables: ["deals"] });
  expect(batch.ok).toBe(true);
  if (!batch.ok) return;
  expect(batch.batches[0]?.request.ops[0]).toMatchObject({ op: "patch" });
});

test("undeclared tables accept delete only, and protected tables accept nothing", () => {
  const undeclared = ctx({}, caps("legacy_logs", { canEdit: false, canInsert: false, canDelete: true, reason: "undeclared" }));
  const state = emptyPending();
  const edit = reducePending(state, { type: "setField", ctx: undeclared, id: "row-1", field: "title", value: str("b") });
  expect(edit.refusal).toMatchObject({ code: "undeclared", messageKey: "table.undeclared" });
  const deleted = reducePending(state, { type: "delete", ctx: undeclared, ids: ["row-1"] });
  expect(deleted.changed).toBe(true);
  expect(deleted.state.entries[0]).toMatchObject({ op: "delete", id: "row-1" });
  expect(deleted.state.entries[0]).not.toHaveProperty("expectedVersion");
  const protectedCtx = ctx({}, caps("members", { canEdit: false, canInsert: false, canDelete: false, reason: "protected" }));
  const refused = reducePending(state, { type: "delete", ctx: protectedCtx, ids: ["row-1"] });
  expect(refused.refusal?.code).toBe("protected");
  expect(refused.state.entries).toHaveLength(0);
});

test("delete is all or nothing, keeps a version when hydrated, and drops bodies above 25", () => {
  let state = hydrate(emptyPending(), { title: "a" }, { id: "a", version: 4 });
  state = hydrate(state, { title: "b" }, { id: "b", version: 5 });
  const two = reducePending(state, { type: "delete", ctx: ctx(), ids: ["a", "b", "a"] });
  expect(two.changed).toBe(true);
  expect(two.state.entries.map((entry) => entry.id)).toEqual(["a", "b"]);
  const first = two.state.entries[0];
  const second = two.state.entries[1];
  if (first?.op !== "delete" || second?.op !== "delete") throw new Error("expected deletes");
  expect(first.expectedVersion).toBe(4);
  expect(first.before?.id).toBe("a");
  expect(second.expectedVersion).toBe(5);
  const manyIds = ["a", "b", ...Array.from({ length: 24 }, (_, index) => `extra-${index}`)];
  expect(manyIds).toHaveLength(26);
  const many = reducePending(state, { type: "delete", ctx: ctx(), ids: manyIds });
  expect(many.changed).toBe(true);
  const kept = many.state.entries.find((entry) => entry.id === "a");
  if (kept?.op !== "delete") throw new Error("expected delete");
  expect(kept.expectedVersion).toBe(4);
  expect(kept.before).toBeUndefined();
  expect(DELETE_BEFORE_LIMIT).toBe(25);
  const tooMany = reducePending(state, {
    type: "delete",
    ctx: ctx(),
    ids: Array.from({ length: 501 }, (_, index) => `row-${index}`),
  });
  expect(tooMany.changed).toBe(false);
  expect(tooMany.refusal).toMatchObject({ code: "too_many", messageKey: "write.tooMany" });
  expect(tooMany.state.entries).toHaveLength(0);
});

test("insert has a tenant and no id, and duplicate omits id, tenant, secrets, and vectors", () => {
  const secret = "raw-secret-DUP-55";
  let state = hydrate(emptyPending(), {
    id: "deal-1",
    tenantId: "acme",
    title: "a",
    apiKey: secret,
    embedding: [1, 2, 3],
  });
  const inserted = reducePending(state, {
    type: "insert",
    ctx: ctx(),
    clientId: "local-1",
    tenantId: "acme",
    fields: { title: str("new"), id: str("nope") },
  });
  expect(inserted.refusal).toMatchObject({ code: "immutable", field: "id" });
  state = go(state, { type: "insert", ctx: ctx(), clientId: "local-1", tenantId: "acme", fields: { title: str("new") } });
  const insert = state.entries.find((entry) => entry.op === "insert");
  if (insert?.op !== "insert") throw new Error("expected insert");
  expect(insert.tenantId).toBe("acme");
  expect(insert.fields.title).toEqual(str("new"));
  expect(insert.fields).not.toHaveProperty("id");
  const batch = toWriteBatch(state);
  expect(batch.ok).toBe(true);
  if (!batch.ok) return;
  const op = batch.batches[0]?.request.ops.find((item) => item.op === "insert");
  if (op?.op !== "insert") throw new Error("expected insert op");
  expect(op.document.tenantId).toBe("acme");
  expect(op.document).not.toHaveProperty("id");
  state = go(state, { type: "duplicate", ctx: ctx(), sourceId: "deal-1", clientId: "local-2", tenantId: "other" });
  const copy = state.entries.find((entry) => entry.id === "local-2");
  if (copy?.op !== "insert") throw new Error("expected duplicate");
  expect(copy.tenantId).toBe("other");
  expect(copy.duplicatedFrom).toBe("deal-1");
  expect(copy.fields.title).toEqual({ t: "string", v: "a" });
  expect(copy.fields).not.toHaveProperty("id");
  expect(copy.fields).not.toHaveProperty("tenantId");
  expect(copy.fields).not.toHaveProperty("apiKey");
  expect(copy.fields).not.toHaveProperty("embedding");
  expect(JSON.stringify(copy)).not.toContain(secret);
  const removed = reducePending(state, { type: "delete", ctx: ctx(), ids: ["local-2"] });
  expect(removed.state.entries.find((entry) => entry.id === "local-2")).toBeUndefined();
  expect(removed.state.entries.some((entry) => entry.op === "delete" && entry.id === "local-2")).toBe(false);
});

test("a later hydrate does not move expectedVersion, and reapply waits for that version", () => {
  let state = hydrate(emptyPending(), { title: "a" }, { version: 3 });
  state = go(state, { type: "setField", ctx: ctx(), id: "deal-1", field: "title", value: str("b") });
  const early = reducePending(state, { type: "reapply", table: "deals", id: "deal-1", expectedVersion: 9 });
  expect(early.changed).toBe(false);
  expect(early.refusal).toMatchObject({ code: "needs_hydration", messageKey: "write.hydrateFirst" });
  expect(early.state.entries[0]).toMatchObject({ expectedVersion: 3 });
  state = hydrate(state, { title: "theirs" }, { version: 9 });
  expect(state.entries[0]).toMatchObject({ expectedVersion: 3 });
  expect(doc(state).version).toBe(9);
  const wrong = reducePending(state, { type: "reapply", table: "deals", id: "deal-1", expectedVersion: 10 });
  expect(wrong.changed).toBe(false);
  expect(wrong.refusal).toMatchObject({ code: "needs_hydration", messageKey: "write.hydrateFirst" });
  expect(wrong.state.entries[0]).toMatchObject({ expectedVersion: 3 });
  state = go(state, { type: "reapply", table: "deals", id: "deal-1", expectedVersion: 9 });
  expect(state.entries[0]).toMatchObject({ expectedVersion: 9 });
});

const nestedColumns: WriteColumn[] = [
  ...columns,
  { name: "contacts", kind: "array", optional: true },
  { name: "credentials", kind: "object", optional: true },
];

const nestedEmail = "j\u2022\u2022\u2022@d\u2022\u2022\u2022.com";
const nestedSecret = "nested-secret-SHOULD-NOT-COPY";

function nestedValues(): Record<string, unknown> {
  return {
    title: "a",
    contacts: [nestedEmail],
    credentials: { password: nestedSecret },
  };
}

test("nested masked emails and secret keys are not written back", () => {
  const nestedCtx = ctx({ columns: nestedColumns });
  let state = hydrate(emptyPending(), nestedValues());
  expect(doc(state).masked).toEqual(expect.arrayContaining(["contacts", "credentials"]));
  expect(doc(state).values).not.toHaveProperty("contacts");
  expect(doc(state).values).not.toHaveProperty("credentials");
  expect(JSON.stringify(doc(state).values)).not.toContain(nestedEmail);
  expect(JSON.stringify(doc(state).values)).not.toContain(nestedSecret);
  expect(JSON.stringify(doc(state).values)).not.toContain("\u2022");

  const emailOnly = hydrate(emptyPending(), { title: "a", contacts: [nestedEmail] });
  expect(doc(emailOnly).masked).toContain("contacts");
  expect(doc(emailOnly).values).not.toHaveProperty("contacts");
  const replacedEmail = reducePending(emailOnly, {
    type: "replaceDocument",
    ctx: nestedCtx,
    id: "deal-1",
    text: JSON.stringify({ title: "b", contacts: [nestedEmail] }),
  });
  expect(replacedEmail.changed).toBe(false);
  expect(replacedEmail.refusal).toMatchObject({ code: "reveal_required", messageKey: "write.revealJson" });
  expect(replacedEmail.state.entries).toHaveLength(0);

  const secretOnly = hydrate(emptyPending(), { title: "a", credentials: { password: nestedSecret } });
  expect(doc(secretOnly).masked).toContain("credentials");
  expect(doc(secretOnly).values).not.toHaveProperty("credentials");
  const replacedSecret = reducePending(secretOnly, {
    type: "replaceDocument",
    ctx: nestedCtx,
    id: "deal-1",
    text: JSON.stringify({ title: "b", credentials: { password: SECRET_MASK } }),
  });
  expect(replacedSecret.changed).toBe(false);
  expect(replacedSecret.refusal).toMatchObject({ code: "reveal_required", messageKey: "write.revealJson" });

  const replaced = reducePending(state, {
    type: "replaceDocument",
    ctx: nestedCtx,
    id: "deal-1",
    text: JSON.stringify({ title: "b", contacts: [nestedEmail], credentials: { password: SECRET_MASK } }),
  });
  expect(replaced.changed).toBe(false);
  expect(replaced.refusal).toMatchObject({ code: "reveal_required", messageKey: "write.revealJson" });
  expect(replaced.state.entries).toHaveLength(0);

  state = go(state, { type: "duplicate", ctx: nestedCtx, sourceId: "deal-1", clientId: "local-nest", tenantId: "acme" });
  const copy = state.entries.find((entry) => entry.id === "local-nest");
  if (copy?.op !== "insert") throw new Error("expected duplicate");
  expect(copy.fields.title).toEqual(str("a"));
  expect(copy.fields).not.toHaveProperty("contacts");
  expect(copy.fields).not.toHaveProperty("credentials");
  const batch = toWriteBatch(state);
  const wire = JSON.stringify(batch);
  expect(wire).not.toContain(nestedEmail);
  expect(wire).not.toContain(nestedSecret);
  expect(wire).not.toContain("\u2022");

  const revealed = hydrate(emptyPending(), nestedValues(), { revealed: ["contacts", "credentials"] });
  expect(doc(revealed).values.contacts).toEqual([nestedEmail]);
  expect(doc(revealed).revealed).toEqual(expect.arrayContaining(["contacts", "credentials"]));
  const allowed = reducePending(revealed, {
    type: "replaceDocument",
    ctx: nestedCtx,
    id: "deal-1",
    text: '{"title":"b"}',
  });
  expect(allowed.refusal).toBeUndefined();
  expect(allowed.changed).toBe(true);
  const copied = go(revealed, {
    type: "duplicate",
    ctx: nestedCtx,
    sourceId: "deal-1",
    clientId: "local-revealed",
    tenantId: "acme",
  });
  const shown = JSON.stringify(diffPending(copied));
  expect(shown).not.toContain(nestedEmail);
  expect(shown).not.toContain(nestedSecret);
  expect(shown).toContain(SECRET_MASK);
});

test("a stored string and a stored number are not the same edit", () => {
  const asString = hydrate(emptyPending(), { title: "a", count: "5" });
  expect(doc(asString).decimals.count).toBeUndefined();
  expect(doc(asString).values.count).toBe("5");
  const toNumber = reducePending(asString, {
    type: "setField",
    ctx: ctx(),
    id: "deal-1",
    field: "count",
    value: num("5", "int64"),
  });
  expect(toNumber.changed).toBe(true);
  const countPatch = toNumber.state.entries[0];
  if (countPatch?.op !== "patch") throw new Error("expected patch");
  expect(countPatch.set.count).toEqual(num("5", "int64"));
  const countBatch = toWriteBatch(toNumber.state);
  expect(countBatch.ok).toBe(true);
  if (!countBatch.ok) return;
  const countOp = countBatch.batches[0]?.request.ops[0];
  if (countOp?.op !== "patch") throw new Error("expected patch op");
  expect(countOp.set?.count).toBe(5);

  const catalogKind = reducePending(emptyPending(), {
    type: "hydrate",
    input: {
      table: "deals",
      id: "deal-1",
      version: 3,
      values: { title: "a", count: "5" },
      decimalKinds: { count: "int64" },
    },
  }).state;
  expect(doc(catalogKind).decimals.count).toBeUndefined();
  const stillDifferent = reducePending(catalogKind, {
    type: "setField",
    ctx: ctx(),
    id: "deal-1",
    field: "count",
    value: num("5", "int64"),
  });
  expect(stillDifferent.changed).toBe(true);

  const asNumber = hydrate(emptyPending(), { title: "a", note: 5 });
  expect(doc(asNumber).decimals.note).toBe("5");
  expect(doc(asNumber).values.note).toBe("5");
  const toString = reducePending(asNumber, { type: "setField", ctx: ctx(), id: "deal-1", field: "note", value: str("5") });
  expect(toString.changed).toBe(true);
  const notePatch = toString.state.entries[0];
  if (notePatch?.op !== "patch") throw new Error("expected patch");
  expect(notePatch.set.note).toEqual(str("5"));
  const noteBatch = toWriteBatch(toString.state);
  expect(noteBatch.ok).toBe(true);
  if (!noteBatch.ok) return;
  const noteOp = noteBatch.batches[0]?.request.ops[0];
  if (noteOp?.op !== "patch") throw new Error("expected patch op");
  expect(noteOp.set?.note).toBe("5");

  const sameString = reducePending(hydrate(emptyPending(), { title: "a", note: "5" }), {
    type: "setField",
    ctx: ctx(),
    id: "deal-1",
    field: "note",
    value: str("5"),
  });
  expect(sameString.changed).toBe(false);
  const sameNumber = reducePending(hydrate(emptyPending(), { title: "a", count: 5 }), {
    type: "setField",
    ctx: ctx(),
    id: "deal-1",
    field: "count",
    value: num("5", "int64"),
  });
  expect(sameNumber.changed).toBe(false);
});

test("unset on a pending insert follows the insert policy", () => {
  const state = go(emptyPending(), {
    type: "insert",
    ctx: ctx(),
    clientId: "local-1",
    tenantId: "acme",
    fields: { title: str("a"), note: str("n") },
  });
  const cleared = reducePending(state, { type: "unsetField", ctx: ctx(), id: "local-1", field: "note" });
  expect(cleared.changed).toBe(true);
  const open = cleared.state.entries[0];
  if (open?.op !== "insert") throw new Error("expected insert");
  expect(open.fields.note).toBeUndefined();
  expect(open.fields.title).toEqual(str("a"));
  const locked = ctx({}, caps("deals", { canInsert: false, canEdit: true, reason: "protected" }));
  const result = reducePending(state, { type: "unsetField", ctx: locked, id: "local-1", field: "note" });
  expect(result.changed).toBe(false);
  expect(result.refusal).toMatchObject({ code: "protected", messageKey: "table.protectedReason" });
  const entry = result.state.entries[0];
  if (entry?.op !== "insert") throw new Error("expected insert");
  expect(entry.fields.note).toEqual(str("n"));
});

test("replace and delete block a field edit until they are discarded", () => {
  let state = hydrate(emptyPending(), { title: "a" });
  state = go(state, { type: "replaceDocument", ctx: ctx(), id: "deal-1", text: '{"title":"b"}' });
  const duringReplace = reducePending(state, { type: "setField", ctx: ctx(), id: "deal-1", field: "title", value: str("c") });
  expect(duringReplace.refusal?.code).toBe("pending_replace");
  state = go(state, { type: "delete", ctx: ctx(), ids: ["deal-1"] });
  expect(state.entries[0]?.op).toBe("delete");
  const duringDelete = reducePending(state, { type: "setField", ctx: ctx(), id: "deal-1", field: "title", value: str("c") });
  expect(duringDelete.refusal?.code).toBe("pending_delete");
});
