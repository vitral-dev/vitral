/**
 * What the screen may do with a catalog.
 *
 * Engines send `capabilities` and per-table `access`. `capabilities.writes` is
 * true only when that engine has the write switch on (`VITRAL_DATA_BROWSER_WRITES`).
 * Older engines omit both. A missing `capabilities.writes` (or any value other
 * than `true`) stays view-only: no edit, insert, or delete.
 * `access` is `hidden`, `read_only`, `redacted`, or `normal`.
 *
 * `canEdit`, `canInsert`, and `canDelete` are policy for the write core.
 * They are true only when the catalog says `capabilities.writes`, the app
 * context allows it (role and the deployment switch), and the table is not
 * locked. `WRITES_BACKED_BY_ENGINE` is true because `POST …/writes` is mounted.
 * The React screen still does not render write controls; W5 consumes this core.
 *
 * The current mode (view or edit) is session state. This function does not
 * return it, and the URL codec does not store it. A shared link opens in view.
 *
 * Undeclared tables are delete-only once writes exist.
 * `members` is protected unless the caller passes a different list
 *. `_auth` is expected as `access: "hidden"` from the catalog,
 * not as a name hardcoded here.
 */

import type { EngineCapabilities, TableAccess } from "./contract";

/**
 * The engine mounts `POST /admin/data/tables/{table}/writes`.
 * Policy still requires `capabilities.writes` and {@link CapabilitiesContext}.
 * This package's React UI does not call the route (W5).
 */
export const WRITES_BACKED_BY_ENGINE = true as const;

/** App-level lock when `protectedTables` is omitted. */
export const DEFAULT_PROTECTED_TABLES = ["members"] as const;

export interface CapabilityTable {
  name: string;
  /** False when the table has no `defineTable`. */
  declared: boolean;
  /** Omitted by engines older than W2. */
  access?: TableAccess;
}

export interface CapabilitiesCatalog {
  tables: readonly CapabilityTable[];
  /** Omitted by engines older than W2. `writes` is true only when the engine says so. */
  capabilities?: EngineCapabilities;
}

export interface CapabilitiesContext {
  /** Owner, or an admin while the deployment switch is on. */
  userCanWrite: boolean;
  /** Deployment "data editing" switch. Off by default. Production deployments stay in production. */
  editingEnabled: boolean;
  /**
   * Exact table names, case-sensitive. Omitted means `members`.
   * An empty array locks nothing by name. This replaces the default.
   */
  protectedTables?: readonly string[];
}

export type ModeReason = "engine_no_writes" | "editing_off" | "user_cannot_write";

export type TableReason = ModeReason | "hidden" | "read_only" | "redacted" | "protected" | "undeclared";

/** Message key in `messages/en.json` and `messages/es.json` for a table or mode reason. */
export const CAPABILITY_REASON_KEY: { [K in TableReason]: string } = {
  engine_no_writes: "mode.engineNoWrites",
  editing_off: "mode.editingOff",
  user_cannot_write: "mode.userCannotWrite",
  hidden: "table.hidden",
  read_only: "table.protectedReason",
  redacted: "table.protectedReason",
  protected: "table.protectedReason",
  undeclared: "table.undeclared",
};

export interface TableCapabilities {
  name: string;
  canRead: boolean;
  /** Policy. True when the mode is available and the table is not locked. */
  canEdit: boolean;
  /** Policy. False for undeclared, protected, hidden, read-only, and redacted tables. */
  canInsert: boolean;
  /**
   * Policy. Undeclared tables are delete-only.
   * False while the mode is unavailable, and for locked tables.
   */
  canDelete: boolean;
  reason?: TableReason;
}

export interface CapabilitiesResult {
  /**
   * The view/edit switch may be shown. Not the mode itself.
   * True only when the catalog reports writes and the app context allows them.
   * Mode is never written to the URL. The React UI does not render the switch's
   * write controls until W5.
   */
  modeAvailable: boolean;
  modeReason?: ModeReason;
  /** True only when the catalog says `capabilities.writes`. */
  catalogWrites: boolean;
  /** True. The engine has the write route. See `WRITES_BACKED_BY_ENGINE`. */
  writesBackedByEngine: typeof WRITES_BACKED_BY_ENGINE;
  tables: TableCapabilities[];
}

/**
 * A write response that means this screen must stop offering edits.
 * `writes_disabled` is the engine switch. `read_only_key` is the credential.
 * `protected_table` locks one name.
 */
export type CapabilityDowngrade =
  | { code: "writes_disabled" }
  | { code: "read_only_key" }
  | { code: "protected_table"; table: string };

type ModeGate = { available: true } | { available: false; reason: ModeReason };

export function deriveCapabilities(catalog: CapabilitiesCatalog, context: CapabilitiesContext): CapabilitiesResult {
  const catalogWrites = catalog.capabilities?.writes === true;
  const mode = modeGate(catalogWrites, context);
  const protectedNames = new Set(context.protectedTables ?? DEFAULT_PROTECTED_TABLES);
  const result: CapabilitiesResult = {
    modeAvailable: mode.available,
    catalogWrites,
    writesBackedByEngine: WRITES_BACKED_BY_ENGINE,
    tables: catalog.tables.map((table) => tableCapabilities(table, mode, protectedNames)),
  };
  if (!mode.available) result.modeReason = mode.reason;
  return result;
}

export function reasonMessageKey(reason: TableReason): string {
  return CAPABILITY_REASON_KEY[reason];
}

/**
 * Apply a write failure that changes what the screen may do.
 * `writes_disabled` and `read_only_key` close the mode.
 * `protected_table` locks that name and leaves the others.
 * Hidden tables stay hidden. The input is not mutated.
 */
export function downgradeCapabilities(result: CapabilitiesResult, downgrade: CapabilityDowngrade): CapabilitiesResult {
  if (downgrade.code === "protected_table") {
    return {
      ...result,
      tables: result.tables.map((table) => {
        if (table.name !== downgrade.table || table.reason === "hidden") return table;
        return { ...table, canEdit: false, canInsert: false, canDelete: false, reason: "protected" };
      }),
    };
  }
  const reason: ModeReason = downgrade.code === "writes_disabled" ? "editing_off" : "user_cannot_write";
  return {
    ...result,
    modeAvailable: false,
    modeReason: reason,
    tables: result.tables.map((table) => {
      if (table.reason === "hidden" || table.reason === "read_only" || table.reason === "redacted" || table.reason === "protected") {
        return table;
      }
      return { ...table, canEdit: false, canInsert: false, canDelete: false, reason };
    }),
  };
}

function engineBacksWrites(): boolean {
  return WRITES_BACKED_BY_ENGINE;
}

function modeGate(catalogWrites: boolean, context: CapabilitiesContext): ModeGate {
  if (!catalogWrites) return { available: false, reason: "engine_no_writes" };
  if (!context.editingEnabled) return { available: false, reason: "editing_off" };
  if (!context.userCanWrite) return { available: false, reason: "user_cannot_write" };
  if (!engineBacksWrites()) return { available: false, reason: "engine_no_writes" };
  return { available: true };
}

function tableCapabilities(
  table: CapabilityTable,
  mode: ModeGate,
  protectedNames: ReadonlySet<string>,
): TableCapabilities {
  const locked = (reason: TableReason, canRead: boolean): TableCapabilities => ({
    name: table.name,
    canRead,
    canEdit: false,
    canInsert: false,
    canDelete: false,
    reason,
  });

  if (table.access === "hidden") return locked("hidden", false);

  const policy = tablePolicy(table, protectedNames);
  if (!mode.available) {
    if (policy === "open" || policy === "undeclared") return locked(mode.reason, true);
    return locked(policy, true);
  }
  if (policy === "open") {
    return { name: table.name, canRead: true, canEdit: true, canInsert: true, canDelete: true };
  }
  if (policy === "undeclared") {
    return {
      name: table.name,
      canRead: true,
      canEdit: false,
      canInsert: false,
      canDelete: true,
      reason: "undeclared",
    };
  }
  return locked(policy, true);
}

/** `open` means declared and not locked. `undeclared` is delete-only when writes exist. */
function tablePolicy(table: CapabilityTable, protectedNames: ReadonlySet<string>): "open" | "undeclared" | "read_only" | "redacted" | "protected" {
  if (table.access === "read_only") return "read_only";
  if (table.access === "redacted") return "redacted";
  if (protectedNames.has(table.name)) return "protected";
  if (!table.declared) return "undeclared";
  return "open";
}
