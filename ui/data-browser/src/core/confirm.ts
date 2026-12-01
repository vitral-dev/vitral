/**
 * Confirmation before Apply.
 *
 * Production deployments have no dev label.
 * OSS is the binary with `VITRAL_DATA_BROWSER_WRITES` on.
 *
 * | Tray | Production | OSS |
 * |---|---|---|
 * | one edit or insert, no deletes | tray diff + Apply | same |
 * | several documents, no deletes | dialog, diff per document | same |
 * | any delete | dialog + type each table name | dialog with the count |
 * | more than 25 deletes | also warn that undo cannot cover them | same |
 *
 * The notices are the copy the review dialog always shows: a browser write
 * does not run app functions, and a delete does not remove files or referrers.
 * Any delete also says the document cannot be recreated with the same id
 * (`write.deleteUndoOff`). Delete undo stays off at every count.
 */

export type WriteEnvironment = "production" | "oss";

export interface ConfirmChange {
  op: "patch" | "replace" | "insert" | "delete";
  table: string;
}

export interface ConfirmDecision {
  kind: "none" | "apply" | "dialog" | "type_table";
  /** Production deletes: the user types each of these names. Empty otherwise. */
  typeTables: readonly string[];
  /** True when more than 25 documents are deleted. Undo cannot cover that. */
  undoWarning: boolean;
  deleteCount: number;
  documentCount: number;
  messageKey: string;
  notices: readonly string[];
}

export function confirmChanges(environment: WriteEnvironment, changes: readonly ConfirmChange[]): ConfirmDecision {
  const documentCount = changes.length;
  const deletes = changes.filter((change) => change.op === "delete");
  const deleteCount = deletes.length;
  const undoWarning = deleteCount > 25;
  if (documentCount === 0) {
    return { kind: "none", typeTables: [], undoWarning: false, deleteCount: 0, documentCount: 0, messageKey: "", notices: [] };
  }
  const notices = ["write.noAppFunctions", "write.undoReload"];
  if (deleteCount > 0) notices.push("write.filesRemain", "write.deleteUndoOff");
  if (undoWarning) notices.push("write.confirmUndo");
  if (deleteCount > 0 && environment === "production") {
    const typeTables = [...new Set(deletes.map((change) => change.table))].sort();
    return {
      kind: "type_table",
      typeTables,
      undoWarning,
      deleteCount,
      documentCount,
      messageKey: "write.confirmTypeTable",
      notices,
    };
  }
  if (deleteCount > 0) {
    return {
      kind: "dialog",
      typeTables: [],
      undoWarning,
      deleteCount,
      documentCount,
      messageKey: "write.confirmDeletes",
      notices,
    };
  }
  if (documentCount === 1) {
    return {
      kind: "apply",
      typeTables: [],
      undoWarning: false,
      deleteCount: 0,
      documentCount,
      messageKey: "write.confirmApply",
      notices,
    };
  }
  return {
    kind: "dialog",
    typeTables: [],
    undoWarning: false,
    deleteCount: 0,
    documentCount,
    messageKey: "write.confirmReview",
    notices,
  };
}
