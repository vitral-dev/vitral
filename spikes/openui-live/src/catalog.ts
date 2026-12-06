// The query catalog: the ONLY queries a generated screen may use. The model never sees a function
// name, an argument or a column that is not listed here, and the live components refuse anything
// else at render time (see `check` below). It is read-only on purpose: every entry is a `query(...)`
// of templates/crm/scenes/crm.ts, and a test reads that file to keep the two in step.
//
// `tenantId` is not an argument a screen can set. The host adds it to every subscription
// (src/live.tsx), from VITE_VITRAL_TENANT_ID.

/** The deal stages of the CRM template (`CRM_STAGES` in templates/crm/scenes/crm.ts). */
export const CRM_STAGES = ["lead", "qualified", "proposal", "won", "lost"] as const;

/** The most rows a table draws; the screen says so when it cuts the list. */
export const MAX_ROWS = 200;

/** What the template's reads take as `limit`: 1 to 200, 100 by default. */
const LIMIT_MAX = 200;
/** The rows a read returns when `limit` is left out (`CRM_DEFAULT_LIMIT` in the template). */
export const DEFAULT_LIMIT = 100;

/** `cents` is a whole number of cents; `time` is milliseconds since the epoch. */
export type ColumnType = "text" | "number" | "cents" | "time";

export interface CatalogColumn {
  name: string;
  type: ColumnType;
  label: string;
}

export interface CatalogArg {
  name: string;
  type: "text" | "number";
  optional: boolean;
  description: string;
  /** The only values a screen may pass (text arguments). */
  allowed?: readonly string[];
  /** With `allowed`: "all" (or leaving the argument out) reads every allowed value and merges the rows. */
  allowAll?: boolean;
  /** Number arguments: whole numbers from `min` to `max`. */
  min?: number;
  max?: number;
}

export interface CatalogQuery {
  /** The scene function's name. */
  fn: string;
  /** What the rows are, for a table's caption. */
  label: string;
  description: string;
  args: readonly CatalogArg[];
  /** Where the rows are in the result: `[]` is the result itself (an array); names are keys whose arrays are joined. */
  rowsAt: readonly string[];
  columns: readonly CatalogColumn[];
}

const limit: CatalogArg = {
  name: "limit",
  type: "number",
  optional: true,
  description: `How many rows to read, 1 to ${LIMIT_MAX} (default ${DEFAULT_LIMIT})`,
  min: 1,
  max: LIMIT_MAX,
};

export const CATALOG: readonly CatalogQuery[] = [
  {
    fn: "crmCompaniesList",
    label: "Companies",
    description: "Companies by name.",
    args: [limit],
    rowsAt: [],
    columns: [
      { name: "name", type: "text", label: "Company" },
      { name: "website", type: "text", label: "Website" },
      { name: "createdAt", type: "time", label: "Created" },
    ],
  },
  {
    fn: "crmContactsList",
    label: "Contacts",
    description: "Contacts by name.",
    args: [limit],
    rowsAt: [],
    columns: [
      { name: "name", type: "text", label: "Contact" },
      { name: "email", type: "text", label: "Email" },
      { name: "phone", type: "text", label: "Phone" },
      { name: "createdAt", type: "time", label: "Created" },
    ],
  },
  {
    fn: "crmDealsByStage",
    label: "Deals",
    description: "Deals, the ones that entered their stage last first. Leave stage out (or pass \"all\") for every stage.",
    args: [
      {
        name: "stage",
        type: "text",
        optional: true,
        description: "The deal stage",
        allowed: CRM_STAGES,
        allowAll: true,
      },
      limit,
    ],
    rowsAt: [],
    columns: [
      { name: "title", type: "text", label: "Deal" },
      { name: "stage", type: "text", label: "Stage" },
      { name: "amountCents", type: "cents", label: "Amount" },
      { name: "movedAt", type: "time", label: "Moved" },
      { name: "createdAt", type: "time", label: "Created" },
    ],
  },
  {
    fn: "crmTasksDue",
    label: "Tasks",
    description: "Tasks still to do: the overdue ones, then the open ones, each by due time.",
    args: [limit],
    rowsAt: ["overdue", "open"],
    columns: [
      { name: "title", type: "text", label: "Task" },
      { name: "status", type: "text", label: "Status" },
      { name: "dueAt", type: "time", label: "Due" },
      { name: "createdAt", type: "time", label: "Created" },
    ],
  },
];

export function findQuery(fn: string): CatalogQuery | undefined {
  return CATALOG.find((query) => query.fn === fn);
}

export function findColumn(query: CatalogQuery, name: string): CatalogColumn | undefined {
  return query.columns.find((column) => column.name === name);
}

/** One subscription: the function and the arguments, before the host adds `tenantId`. */
export interface Request {
  fn: string;
  args: Record<string, string | number>;
}

export type Checked = { ok: true; query: CatalogQuery; requests: Request[] } | { ok: false; error: string };

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);

/**
 * Checks what a generated screen asked for against the catalog and lists the subscriptions it needs:
 * one, or one per allowed value when an `allowAll` argument is left out or is "all". Never throws:
 * the error is a sentence for the person looking at the screen.
 */
export function check(fn: unknown, args: unknown): Checked {
  if (typeof fn !== "string" || fn === "") return { ok: false, error: "The query name is missing." };
  const query = findQuery(fn);
  if (!query) {
    const known = CATALOG.map((entry) => entry.fn).join(", ");
    return { ok: false, error: `Unknown query "${fn}". The screen may use: ${known}.` };
  }
  if (args !== undefined && args !== null && !isRecord(args)) {
    return { ok: false, error: `The arguments of ${fn} must be an object.` };
  }
  const given = isRecord(args) ? args : {};
  for (const name of Object.keys(given)) {
    if (!query.args.some((arg) => arg.name === name)) {
      const known = query.args.map((arg) => arg.name).join(", ");
      return { ok: false, error: `${fn} has no argument "${name}". Its arguments: ${known}.` };
    }
  }

  const base: Record<string, string | number> = {};
  let fanOut: { name: string; values: readonly string[] } | null = null;
  for (const arg of query.args) {
    const value = given[arg.name];
    if (value === undefined || value === null || value === "") {
      if (arg.allowAll && arg.allowed) fanOut = { name: arg.name, values: arg.allowed };
      else if (!arg.optional) return { ok: false, error: `${fn} needs the argument "${arg.name}".` };
      continue;
    }
    if (arg.type === "number") {
      if (typeof value !== "number" || !Number.isInteger(value) || value < (arg.min ?? -Infinity) || value > (arg.max ?? Infinity)) {
        return { ok: false, error: `${fn}: "${arg.name}" must be a whole number from ${arg.min} to ${arg.max}.` };
      }
      base[arg.name] = value;
      continue;
    }
    if (typeof value !== "string") return { ok: false, error: `${fn}: "${arg.name}" must be text.` };
    if (arg.allowAll && value === "all" && arg.allowed) {
      fanOut = { name: arg.name, values: arg.allowed };
    } else if (arg.allowed && !arg.allowed.includes(value)) {
      return { ok: false, error: `${fn}: "${value}" is not a ${arg.name}. Allowed: ${arg.allowed.join(", ")}.` };
    } else {
      base[arg.name] = value;
    }
  }

  const requests: Request[] = fanOut
    ? fanOut.values.map((value) => ({ fn, args: { ...base, [fanOut.name]: value } }))
    : [{ fn, args: base }];
  return { ok: true, query, requests };
}

/** Looks a column up, or says why not. */
export function checkColumn(query: CatalogQuery, name: unknown): { ok: true; column: CatalogColumn } | { ok: false; error: string } {
  const column = typeof name === "string" ? findColumn(query, name) : undefined;
  if (column) return { ok: true, column };
  const known = query.columns.map((entry) => entry.name).join(", ");
  return { ok: false, error: `${query.fn} has no column "${String(name)}". Its columns: ${known}.` };
}
