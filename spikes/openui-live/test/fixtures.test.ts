import { describe, expect, test } from "bun:test";
import { CATALOG, CRM_STAGES } from "../src/catalog";
import { CrmData, FIXTURE_TENANT } from "../src/fixtures/crm-data";
import { FakeVitralClient } from "../src/fixtures/fake-client";
import { tableFields } from "./template";

const TABLE_OF: Record<string, string> = {
  crmCompaniesList: "crm_companies",
  crmContactsList: "crm_contacts",
  crmDealsByStage: "crm_deals",
  crmTasksDue: "crm_tasks",
};

/** The rows a query returns, whatever its shape. */
function rowsOf(fn: string, result: unknown): Record<string, unknown>[] {
  if (fn === "crmTasksDue") {
    const { overdue, open } = result as { overdue: Record<string, unknown>[]; open: Record<string, unknown>[] };
    return [...overdue, ...open];
  }
  return result as Record<string, unknown>[];
}

describe("fixture rows are the rows the template's handlers return", () => {
  const data = new CrmData();

  test("each row has the template table's fields, plus `id` and `tenantId`, and no others", () => {
    for (const entry of CATALOG) {
      const args = entry.fn === "crmDealsByStage" ? { stage: "lead" } : {};
      const rows = rowsOf(entry.fn, data.read(entry.fn, { tenantId: FIXTURE_TENANT, ...args }));
      expect(rows.length).toBeGreaterThan(0);
      const expected = ["id", "tenantId", ...tableFields(TABLE_OF[entry.fn]!)].sort();
      for (const row of rows) {
        expect(Object.keys(row).sort()).toEqual(expected);
        expect(row.tenantId).toBe(FIXTURE_TENANT);
      }
    }
  });

  test("a task query answers { overdue, open }, each by due time; deals come newest move first", () => {
    const tasks = data.read("crmTasksDue", { tenantId: FIXTURE_TENANT }) as { overdue: { status: string; dueAt: number }[]; open: { status: string; dueAt: number }[] };
    expect(Object.keys(tasks)).toEqual(["overdue", "open"]);
    expect(tasks.overdue.every((task) => task.status === "overdue")).toBe(true);
    expect(tasks.open.every((task) => task.status === "open")).toBe(true);
    for (const list of [tasks.overdue, tasks.open]) expect(list.map((task) => task.dueAt)).toEqual(list.map((task) => task.dueAt).sort((a, b) => a - b));
    for (const stage of CRM_STAGES) {
      const deals = data.read("crmDealsByStage", { tenantId: FIXTURE_TENANT, stage }) as { stage: string; movedAt: number }[];
      expect(deals.every((deal) => deal.stage === stage)).toBe(true);
      expect(deals.map((deal) => deal.movedAt)).toEqual(deals.map((deal) => deal.movedAt).sort((a, b) => b - a));
    }
  });

  test("companies and contacts come by name; `limit` follows the template's rules", () => {
    for (const fn of ["crmCompaniesList", "crmContactsList"]) {
      const names = (data.read(fn, { tenantId: FIXTURE_TENANT }) as { name: string }[]).map((row) => row.name);
      expect(names).toEqual([...names].sort());
      expect(data.read(fn, { tenantId: FIXTURE_TENANT, limit: 2 })).toHaveLength(2);
      expect(data.read(fn, { tenantId: FIXTURE_TENANT, limit: 0 })).toHaveLength(1); // at least 1
      expect(data.read(fn, { tenantId: FIXTURE_TENANT, limit: 2.9 })).toHaveLength(2); // floored
    }
  });

  test("a query throws what the handler throws: another tenant, a stage that is not one", () => {
    expect(() => data.read("crmTasksDue", { tenantId: "other" })).toThrow("not a member");
    expect(() => data.read("crmDealsByStage", { tenantId: FIXTURE_TENANT, stage: "archived" })).toThrow("stage must be one of lead, qualified, proposal, won, lost");
    expect(() => data.read("crmDealsByStage", { tenantId: FIXTURE_TENANT })).toThrow("stage must be one of");
  });

  test("every stage has deals, so no chart starts empty", () => {
    for (const stage of CRM_STAGES) expect((data.read("crmDealsByStage", { tenantId: FIXTURE_TENANT, stage }) as unknown[]).length).toBeGreaterThan(0);
  });
});

describe("the fake client", () => {
  test("answers after subscribe returns, and again only when the result changed", async () => {
    const client = new FakeVitralClient();
    const seen: unknown[] = [];
    const stop = client.subscribe("crmDealsByStage", { tenantId: FIXTURE_TENANT, stage: "lead" }, (result) => void seen.push(result));
    expect(seen).toHaveLength(0);
    await Promise.resolve();
    expect(seen).toHaveLength(1);
    client.data.moveDeal("dl3", "won"); // not in "lead": nothing to say
    client.change(); // adds a deal in "lead" (step 0): this one changes it
    expect(seen).toHaveLength(2);
    stop();
    client.change();
    expect(seen).toHaveLength(2);
  });

  test("tells a subscription the handler's error, once", async () => {
    const client = new FakeVitralClient();
    const errors: string[] = [];
    client.subscribe("crmTasksDue", { tenantId: "other" }, () => {}, (message) => void errors.push(message));
    await Promise.resolve();
    client.change();
    expect(errors).toEqual(["not a member of this tenant"]);
  });

  test("changes the data on a timer until it is paused", async () => {
    const client = new FakeVitralClient();
    const running: boolean[] = [];
    client.onRunningChange((value) => void running.push(value));
    const before = client.data.rows.deals.length;
    client.start(5);
    expect(client.running).toBe(true);
    await new Promise((resolve) => setTimeout(resolve, 40));
    client.pause();
    expect(client.running).toBe(false);
    const after = client.data.rows.deals.length;
    expect(after).toBeGreaterThan(before);
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect(client.data.rows.deals.length).toBe(after);
    expect(running).toEqual([true, false]);
  });

  test("its script moves deals along the board without a random number", () => {
    const run = () => {
      const data = new CrmData();
      for (let i = 0; i < 9; i++) data.step();
      return data.rows.deals.map((deal) => `${deal.title}:${deal.stage}`);
    };
    expect(run()).toEqual(run());
    expect(run().length).toBe(9 + 3);
  });
});
