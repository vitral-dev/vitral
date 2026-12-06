import { describe, expect, test } from "bun:test";
import { act } from "react";
import { CrmData, seedRows } from "../src/fixtures/crm-data";
import { FakeVitralClient } from "../src/fixtures/fake-client";
import { click, mount, useDom } from "./dom";

useDom();

const screen = (body: string) => `root = Screen("Test", [part])\npart = ${body}\n`;

/** What a person sees as errors on the screen. */
const alerts = (container: HTMLElement) => [...container.querySelectorAll('[role="alert"]')].map((element) => element.textContent ?? "");

describe("a live component with something the catalog does not allow", () => {
  const cases: [string, string, string][] = [
    ["an unknown query", 'LiveTable("crmDealDelete", {}, ["title"])', 'Unknown query "crmDealDelete"'],
    ["an unknown argument", 'LiveTable("crmTasksDue", {owner: "me"}, ["title"])', 'no argument "owner"'],
    ["a tenant id as an argument", 'LiveTable("crmTasksDue", {tenantId: "other"}, ["title"])', 'no argument "tenantId"'],
    ["a stage that is not one", 'LiveTable("crmDealsByStage", {stage: "archived"}, ["title"])', "Allowed: lead, qualified, proposal, won, lost"],
    ["a limit out of bounds", 'LiveTable("crmContactsList", {limit: 5000}, ["name"])', "whole number from 1 to 200"],
    ["an unknown column", 'LiveTable("crmTasksDue", {}, ["title", "ownerId"])', 'no column "ownerId"'],
    ["a sum of a text column", 'Stat("Sum", "crmTasksDue", {}, "sum", "title")', "cannot be summed"],
    ["a sum without a column", 'Stat("Sum", "crmTasksDue", {}, "sum")', "needs the column"],
    ["a chart of an unknown column", 'LiveChart("bar", "crmTasksDue", {}, "nope", "count")', 'no column "nope"'],
  ];

  for (const [name, component, message] of cases) {
    test(`${name} shows an inline error, role="alert", and no table`, async () => {
      const page = await mount(screen(component));
      const shown = alerts(page.container);
      expect(shown).toHaveLength(1);
      expect(shown[0]).toContain(message);
      expect(page.container.querySelector("table, svg")).toBeNull();
      await page.unmount();
    });
  }

  test("an error in one component leaves the others alone", async () => {
    const page = await mount(`root = Screen("Test", [bad, good])
bad = LiveTable("nope", {}, ["x"])
good = LiveTable("crmCompaniesList", {}, ["name"])
`);
    expect(alerts(page.container)).toHaveLength(1);
    expect(page.text()).toContain("Northwind Traders");
    await page.unmount();
  });

  test("while the screen is still streaming it is a skeleton, not an error; once it ends, the error shows", async () => {
    const page = await mount(screen('LiveTable("nope", {}, ["x"])'), { isStreaming: true });
    expect(page.container.querySelector(".skeleton")).not.toBeNull();
    expect(alerts(page.container)).toHaveLength(0);
    await page.show(screen('LiveTable("nope", {}, ["x"])'), false);
    expect(alerts(page.container)).toHaveLength(1);
    await page.unmount();
  });

  test("a half-written component is a skeleton, never an error, on every prefix of a screen", async () => {
    const full = "root = Screen(\"Deals\", [filter, table])\n$stage = \"all\"\nfilter = SegmentedFilter(\"Stage\", [\"all\", \"lead\"], $stage)\ntable = LiveTable(\"crmDealsByStage\", {stage: $stage}, [\"title\", \"amountCents\"])\n";
    const page = await mount(null, { isStreaming: true });
    for (let end = 1; end <= full.length; end += 3) {
      await page.show(full.slice(0, end), true);
      expect(alerts(page.container)).toEqual([]);
    }
    await page.show(full, false);
    expect(alerts(page.container)).toEqual([]);
    expect(page.container.querySelector("table")).not.toBeNull();
    await page.unmount();
  });
});

describe("live components with the fixture client", () => {
  test("a table shows the rows of its query, with headers", async () => {
    const page = await mount(screen('LiveTable("crmTasksDue", {}, ["title", "status", "dueAt"])'));
    const headers = [...page.container.querySelectorAll('th[scope="col"]')].map((th) => th.textContent);
    expect(headers).toEqual(["Task", "Status", "Due"]);
    const rows = [...page.container.querySelectorAll("tbody tr")].map((tr) => tr.textContent ?? "");
    expect(rows).toHaveLength(6);
    expect(rows[0]).toContain("Send the contract to Initech");
    expect(rows[0]).toContain("overdue");
    expect(rows[5]).toContain("open");
    expect(page.text()).toContain("2026-11-27 09:00 UTC");
    await page.unmount();
  });

  test("a stat counts rows or sums a column, of every stage when none is named", async () => {
    const page = await mount(`root = Screen("Test", [count, total])
count = Stat("Deals", "crmDealsByStage", {}, "count")
total = Stat("Value", "crmDealsByStage", {}, "sum", "amountCents")
`);
    const data = new CrmData(seedRows());
    const deals = data.rows.deals;
    const cents = deals.reduce((total, deal) => total + deal.amountCents, 0);
    const values = [...page.container.querySelectorAll(".stat-value")].map((element) => element.textContent);
    expect(values).toEqual([String(deals.length), (cents / 100).toLocaleString("en-US", { minimumFractionDigits: 2 })]);
    await page.unmount();
  });

  test("a count or a sum that reached the row limit says so: \"N+\" and a capped hint; below the limit it does not", async () => {
    // The seed has 2 deals in "lead", 9 in all. limit 2 on "lead" is reached; limit 5 on "won" (2 deals) is not.
    const page = await mount(`root = Screen("Test", [capped, sum, fanned, exact])
capped = Stat("Lead deals", "crmDealsByStage", {stage: "lead", limit: 2}, "count")
sum = Stat("Lead value", "crmDealsByStage", {stage: "lead", limit: 2}, "sum", "amountCents")
fanned = Stat("All deals", "crmDealsByStage", {limit: 2}, "count")
exact = Stat("Won deals", "crmDealsByStage", {stage: "won", limit: 5}, "count")
`);
    const stats = [...page.container.querySelectorAll(".stat")];
    const shown = stats.map((stat) => [stat.querySelector(".stat-value")?.textContent, stat.querySelector(".stat-hint")?.textContent ?? null]);
    expect(shown[0]).toEqual(["2+", "capped: read up to the row limit"]);
    expect(shown[1]![0]).toBe("16,500.00+");
    expect(shown[1]![1]).toContain("capped");
    // Fan-out over every stage: lead, qualified, proposal and won have 2 deals each (capped), lost has 1: 9 rows.
    expect(shown[2]![0]).toBe("9+");
    expect(shown[3]).toEqual(["2", null]);
    await page.unmount();
  });

  test("a chart that reached the row limit says so", async () => {
    const capped = await mount(screen('LiveChart("bar", "crmDealsByStage", {limit: 2}, "stage", "count")'));
    expect(capped.text()).toContain("Capped");
    await capped.unmount();
    const whole = await mount(screen('LiveChart("bar", "crmDealsByStage", {}, "stage", "count")'));
    expect(whole.text()).not.toContain("Capped");
    await whole.unmount();
  });

  test("a chart is an SVG with a point per category and a text summary", async () => {
    const bar = await mount(screen('LiveChart("bar", "crmDealsByStage", {}, "stage", "sum", "amountCents")'));
    expect(bar.container.querySelectorAll("svg rect")).toHaveLength(5);
    const label = bar.container.querySelector("svg")!.getAttribute("aria-label")!;
    expect(label).toContain("lead 16,500.00");
    expect(label).toContain("lost 7,200.00");
    await bar.unmount();
    const line = await mount(screen('LiveChart("line", "crmDealsByStage", {}, "stage", "count")'));
    expect(line.container.querySelectorAll("svg circle")).toHaveLength(5);
    expect(line.container.querySelector("svg polyline")).not.toBeNull();
    await line.unmount();
  });

  test("a table that shows exactly its limit of rows says in its caption that it is capped; one below the limit does not", async () => {
    // The seed has 2 deals in "lead" (9 in all) and 2 in "won".
    const capped = await mount(screen('LiveTable("crmDealsByStage", {stage: "lead", limit: 2}, ["title"])'));
    expect(capped.container.querySelectorAll("tbody tr")).toHaveLength(2);
    expect(capped.container.querySelector("caption")?.textContent).toBe("Deals · stage: lead · limit: 2 (capped: read up to the row limit)");
    await capped.unmount();
    const whole = await mount(screen('LiveTable("crmDealsByStage", {stage: "lead", limit: 5}, ["title"])'));
    expect(whole.container.querySelectorAll("tbody tr")).toHaveLength(2);
    expect(whole.container.querySelector("caption")?.textContent).not.toContain("capped");
    await whole.unmount();
  });

  test("a table shows at most 200 rows and says so", async () => {
    const rows = seedRows();
    const lead = rows.deals[0]!;
    for (let i = 0; i < 300; i++) rows.deals.push({ ...lead, id: `bulk${i}`, stage: i % 2 ? "won" : "lost", movedAt: lead.movedAt + i });
    const page = await mount(screen('LiveTable("crmDealsByStage", {limit: 200}, ["title"])'), { client: new FakeVitralClient(new CrmData(rows)) });
    expect(page.container.querySelectorAll("tbody tr")).toHaveLength(200);
    expect(page.text()).toContain("Showing the first 200 of 3");
    await page.unmount();
  });

  test("an empty result says so", async () => {
    const rows = seedRows();
    rows.tasks = [];
    const page = await mount(screen('LiveTable("crmTasksDue", {}, ["title"])'), { client: new FakeVitralClient(new CrmData(rows)) });
    expect(page.text()).toContain("No rows.");
    await page.unmount();
  });

  test("the engine refusing the query shows a message with a retry, and the tenant cannot be changed by the screen", async () => {
    const logged = console.error;
    console.error = () => {}; // React logs the error the boundary catches
    const page = await mount(screen('LiveTable("crmTasksDue", {}, ["title"])'), { tenantId: "someone-else" });
    console.error = logged;
    const shown = alerts(page.container);
    expect(shown).toHaveLength(1);
    expect(shown[0]).toContain("The engine refused the query: not a member of this tenant");
    expect(page.container.querySelector("button")?.textContent).toBe("Try again");
    await page.unmount();
  });

  test("the host's tenant id is the one the client receives, even if the screen passes another", async () => {
    const seen: Record<string, unknown>[] = [];
    const client = new FakeVitralClient();
    const subscribe = client.subscribe.bind(client);
    client.subscribe = (fn, args, ...rest) => {
      seen.push(args);
      return subscribe(fn, args, ...rest);
    };
    const page = await mount(screen('LiveTable("crmTasksDue", {tenantId: "other"}, ["title"])'), { client });
    expect(seen).toEqual([]);
    await page.show(screen('LiveTable("crmTasksDue", {}, ["title"])'));
    expect(seen).toEqual([{ tenantId: "acme" }]);
    await page.unmount();
  });

  test("a live indicator is on every live component, and flashes when the data changes", async () => {
    const page = await mount(screen('LiveTable("crmDealsByStage", {stage: "lead"}, ["title"])'));
    const badge = page.container.querySelector(".live-badge")!;
    expect(badge.textContent).toContain("live");
    expect(badge.getAttribute("data-flash")).toBe("false");
    await act(async () => page.client.change());
    await page.settle();
    expect(page.container.querySelector(".live-badge")!.getAttribute("data-flash")).toBe("true");
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 700));
    });
    expect(page.container.querySelector(".live-badge")!.getAttribute("data-flash")).toBe("false");
    await page.unmount();
  });
});

describe("filters bound to a $variable", () => {
  const program = `root = Screen("Deals", [filter, table])
$stage = "all"
filter = SegmentedFilter("Stage", ["all", "lead", "won"], $stage)
table = LiveTable("crmDealsByStage", {stage: $stage}, ["title", "stage"])
`;

  test("choosing an option changes the args of the table that reads it, with no new generation", async () => {
    const page = await mount(program);
    const stagesShown = () => [...page.container.querySelectorAll("tbody tr td:nth-child(2)")].map((cell) => cell.textContent);
    expect(new Set(stagesShown())).toEqual(new Set(["lead", "qualified", "proposal", "won", "lost"]));
    const buttons = () => [...page.container.querySelectorAll("fieldset button")];
    expect(buttons().map((button) => button.getAttribute("aria-pressed"))).toEqual(["true", "false", "false"]);
    await click(buttons()[2]!);
    await page.settle();
    expect(new Set(stagesShown())).toEqual(new Set(["won"]));
    expect(buttons().map((button) => button.getAttribute("aria-pressed"))).toEqual(["false", "false", "true"]);
    expect(page.container.querySelector("legend")?.textContent).toBe("Stage");
    await page.unmount();
  });

  test("a Select does the same, with a label for the control", async () => {
    const page = await mount(program.replace("SegmentedFilter", "Select"));
    const select = page.container.querySelector("select")!;
    const label = page.container.querySelector("label")!;
    expect(label.textContent).toBe("Stage");
    expect(select.id).toBe(label.getAttribute("for")!);
    await act(async () => {
      select.value = "lead";
      select.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await page.settle();
    const stagesShown = [...page.container.querySelectorAll("tbody tr td:nth-child(2)")].map((cell) => cell.textContent);
    expect(new Set(stagesShown)).toEqual(new Set(["lead"]));
    await page.unmount();
  });

  test("a Select whose variable is not set shows an explicit \"All\" option, and what it shows is what is queried", async () => {
    const page = await mount(`root = Screen("Deals", [filter, table])
filter = Select("Stage", ["lead", "won"], $stage)
table = LiveTable("crmDealsByStage", {stage: $stage}, ["title", "stage"])
`);
    const select = page.container.querySelector("select")!;
    expect([...select.options].map((option) => option.value)).toEqual(["", "lead", "won"]);
    expect(select.options[select.selectedIndex]!.textContent).toBe("All");
    // The table reads every stage, which is what "All" says.
    const stagesShown = () => new Set([...page.container.querySelectorAll("tbody tr td:nth-child(2)")].map((cell) => cell.textContent));
    expect(stagesShown()).toEqual(new Set(["lead", "qualified", "proposal", "won", "lost"]));
    await act(async () => {
      select.value = "won";
      select.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await page.settle();
    expect(stagesShown()).toEqual(new Set(["won"]));
    expect(select.value).toBe("won");
    // "All" is still there, and choosing it reads every stage again.
    expect([...select.options].map((option) => option.value)).toEqual(["", "lead", "won"]);
    await act(async () => {
      select.value = "";
      select.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await page.settle();
    expect(select.value).toBe("");
    expect(stagesShown()).toEqual(new Set(["lead", "qualified", "proposal", "won", "lost"]));
    await page.unmount();
  });

  test("a Select whose default is in its options adds no extra option", async () => {
    const page = await mount(program.replace("SegmentedFilter", "Select"));
    const select = page.container.querySelector("select")!;
    expect([...select.options].map((option) => option.value)).toEqual(["all", "lead", "won"]);
    expect(select.value).toBe("all");
    await page.unmount();
  });

  test("a stage value the catalog does not allow shows the error, then recovers", async () => {
    const page = await mount(program.replace('["all", "lead", "won"]', '["all", "archived"]'));
    await click(page.container.querySelectorAll("fieldset button")[1]!);
    await page.settle();
    expect(alerts(page.container)[0]).toContain('"archived" is not a stage');
    await click(page.container.querySelectorAll("fieldset button")[0]!);
    await page.settle();
    expect(alerts(page.container)).toEqual([]);
    await page.unmount();
  });
});
