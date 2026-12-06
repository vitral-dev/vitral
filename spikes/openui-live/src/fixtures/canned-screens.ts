// Hand-written OpenUI Lang for the sample requests: what fixture mode "generates". Each screen is
// what a model should write from the prompt (src/prompt.ts) for that request.

export interface Sample {
  request: string;
  screen: string;
}

const STAGES = '"all", "lead", "qualified", "proposal", "won", "lost"';

export const SAMPLES: readonly Sample[] = [
  {
    request: "deals by stage with a filter by stage",
    screen: `root = Screen("Deals by stage", [filter, deals])
$stage = "all"
filter = SegmentedFilter("Stage", [${STAGES}], $stage)
deals = LiveTable("crmDealsByStage", {stage: $stage}, ["title", "stage", "amountCents", "movedAt"])
`,
  },
  {
    request: "open tasks table and a chart of deal value by stage",
    screen: `root = Screen("Tasks and deal value", [tasksTitle, tasks, valueTitle, value])
tasksTitle = Text("Tasks to do", "heading")
tasks = LiveTable("crmTasksDue", {}, ["title", "status", "dueAt"])
valueTitle = Text("Deal value by stage", "heading")
value = LiveChart("bar", "crmDealsByStage", {}, "stage", "sum", "amountCents")
`,
  },
  {
    request: "pipeline summary: number of deals, total value and deals per stage",
    screen: `root = Screen("Pipeline summary", [count, total, perStage])
count = Stat("Deals", "crmDealsByStage", {}, "count")
total = Stat("Total value", "crmDealsByStage", {}, "sum", "amountCents")
perStage = LiveChart("line", "crmDealsByStage", {}, "stage", "count")
`,
  },
  {
    request: "contacts and companies",
    screen: `root = Screen("Contacts and companies", [contactsTitle, contacts, companiesTitle, companies])
contactsTitle = Text("Contacts", "heading")
contacts = LiveTable("crmContactsList", {}, ["name", "email", "phone"])
companiesTitle = Text("Companies", "heading")
companies = LiveTable("crmCompaniesList", {}, ["name", "website"])
`,
  },
];

export const SAMPLE_REQUESTS: readonly string[] = SAMPLES.map((sample) => sample.request);

/** What an unknown request gets in fixture mode. */
export const FALLBACK_SCREEN = `root = Screen("Fixture mode only knows the samples", [note, deals])
note = Text("There is no model in fixture mode: it answers only the sample requests above. Run live mode (see README.md) to write any screen.", "muted")
deals = LiveTable("crmDealsByStage", {stage: "lead"}, ["title", "amountCents"])
`;

const normalize = (request: string) => request.trim().toLowerCase().replace(/\s+/g, " ").replace(/[.!?]+$/, "");

export function screenFor(request: string): string {
  const wanted = normalize(request);
  return SAMPLES.find((sample) => normalize(sample.request) === wanted)?.screen ?? FALLBACK_SCREEN;
}
