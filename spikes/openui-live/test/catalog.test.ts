import { describe, expect, test } from "bun:test";
import { CATALOG, CRM_STAGES, DEFAULT_LIMIT, check, checkColumn, findQuery } from "../src/catalog";
import { numberConstant, queryArgs, queryNames, stages, tableFields } from "./template";

const TABLES: Record<string, string> = {
  crmCompaniesList: "crm_companies",
  crmContactsList: "crm_contacts",
  crmDealsByStage: "crm_deals",
  crmTasksDue: "crm_tasks",
};

describe("the catalog against templates/crm/scenes/crm.ts", () => {
  test("every catalog function is a query of the template", () => {
    const queries = queryNames();
    for (const entry of CATALOG) expect(queries).toContain(entry.fn);
  });

  test("the catalog lists no mutation and no query the template lacks", () => {
    expect(CATALOG.map((entry) => entry.fn).sort()).toEqual(Object.keys(TABLES).sort());
  });

  test("no entry has a tenantId argument", () => {
    for (const entry of CATALOG) {
      expect(entry.args.map((arg) => arg.name.toLowerCase())).not.toContain("tenantid");
    }
  });

  test("the allowed stages are the template's stage list", () => {
    expect([...CRM_STAGES] as string[]).toEqual(stages());
    const stage = findQuery("crmDealsByStage")!.args.find((arg) => arg.name === "stage")!;
    expect([...stage.allowed!] as string[]).toEqual(stages());
  });

  test("every argument is one the query takes, and limit has the template's bounds", () => {
    for (const entry of CATALOG) {
      const taken = queryArgs(entry.fn);
      expect(taken).toContain("tenantId");
      for (const arg of entry.args) expect(taken).toContain(arg.name);
    }
    const limit = findQuery("crmCompaniesList")!.args[0]!;
    expect(limit.max).toBe(numberConstant("CRM_MAX_LIMIT"));
    expect(limit.min).toBe(1);
    expect(DEFAULT_LIMIT).toBe(numberConstant("CRM_DEFAULT_LIMIT"));
  });

  test("every column is a field of the table the query reads", () => {
    for (const entry of CATALOG) {
      const fields = tableFields(TABLES[entry.fn]!);
      for (const column of entry.columns) expect(fields).toContain(column.name);
    }
  });
});

describe("check", () => {
  test("accepts a query and gives one request", () => {
    const checked = check("crmTasksDue", {});
    expect(checked.ok && checked.requests).toEqual([{ fn: "crmTasksDue", args: {} }]);
  });

  test("a stage left out, null or \"all\" reads every stage; a stage reads that one", () => {
    for (const args of [{}, { stage: null }, { stage: "all" }]) {
      const checked = check("crmDealsByStage", args);
      expect(checked.ok && checked.requests.map((request) => request.args.stage)).toEqual([...CRM_STAGES]);
    }
    const one = check("crmDealsByStage", { stage: "won", limit: 5 });
    expect(one.ok && one.requests).toEqual([{ fn: "crmDealsByStage", args: { limit: 5, stage: "won" } }]);
  });

  test("refuses an unknown query, naming the ones it may use", () => {
    const checked = check("crmDealDelete", {});
    expect(checked).toMatchObject({ ok: false });
    expect(!checked.ok && checked.error).toContain('Unknown query "crmDealDelete"');
    expect(!checked.ok && checked.error).toContain("crmDealsByStage");
  });

  test("refuses an unknown argument, and tenantId above all", () => {
    expect(check("crmTasksDue", { owner: "x" })).toMatchObject({ ok: false });
    const tenant = check("crmTasksDue", { tenantId: "other" });
    expect(!tenant.ok && tenant.error).toContain('no argument "tenantId"');
  });

  test("refuses a value outside the allowed list or the bounds", () => {
    const stage = check("crmDealsByStage", { stage: "archived" });
    expect(!stage.ok && stage.error).toContain("Allowed: lead, qualified, proposal, won, lost");
    for (const limit of [0, 201, 1.5, "10", null]) {
      expect(check("crmContactsList", { limit }).ok).toBe(limit === null);
    }
  });

  test("never throws, whatever it is given", () => {
    const junk = [undefined, null, 0, "", "x", [], [1], {}, { stage: {} }, { limit: [] }, () => 1, Symbol("s")];
    for (const fn of junk) for (const args of junk) expect(() => check(fn, args)).not.toThrow();
  });

  test("checkColumn names the columns of the query", () => {
    const query = findQuery("crmDealsByStage")!;
    expect(checkColumn(query, "stage").ok).toBe(true);
    const missing = checkColumn(query, "ownerId");
    expect(!missing.ok && missing.error).toContain("amountCents");
  });
});
