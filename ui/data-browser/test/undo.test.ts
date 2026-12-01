import { readFileSync } from "node:fs";
import { join } from "node:path";
import { expect, test } from "bun:test";
import {
  DELETE_UNDO_MAX,
  ENGINE_ACCEPTS_INSERT_ID,
  dropUndo,
  emptyUndoSession,
  hydrateDocument,
  parseWriteRequest,
  peekUndo,
  planUndo,
  rememberWrites,
  type AppliedWrite,
  type HydratedDocument,
  type WriteOp,
} from "../src/core";
import { SECRET_MASK } from "../src/core/mask";

const root = join(import.meta.dir, "../src/core");

function before(values: Record<string, unknown>, extra: Partial<HydratedDocument> = {}): HydratedDocument {
  return {
    table: "deals",
    id: "deal-1",
    version: 7,
    values,
    decimals: {},
    decimalKinds: {},
    masked: [],
    revealed: [],
    typeMismatch: [],
    vectors: [],
    ...extra,
  };
}

function applied(ops: WriteOp[], results: AppliedWrite["results"], prior: HydratedDocument | undefined, auditId = "audit-9"): AppliedWrite {
  return {
    applyId: "apply-1",
    table: "deals",
    ops,
    results,
    auditId,
    before: prior ? { [prior.id]: prior } : {},
  };
}

test("the engine rejects an insert id, so delete undo stays off", () => {
  expect(ENGINE_ACCEPTS_INSERT_ID).toBe(false);
  expect(DELETE_UNDO_MAX).toBe(25);
  const one = planUndo([
    applied([{ op: "delete", id: "deal-1", expectedVersion: 3 }], [{ id: "deal-1", version: 3 }], before({ title: "a" })),
  ]);
  expect(one.enabled).toBe(false);
  expect(one.reason).toBe("deletes_only");
  expect(one.batches).toEqual([]);
  expect(one.skippedDeletes).toEqual([{ table: "deals", id: "deal-1", reason: "insert_rejects_id" }]);
  expect(JSON.stringify(one)).not.toContain('"op":"insert"');

  const hydrated = Array.from({ length: 25 }, (_, index) => ({
    op: "delete" as const,
    id: `id-${index}`,
  }));
  const prior: Record<string, HydratedDocument> = {};
  for (const op of hydrated) prior[op.id] = before({ title: "a" }, { id: op.id });
  const twentyFive = planUndo([
    {
      applyId: "apply-25",
      table: "deals",
      ops: hydrated,
      results: hydrated.map((op) => ({ id: op.id, version: 2 })),
      auditId: "audit-25",
      before: prior,
    },
  ]);
  expect(twentyFive.skippedDeletes.every((item) => item.reason === "insert_rejects_id")).toBe(true);

  const twentySix = planUndo([
    {
      applyId: "apply-26",
      table: "deals",
      ops: [...hydrated, { op: "delete", id: "id-25" }],
      results: [],
      auditId: "audit-26",
      before: { "id-0": before({ title: "a" }, { id: "id-0" }) },
    },
  ]);
  expect(twentySix.skippedDeletes.every((item) => item.reason === "too_many_deletes")).toBe(true);
  expect(twentySix.enabled).toBe(false);

  const missing = planUndo([applied([{ op: "delete", id: "deal-1" }], [{ id: "deal-1", version: 1 }], undefined)]);
  expect(missing.skippedDeletes[0]?.reason).toBe("not_hydrated");
});

test("patch and insert undo use the version the write returned", () => {
  const doc = before(
    { title: "a", note: "n", amount: "1.5" },
    { decimals: { amount: "1.5" }, decimalKinds: { amount: "number" } },
  );
  const patch = planUndo([
    applied(
      [{ op: "patch", id: "deal-1", expectedVersion: 7, set: { title: "b", extra: "x" }, unset: ["note"] }],
      [{ id: "deal-1", version: 8 }],
      doc,
    ),
  ]);
  expect(patch.enabled).toBe(true);
  expect(patch.batches[0]?.undoOf).toBe("audit-9");
  const request = patch.batches[0]?.request;
  expect(JSON.stringify(request)).not.toContain("undoOf");
  expect(JSON.stringify(request)).not.toContain("audit-9");
  expect(parseWriteRequest(request)).not.toBeNull();
  const op = request?.ops[0];
  if (op?.op !== "patch") throw new Error("expected patch");
  expect(op.expectedVersion).toBe(8);
  expect(op.set).toEqual({ title: "a", note: "n" });
  expect(op.unset).toEqual(["extra"]);
  expect(op.set).not.toHaveProperty("amount");

  const amount = planUndo([
    applied(
      [{ op: "patch", id: "deal-1", expectedVersion: 7, set: { amount: 9 } }],
      [{ id: "deal-1", version: 8 }],
      doc,
    ),
  ]);
  const restored = amount.batches[0]?.request.ops[0];
  if (restored?.op !== "patch") throw new Error("expected amount patch");
  expect(restored.set).toEqual({ amount: 1.5 });

  const created = planUndo([
    applied([{ op: "insert", document: { tenantId: "acme", title: "new" } }], [{ id: "01HNEW", version: 1 }], undefined, "audit-insert"),
  ]);
  expect(created.batches[0]?.undoOf).toBe("audit-insert");
  expect(created.batches[0]?.request.ops).toEqual([{ op: "delete", id: "01HNEW", expectedVersion: 1 }]);
  expect(JSON.stringify(created.batches[0]?.request)).not.toContain("audit-insert");
});

test("an unrevealed masked field is left unrestored, and replace undo sends the before document", () => {
  const secret = "raw-secret-UNDO-12";
  const doc = before({ title: "a" }, { masked: ["apiKey"], revealed: [] });
  const partial = planUndo([
    applied(
      [{ op: "patch", id: "deal-1", expectedVersion: 7, set: { title: "b", apiKey: secret } }],
      [{ id: "deal-1", version: 8 }],
      doc,
    ),
  ]);
  const op = partial.batches[0]?.request.ops[0];
  if (op?.op !== "patch") throw new Error("expected patch");
  expect(op.set).toEqual({ title: "a" });
  expect(op.set).not.toHaveProperty("apiKey");
  expect(JSON.stringify(op)).not.toContain(secret);
  expect(partial.unrestored).toEqual([{ table: "deals", id: "deal-1", fields: ["apiKey"] }]);

  const onlySecret = planUndo([
    applied([{ op: "patch", id: "deal-1", expectedVersion: 7, set: { apiKey: secret } }], [{ id: "deal-1", version: 8 }], doc),
  ]);
  expect(onlySecret.enabled).toBe(false);
  expect(onlySecret.reason).toBe("missing_before");
  expect(onlySecret.batches).toEqual([]);

  const replaced = planUndo([
    applied(
      [{ op: "replace", id: "deal-1", expectedVersion: 2, document: { title: "b" } }],
      [{ id: "deal-1", version: 3 }],
      before({ title: "a", tenantId: "acme" }, { version: 2 }),
    ),
  ]);
  const back = replaced.batches[0]?.request.ops[0];
  if (back?.op !== "replace") throw new Error("expected replace");
  expect(back.expectedVersion).toBe(3);
  expect(back.document).toEqual({ title: "a" });
  expect(back.document).not.toHaveProperty("tenantId");
  expect(back.document).not.toHaveProperty("id");

  const maskedReplace = planUndo([
    applied(
      [{ op: "replace", id: "deal-1", expectedVersion: 2, document: { title: "b" } }],
      [{ id: "deal-1", version: 3 }],
      before({ title: "a" }, { version: 2, masked: ["apiKey"] }),
    ),
  ]);
  expect(maskedReplace.enabled).toBe(false);
  expect(maskedReplace.unrestored[0]?.fields).toContain("apiKey");
});

test("undo does not write a nested mask back over the field", () => {
  const email = "j\u2022\u2022\u2022@d\u2022\u2022\u2022.com";
  const secret = "nested-secret-UNDO-12";
  const hydrated = hydrateDocument({
    table: "deals",
    id: "deal-1",
    version: 7,
    values: {
      title: "a",
      contacts: [email],
      credentials: { password: secret, name: "Ada" },
    },
  });
  if (!hydrated.ok) throw new Error("expected hydration");
  const doc = hydrated.document;
  expect(doc.masked).toEqual(expect.arrayContaining(["contacts", "credentials"]));
  expect(doc.values).not.toHaveProperty("contacts");
  expect(doc.values).not.toHaveProperty("credentials");

  const patch = planUndo([
    applied(
      [
        {
          op: "patch",
          id: "deal-1",
          expectedVersion: 7,
          set: { title: "b", contacts: [email], credentials: { password: SECRET_MASK } },
        },
      ],
      [{ id: "deal-1", version: 8 }],
      doc,
    ),
  ]);
  const op = patch.batches[0]?.request.ops[0];
  if (op?.op !== "patch") throw new Error("expected patch");
  expect(op.set).toEqual({ title: "a" });
  expect(op.set).not.toHaveProperty("contacts");
  expect(op.set).not.toHaveProperty("credentials");
  expect(JSON.stringify(op)).not.toContain(email);
  expect(JSON.stringify(op)).not.toContain(secret);
  expect(JSON.stringify(op)).not.toContain(SECRET_MASK);
  expect(patch.unrestored).toEqual([
    { table: "deals", id: "deal-1", fields: expect.arrayContaining(["contacts", "credentials"]) },
  ]);

  const replaced = planUndo([
    applied(
      [{ op: "replace", id: "deal-1", expectedVersion: 7, document: { title: "b" } }],
      [{ id: "deal-1", version: 8 }],
      doc,
    ),
  ]);
  expect(replaced.enabled).toBe(false);
  expect(replaced.batches).toEqual([]);
  expect(replaced.unrestored[0]?.fields).toEqual(expect.arrayContaining(["contacts", "credentials"]));
  expect(JSON.stringify(replaced)).not.toContain(email);
  expect(JSON.stringify(replaced)).not.toContain(secret);
});

test("undo does not restore a before from a different version", () => {
  const doc = before({ title: "a" }, { version: 7 });
  const stale = planUndo([
    applied(
      [{ op: "patch", id: "deal-1", expectedVersion: 10, set: { title: "b" } }],
      [{ id: "deal-1", version: 11 }],
      doc,
    ),
  ]);
  expect(stale.enabled).toBe(false);
  expect(stale.reason).toBe("missing_before");
  expect(stale.batches).toEqual([]);
  expect(stale.unrestored).toEqual([{ table: "deals", id: "deal-1", fields: ["*"] }]);
  expect(JSON.stringify(stale)).not.toContain('"title":"a"');

  const staleReplace = planUndo([
    applied(
      [{ op: "replace", id: "deal-1", expectedVersion: 10, document: { title: "b" } }],
      [{ id: "deal-1", version: 11 }],
      doc,
    ),
  ]);
  expect(staleReplace.enabled).toBe(false);
  expect(staleReplace.unrestored).toEqual([{ table: "deals", id: "deal-1", fields: ["*"] }]);
  expect(JSON.stringify(staleReplace.batches)).not.toContain("title");
});

test("undo restores a stored string even when the catalog kind is numeric", () => {
  const mismatched = before({ count: "5", title: "abc" }, { decimalKinds: { count: "int64", title: "number" } });
  const plan = planUndo([
    applied(
      [{ op: "patch", id: "deal-1", expectedVersion: 7, set: { count: 9, title: "z" } }],
      [{ id: "deal-1", version: 8 }],
      mismatched,
    ),
  ]);
  const op = plan.batches[0]?.request.ops[0];
  if (op?.op !== "patch") throw new Error("expected patch");
  expect(op.set).toEqual({ count: "5", title: "abc" });
  expect(plan.unrestored).toEqual([]);

  const storedNumber = before({ amount: "5" }, { decimals: { amount: "5" }, decimalKinds: { amount: "int64" } });
  const numeric = planUndo([
    applied(
      [{ op: "patch", id: "deal-1", expectedVersion: 7, set: { amount: "5" } }],
      [{ id: "deal-1", version: 8 }],
      storedNumber,
    ),
  ]);
  const restored = numeric.batches[0]?.request.ops[0];
  if (restored?.op !== "patch") throw new Error("expected patch");
  expect(restored.set).toEqual({ amount: 5 });
});

test("undo lives in the session object and the sources do not touch localStorage", () => {
  const write = applied(
    [{ op: "insert", document: { tenantId: "acme", title: "n" } }],
    [{ id: "01HNEW", version: 1 }],
    undefined,
  );
  let session = rememberWrites(emptyUndoSession(), [write]);
  expect(peekUndo(session).enabled).toBe(true);
  session = dropUndo(session);
  expect(peekUndo(session)).toMatchObject({ enabled: false, reason: "nothing" });
  for (const name of ["undo.ts", "pending.ts", "diff.ts", "write-adapter.ts", "form.ts", "confirm.ts"]) {
    const text = readFileSync(join(root, name), "utf8");
    expect(text.includes("localStorage.")).toBe(false);
    expect(text.includes("window.localStorage")).toBe(false);
    expect(text.includes("sessionStorage")).toBe(false);
  }
});
