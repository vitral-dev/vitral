// CRM-shaped rows for fixture mode, and the four reads of the catalog answered the way
// templates/crm/scenes/crm.ts answers them: the same rows (with `id` and `tenantId`), the same
// order, the same `limit` rules. `step` changes the data the way people would (a new deal, a deal
// moves to the next stage); a test calls it directly, the fixture client calls it on a timer.
import { CRM_STAGES } from "../catalog";

export const FIXTURE_TENANT = "acme";

export interface Company {
  id: string;
  tenantId: string;
  name: string;
  website: string | null;
  createdAt: number;
}

export interface Contact {
  id: string;
  tenantId: string;
  name: string;
  email: string | null;
  phone: string | null;
  companyId: string | null;
  ownerId: string | null;
  createdAt: number;
}

export interface Deal {
  id: string;
  tenantId: string;
  title: string;
  contactId: string;
  stage: string;
  amountCents: number;
  ownerId: string | null;
  createdAt: number;
  movedAt: number;
}

export interface Task {
  id: string;
  tenantId: string;
  title: string;
  status: "open" | "overdue" | "done";
  dueAt: number;
  contactId: string | null;
  dealId: string | null;
  ownerId: string | null;
  createdAt: number;
  doneAt: number | null;
}

export interface CrmRows {
  companies: Company[];
  contacts: Contact[];
  deals: Deal[];
  tasks: Task[];
}

const DAY = 86_400_000;
/** 2026-11-30 09:00 UTC: the data's own clock starts here and moves a minute per change. */
const START = Date.UTC(2026, 10, 30, 9, 0);

const company = (n: number, name: string, website: string): Company => ({
  id: `co${n}`,
  tenantId: FIXTURE_TENANT,
  name,
  website,
  createdAt: START - (40 - n) * DAY,
});

const contact = (n: number, name: string, companyId: string): Contact => ({
  id: `ct${n}`,
  tenantId: FIXTURE_TENANT,
  name,
  email: `${name.toLowerCase().replace(/[^a-z]+/g, ".")}@example.com`,
  phone: n % 2 === 0 ? `+1 555 01${String(n).padStart(2, "0")}` : null,
  companyId,
  ownerId: null,
  createdAt: START - (30 - n) * DAY,
});

const deal = (n: number, title: string, contactId: string, stage: string, amountCents: number): Deal => ({
  id: `dl${n}`,
  tenantId: FIXTURE_TENANT,
  title,
  contactId,
  stage,
  amountCents,
  ownerId: null,
  createdAt: START - (20 - n) * DAY,
  movedAt: START - (20 - n) * DAY + DAY / 2,
});

const task = (n: number, title: string, status: "open" | "overdue", dueInDays: number, contactId: string): Task => ({
  id: `tk${n}`,
  tenantId: FIXTURE_TENANT,
  title,
  status,
  dueAt: START + dueInDays * DAY,
  contactId,
  dealId: null,
  ownerId: null,
  createdAt: START - 10 * DAY,
  doneAt: null,
});

export function seedRows(): CrmRows {
  return {
    companies: [
      company(1, "Northwind Traders", "https://northwind.example.com"),
      company(2, "Globex", "https://globex.example.com"),
      company(3, "Initech", "https://initech.example.com"),
      company(4, "Umbrella Labs", "https://umbrella.example.com"),
    ],
    contacts: [
      contact(1, "Ana Ruiz", "co1"),
      contact(2, "Ben Carter", "co2"),
      contact(3, "Chloe Dubois", "co3"),
      contact(4, "Dev Patel", "co4"),
      contact(5, "Elena Rossi", "co1"),
      contact(6, "Femi Okafor", "co2"),
    ],
    deals: [
      deal(1, "Northwind annual plan", "ct1", "lead", 1_200_000),
      deal(2, "Globex pilot", "ct2", "lead", 450_000),
      deal(3, "Initech migration", "ct3", "qualified", 2_800_000),
      deal(4, "Umbrella data feed", "ct4", "qualified", 960_000),
      deal(5, "Northwind add-on seats", "ct5", "proposal", 640_000),
      deal(6, "Globex support tier", "ct6", "proposal", 1_500_000),
      deal(7, "Initech training", "ct3", "won", 350_000),
      deal(8, "Umbrella audit", "ct4", "won", 1_100_000),
      deal(9, "Globex renewal", "ct2", "lost", 720_000),
    ],
    tasks: [
      task(1, "Send the contract to Initech", "overdue", -3, "ct3"),
      task(2, "Call Dev about the data feed", "overdue", -1, "ct4"),
      task(3, "Prepare the Globex pilot demo", "open", 1, "ct2"),
      task(4, "Follow up on the Northwind quote", "open", 2, "ct1"),
      task(5, "Book a call with Elena", "open", 4, "ct5"),
      task(6, "Review the support tier terms", "open", 6, "ct6"),
    ],
  };
}

// What `step` does, in turn, then again from the top: the data keeps moving without a random number.
const NEW_DEALS = [
  ["Northwind pilot extension", "ct1", 380_000],
  ["Globex analytics add-on", "ct2", 920_000],
  ["Initech security review", "ct3", 540_000],
  ["Umbrella lab expansion", "ct4", 1_760_000],
] as const;

const DEFAULT_LIMIT = 100;
const MAX_LIMIT = 200;

/** `crmLimit` of the template. */
function limitOf(limit: unknown): number {
  if (limit === undefined) return DEFAULT_LIMIT;
  return Math.min(MAX_LIMIT, Math.max(1, Math.floor(Number(limit))));
}

const byName = (a: { name: string }, b: { name: string }) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0);

export class CrmData {
  readonly tenantId = FIXTURE_TENANT;
  readonly rows: CrmRows;
  private clock = START;
  private steps = 0;
  private nextId = 100;

  constructor(rows: CrmRows = seedRows()) {
    this.rows = rows;
  }

  /** Answers a query as the template's handler does, or throws what the handler throws. */
  read(fn: string, args: Record<string, unknown>): unknown {
    if (args.tenantId !== this.tenantId) throw new Error("not a member of this tenant");
    const limit = limitOf(args.limit);
    switch (fn) {
      case "crmCompaniesList":
        return [...this.rows.companies].sort(byName).slice(0, limit);
      case "crmContactsList":
        return [...this.rows.contacts].sort(byName).slice(0, limit);
      case "crmDealsByStage": {
        if (typeof args.stage !== "string" || !CRM_STAGES.includes(args.stage as (typeof CRM_STAGES)[number])) {
          throw new Error(`stage must be one of ${CRM_STAGES.join(", ")}`);
        }
        return this.rows.deals
          .filter((row) => row.stage === args.stage)
          .sort((a, b) => b.movedAt - a.movedAt)
          .slice(0, limit);
      }
      case "crmTasksDue": {
        const pick = (status: Task["status"]) =>
          this.rows.tasks
            .filter((row) => row.status === status)
            .sort((a, b) => a.dueAt - b.dueAt)
            .slice(0, limit);
        return { overdue: pick("overdue"), open: pick("open") };
      }
      default:
        throw new Error(`unknown function ${fn}`);
    }
  }

  private tick(): number {
    this.clock += 60_000;
    return this.clock;
  }

  addDeal(title: string, contactId: string, amountCents: number, stage = CRM_STAGES[0]): Deal {
    const now = this.tick();
    const row: Deal = {
      id: `dl${this.nextId++}`,
      tenantId: this.tenantId,
      title,
      contactId,
      stage,
      amountCents,
      ownerId: null,
      createdAt: now,
      movedAt: now,
    };
    this.rows.deals.push(row);
    return row;
  }

  /** Moves a deal one stage along the board (a no-op past "lost"); returns it, or null if there is no such deal. */
  moveDeal(id: string, stage: string): Deal | null {
    const row = this.rows.deals.find((candidate) => candidate.id === id);
    if (!row || row.stage === stage) return null;
    row.stage = stage;
    row.movedAt = this.tick();
    return row;
  }

  /** The next change of the script: a new deal in "lead", then the oldest "lead" and "qualified" deals move on. */
  step(): void {
    const turn = this.steps++ % 3;
    if (turn === 0) {
      const [title, contactId, amount] = NEW_DEALS[Math.floor(this.steps / 3) % NEW_DEALS.length]!;
      this.addDeal(title, contactId, amount);
      return;
    }
    const from = turn === 1 ? "lead" : "qualified";
    const to = turn === 1 ? "qualified" : "proposal";
    const oldest = this.rows.deals.filter((row) => row.stage === from).sort((a, b) => a.movedAt - b.movedAt)[0];
    if (oldest) this.moveDeal(oldest.id, to);
  }
}
