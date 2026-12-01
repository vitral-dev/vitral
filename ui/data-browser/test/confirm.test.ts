import { readFileSync } from "node:fs";
import { join } from "node:path";
import { expect, test } from "bun:test";
import { confirmChanges, t, type ConfirmChange, type Messages, type WriteEnvironment } from "../src/core";

const en = JSON.parse(readFileSync(join(import.meta.dir, "../messages/en.json"), "utf8")) as Messages;
const es = JSON.parse(readFileSync(join(import.meta.dir, "../messages/es.json"), "utf8")) as Messages;

function changes(count: number, op: ConfirmChange["op"], table = "deals"): ConfirmChange[] {
  return Array.from({ length: count }, () => ({ op, table }));
}

const cases: {
  name: string;
  environment: WriteEnvironment;
  changes: ConfirmChange[];
  kind: string;
  typeTables: string[];
  undoWarning: boolean;
  messageKey: string;
  notices: string[];
}[] = [
  {
    name: "nothing to confirm",
    environment: "production",
    changes: [],
    kind: "none",
    typeTables: [],
    undoWarning: false,
    messageKey: "",
    notices: [],
  },
  {
    name: "one edit applies from the tray",
    environment: "production",
    changes: changes(1, "patch"),
    kind: "apply",
    typeTables: [],
    undoWarning: false,
    messageKey: "write.confirmApply",
    notices: ["write.noAppFunctions", "write.undoReload"],
  },
  {
    name: "one insert on OSS applies the same way",
    environment: "oss",
    changes: changes(1, "insert"),
    kind: "apply",
    typeTables: [],
    undoWarning: false,
    messageKey: "write.confirmApply",
    notices: ["write.noAppFunctions", "write.undoReload"],
  },
  {
    name: "several documents open a review",
    environment: "oss",
    changes: [...changes(1, "patch"), ...changes(1, "replace", "orders")],
    kind: "dialog",
    typeTables: [],
    undoWarning: false,
    messageKey: "write.confirmReview",
    notices: ["write.noAppFunctions", "write.undoReload"],
  },
  {
    name: "production deletes require the table name",
    environment: "production",
    changes: [changes(1, "delete", "orders")[0]!, changes(1, "patch", "deals")[0]!, changes(1, "delete", "deals")[0]!],
    kind: "type_table",
    typeTables: ["deals", "orders"],
    undoWarning: false,
    messageKey: "write.confirmTypeTable",
    notices: ["write.noAppFunctions", "write.undoReload", "write.filesRemain", "write.deleteUndoOff"],
  },
  {
    name: "OSS deletes confirm with the count",
    environment: "oss",
    changes: changes(2, "delete"),
    kind: "dialog",
    typeTables: [],
    undoWarning: false,
    messageKey: "write.confirmDeletes",
    notices: ["write.noAppFunctions", "write.undoReload", "write.filesRemain", "write.deleteUndoOff"],
  },
  {
    name: "25 deletes do not warn about undo",
    environment: "production",
    changes: changes(25, "delete"),
    kind: "type_table",
    typeTables: ["deals"],
    undoWarning: false,
    messageKey: "write.confirmTypeTable",
    notices: ["write.noAppFunctions", "write.undoReload", "write.filesRemain", "write.deleteUndoOff"],
  },
  {
    name: "more than 25 deletes warn on OSS too",
    environment: "oss",
    changes: changes(26, "delete", "orders"),
    kind: "dialog",
    typeTables: [],
    undoWarning: true,
    messageKey: "write.confirmDeletes",
    notices: ["write.noAppFunctions", "write.undoReload", "write.filesRemain", "write.deleteUndoOff", "write.confirmUndo"],
  },
];

test("confirmation matrix", () => {
  for (const item of cases) {
    const decision = confirmChanges(item.environment, item.changes);
    expect({ name: item.name, ...decision }).toEqual({
      name: item.name,
      kind: item.kind,
      typeTables: item.typeTables,
      undoWarning: item.undoWarning,
      deleteCount: item.changes.filter((change) => change.op === "delete").length,
      documentCount: item.changes.length,
      messageKey: item.messageKey,
      notices: item.notices,
    });
  }
  expect(t(en, "write.confirmTypeTable", { table: "deals" })).toBe("Type deals to delete.");
  expect(t(es, "write.confirmTypeTable", { table: "deals" })).toBe("Escribe deals para borrar.");
  expect(t(es, "write.confirmDeletes", { count: 26 })).toBe("¿Borrar 26 documentos?");
  expect(t(es, "write.deleteUndoOff")).not.toMatch(/\busted(?:es)?\b/i);
});
