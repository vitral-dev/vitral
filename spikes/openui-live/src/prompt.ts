// The system prompt: OpenUI's own syntax and component sections, generated from the library
// (src/schemas.ts), then the query catalog (src/catalog.ts) and the rules of this app. The model
// calls live components, not OpenUI's `Query` or `Mutation`: tool calling is off, `$variables`
// (filters) are on.
//
// Node runs this file without a build (the proxy and `bun run prompt` import it), so its imports
// name the `.ts` file.
import { createLibrary, type PromptOptions } from "@openuidev/lang-core";
import { CATALOG, CRM_STAGES, DEFAULT_LIMIT, MAX_ROWS, type CatalogArg, type CatalogQuery } from "./catalog.ts";
import { COMPONENT_GROUPS, DEFINITIONS, ROOT } from "./schemas.ts";

/** The library of src/library.tsx without its renderers: same definitions, same prompt. */
export const promptLibrary = createLibrary({ root: ROOT, components: DEFINITIONS, componentGroups: COMPONENT_GROUPS });

const PREAMBLE =
  "You write small screens for a no-code console, in openui-lang. Each screen shows live data of a CRM: " +
  "tables, charts and numbers that read their data themselves and update when it changes. " +
  "Your ENTIRE response must be valid openui-lang code: no markdown, no explanations, just openui-lang.";

const EXAMPLES = [
  `Request: "deals by stage with a filter by stage"
\`\`\`
root = Screen("Deals by stage", [filter, deals])
$stage = "all"
filter = SegmentedFilter("Stage", ["all", ${CRM_STAGES.map((stage) => `"${stage}"`).join(", ")}], $stage)
deals = LiveTable("crmDealsByStage", {stage: $stage}, ["title", "stage", "amountCents", "movedAt"])
\`\`\``,
  `Request: "how many tasks are waiting, and the value of the deals by stage"
\`\`\`
root = Screen("Pipeline and tasks", [waiting, heading, value])
waiting = Stat("Tasks to do", "crmTasksDue", {}, "count")
heading = Text("Deal value by stage", "heading")
value = LiveChart("bar", "crmDealsByStage", {}, "stage", "sum", "amountCents")
\`\`\``,
];

function describeArg(arg: CatalogArg): string {
  const type = arg.allowed ? [...arg.allowed, ...(arg.allowAll ? ["all"] : [])].map((value) => `"${value}"`).join(" | ") : arg.type === "number" ? "number" : "string";
  return `${arg.name}${arg.optional ? "?" : ""}: ${type}`;
}

function describeQuery(query: CatalogQuery): string {
  const args = query.args.map(describeArg).join(", ");
  const columns = query.columns.map((column) => `${column.name} (${column.type}, "${column.label}")`).join(", ");
  return [
    `### ${query.fn}`,
    query.description,
    `Args: {${args}}`,
    `Columns: ${columns}`,
  ].join("\n");
}

const COLUMN_TYPES =
  "Column types: text; number; cents (a whole number of cents, shown as money); time (shown as a date). Only number and cents columns can be summed.";

const RULES = [
  "Use ONLY the queries above, with ONLY their args and ONLY their columns. A query name, arg or column that is not listed shows an error on the screen.",
  "`args` is an object of literal values or $variables, for example {stage: $stage} or {}. Leave out what you do not need.",
  'Never write a tenant id or any other identifier of a team or user: the app adds the tenant itself, and no arg of any query takes one.',
  "The screen only reads. No mutations, no forms, no buttons that change data.",
  `Counts and sums read at most \`limit\` rows per query (${DEFAULT_LIMIT} when \`limit\` is left out, at most ${MAX_ROWS}); a number or chart that reaches it is shown as capped ("${DEFAULT_LIMIT}+"). Do not present a capped count as a total.`,
  `Tables show at most ${MAX_ROWS} rows. Keep the screen small: a title, at most one or two filters and a few tables, charts and numbers.`,
  'A filter must be read: declare `$name = "default"`, pass `$name` as the last argument of Select or SegmentedFilter, and use `$name` in the args of a table, chart or number. The default must be one of the options.',
  'For a filter on a stage, offer "all" and the stages, and pass {stage: $stage}: "all" reads every stage.',
  "A chart over every stage leaves `stage` out of args: LiveChart(\"bar\", \"crmDealsByStage\", {}, \"stage\", \"sum\", \"amountCents\").",
];

export function catalogSection(): string {
  return [
    "## Queries a screen may use",
    "",
    "Tables, charts and numbers read these live queries; there are no others.",
    COLUMN_TYPES,
    "",
    ...CATALOG.flatMap((query) => [describeQuery(query), ""]),
    "## Rules of this app",
    "",
    ...RULES.map((rule) => `- ${rule}`),
  ].join("\n");
}

/** The options handed to OpenUI's prompt generator. */
export const promptOptions: PromptOptions = {
  preamble: PREAMBLE,
  examples: EXAMPLES,
  toolCalls: false,
  bindings: true,
  builtinFunctions: false,
};

/** The whole system prompt. It holds no secret and does not depend on the request. */
export function buildSystemPrompt(): string {
  return `${promptLibrary.prompt(promptOptions)}\n\n${catalogSection()}`;
}
