import { readFileSync } from "node:fs";
import { join } from "node:path";
import { expect, test } from "bun:test";
import {
  deriveCapabilities,
  discardYours,
  downgradeCapabilities,
  emptyPending,
  interpretWrite,
  parseApiError,
  parseAuditPage,
  parseWriteRequest,
  reapplyOnTop,
  reducePending,
  type DataBrowserWriteAdapter,
  type PendingState,
  type RowCtx,
  type WriteRequest,
} from "../src/core";
import { SECRET_MASK } from "../src/core/mask";

const fixtures = join(import.meta.dir, "../contract/fixtures");

function load(name: string): unknown {
  return JSON.parse(readFileSync(join(fixtures, name), "utf8"));
}

const batch = parseWriteRequest(load("writes-request.json"));
if (!batch) throw new Error("writes request did not parse");

const ctx: RowCtx = {
  capabilities: { name: "deals", canRead: true, canEdit: true, canInsert: true, canDelete: true },
  columns: [
    { name: "title", kind: "string", optional: false },
    { name: "apiKey", kind: "string", optional: true },
  ],
};

function withSecret(secret: string): PendingState {
  let state = reducePending(emptyPending(), {
    type: "hydrate",
    input: { table: "deals", id: "deal-1", version: 7, values: { title: "a", apiKey: "raw-secret-BEFORE" } },
  }).state;
  state = reducePending(state, { type: "setField", ctx, id: "deal-1", field: "apiKey", value: { t: "string", v: secret } }).state;
  return state;
}

test("a version conflict points at one document and does not retry the batch", () => {
  const body = load("writes-error-version-conflict.json");
  const result = interpretWrite({ table: "deals", batch, body, status: 409 });
  expect(result.kind).toBe("conflict");
  if (result.kind !== "conflict") return;
  expect(result.retry).toBe(false);
  expect(result.maybeApplied).toBe(false);
  expect(result.conflict).toMatchObject({
    table: "deals",
    id: "deal-1",
    opIndex: 0,
    expectedVersion: 7,
    currentVersion: 9,
    current: "refetch",
  });
  expect(result.messageKey).toBe("write.conflict");
  expect(result.messageVars).toEqual({ id: "deal-1" });
  const secret = "raw-secret-CONFLICT-44";
  const pending = withSecret(secret);
  const masked = interpretWrite({ table: "deals", batch, body, status: 409, pending });
  expect(JSON.stringify(masked)).not.toContain(secret);
  expect(JSON.stringify(masked)).not.toContain("raw-secret-BEFORE");
  if (masked.kind !== "conflict") throw new Error("expected conflict");
  const field = masked.conflict.yours.find((item) => item.field === "apiKey");
  expect(field?.before).toBe(SECRET_MASK);
  expect(field?.after).toBe(SECRET_MASK);
  const reapplied = reapplyOnTop(pending, masked.conflict);
  expect(reapplied.changed).toBe(false);
  expect(reapplied.refusal).toMatchObject({ code: "needs_hydration", messageKey: "write.hydrateFirst" });
  expect(reapplied.state.entries[0]).toMatchObject({ expectedVersion: 7 });
  const refetched = reducePending(reapplied.state, {
    type: "hydrate",
    input: { table: "deals", id: "deal-1", version: masked.conflict.currentVersion, values: { title: "theirs" } },
  }).state;
  expect(refetched.hydrated[Object.keys(refetched.hydrated)[0] ?? ""]?.version).toBe(9);
  const afterRefetch = reapplyOnTop(refetched, masked.conflict);
  expect(afterRefetch.changed).toBe(true);
  expect(afterRefetch.state.entries[0]).toMatchObject({ expectedVersion: 9 });
  const discarded = discardYours(pending, masked.conflict);
  expect(discarded.state.entries).toHaveLength(0);
});

test("schema, capability, retry, and maybe-applied responses map without loosening parseApiError", () => {
  const schema = interpretWrite({
    table: "deals",
    batch,
    body: load("writes-error-schema-violation.json"),
    status: 400,
  });
  expect(schema).toMatchObject({ kind: "field", field: "tenantId", code: "schema_violation", messageKey: "error.schema_violation", retry: false });

  const exists = interpretWrite({ table: "deals", batch, body: load("writes-error-already-exists.json"), status: 409 });
  expect(exists).toMatchObject({ kind: "rejected", code: "already_exists", messageKey: "write.alreadyExists", maybeApplied: false, retry: false });

  const retry = interpretWrite({ table: "deals", batch, body: load("writes-error-conflict-retry.json"), status: 409 });
  expect(retry).toMatchObject({ kind: "retry", code: "conflict_retry", messageKey: "write.conflictRetry", maybeApplied: false, retry: true });

  const catalog = {
    tables: [
      { name: "deals", declared: true },
      { name: "members", declared: true },
    ],
    capabilities: { writes: true as const },
  };
  const open = deriveCapabilities(catalog, { userCanWrite: true, editingEnabled: true });
  const disabled = interpretWrite({ table: "deals", batch, body: load("writes-error-writes-disabled.json"), status: 403 });
  expect(disabled).toMatchObject({ kind: "downgrade", messageKey: "write.downgradeWrites" });
  if (disabled.kind !== "downgrade") return;
  expect(downgradeCapabilities(open, disabled.downgrade).modeReason).toBe("editing_off");

  const key = interpretWrite({ table: "deals", batch, body: load("writes-error-read-only-key.json"), status: 403 });
  expect(key).toMatchObject({ kind: "downgrade", messageKey: "write.downgradeKey" });
  if (key.kind !== "downgrade") return;
  expect(downgradeCapabilities(open, key.downgrade).modeReason).toBe("user_cannot_write");

  const locked = interpretWrite({ table: "members", batch, body: load("writes-error-protected-table.json"), status: 403 });
  expect(locked).toMatchObject({
    kind: "downgrade",
    messageKey: "write.downgradeTable",
    messageVars: { table: "members" },
    downgrade: { code: "protected_table", table: "members" },
  });

  const pendingBody = {
    error: { code: "commit_pending", message: "the change may already have been applied" },
    results: [{ id: "deal-1", version: 8 }],
    auditId: "w2-audit-4812",
  };
  expect(parseApiError(pendingBody)).toBeNull();
  const pending = interpretWrite({ table: "deals", batch, body: pendingBody, status: 500 });
  expect(pending).toMatchObject({
    kind: "maybe_applied",
    code: "commit_pending",
    maybeApplied: true,
    retry: false,
    unknownOutcome: false,
    messageKey: "write.maybeApplied",
    auditId: "w2-audit-4812",
    results: [{ id: "deal-1", version: 8 }],
  });

  const internal = interpretWrite({
    table: "deals",
    batch,
    body: { error: { code: "internal", message: "internal error" } },
    status: 500,
  });
  expect(internal).toMatchObject({
    kind: "maybe_applied",
    code: "internal",
    maybeApplied: true,
    unknownOutcome: true,
    retry: false,
  });
});

test("undoOf stays beside the body, and audit pages carry names only", async () => {
  const calls: { body: string; undoOf: string | null }[] = [];
  const adapter: DataBrowserWriteAdapter = {
    async writes(_table, request: WriteRequest, options) {
      calls.push({ body: JSON.stringify(request), undoOf: options?.undoOf ?? null });
      return { results: [{ id: "deal-1", version: 8 }], commit: 1, auditId: "audit-1" };
    },
  };
  const applied = await adapter.writes("deals", batch, { undoOf: "audit-0" });
  expect(applied.auditId).toBe("audit-1");
  expect(calls[0]?.undoOf).toBe("audit-0");
  expect(calls[0]?.body.includes("undoOf")).toBe(false);
  expect(calls[0]?.body.includes("audit-0")).toBe(false);
  const success = interpretWrite({ table: "deals", batch, body: load("writes-response.json"), status: 200 });
  expect(success.kind).toBe("applied");
  if (success.kind !== "applied") return;
  expect(success.response.results[0]).toEqual({ id: "deal-1", version: 8 });
  expect(success.retry).toBe(false);

  const page = parseAuditPage({
    rows: [
      {
        id: "audit-1",
        at: "2026-04-01T00:00:00Z",
        keyKind: "vak",
        action: "patch",
        table: "deals",
        docId: "deal-1",
        commit: 12,
        fields: ["title"],
        undoOf: "audit-0",
      },
    ],
  });
  expect(page?.rows[0]?.fields).toEqual(["title"]);
  expect(page?.rows[0]?.undoOf).toBe("audit-0");
  expect(page?.nextCursor).toBeNull();
  expect(parseAuditPage({ rows: [{ id: "audit-1", values: { title: "secret" } }] })).toBeNull();
});
