import { describe, expect, test } from "bun:test";
import { findColumn, findQuery } from "../src/catalog";
import { formatCell, formatTotal, points, rowsOf, sum } from "../src/data";
import { prepareChart, prepareStat, prepareTable } from "../src/prepare";

describe("rowsOf", () => {
  const tasks = findQuery("crmTasksDue")!;
  const companies = findQuery("crmCompaniesList")!;

  test("joins the lists of a result in order, and the results of several requests", () => {
    const result = { overdue: [{ id: "a" }], open: [{ id: "b" }, { id: "c" }] };
    expect(rowsOf(tasks, [result]).map((row) => row.id)).toEqual(["a", "b", "c"]);
    expect(rowsOf(companies, [[{ id: "x" }], [{ id: "y" }]]).map((row) => row.id)).toEqual(["x", "y"]);
  });

  test("does not trust the shape of an answer", () => {
    for (const result of [null, 3, "text", {}, [1, null, "x"], { overdue: "no", open: 7 }]) {
      expect(() => rowsOf(tasks, [result])).not.toThrow();
      expect(() => rowsOf(companies, [result])).not.toThrow();
    }
    expect(rowsOf(companies, [[1, null, { id: "kept" }]])).toEqual([{ id: "kept" }]);
  });
});

describe("numbers and text", () => {
  test("sum ignores what is not a number", () => {
    expect(sum([{ a: 1 }, { a: "2" }, { a: 2.5 }, {}, { a: null }], "a")).toBe(3.5);
  });

  test("formats cents, counts and UTC times", () => {
    expect(formatTotal(1_234_567, "cents")).toBe("12,345.67");
    expect(formatTotal(1200, "number")).toBe("1,200");
    expect(formatCell(Date.UTC(2026, 11, 6, 14, 30), "time")).toBe("2026-12-06 14:30 UTC");
    expect(formatCell(null, "text")).toBe("");
    expect(formatCell("x", "cents")).toBe("");
  });

  test("points count or sum per category, in order of appearance (times: oldest first)", () => {
    const stage = { name: "stage", type: "text" as const };
    const rows = [
      { stage: "lead", amountCents: 100 },
      { stage: "won", amountCents: 50 },
      { stage: "lead", amountCents: 25 },
    ];
    expect(points(rows, stage, "count", null)).toEqual([{ label: "lead", value: 2 }, { label: "won", value: 1 }]);
    expect(points(rows, stage, "sum", "amountCents")).toEqual([{ label: "lead", value: 125 }, { label: "won", value: 50 }]);
    const day = { name: "at", type: "time" as const };
    const times = [{ at: Date.UTC(2026, 11, 2) }, { at: Date.UTC(2026, 11, 1) }, { at: Date.UTC(2026, 11, 2, 5) }];
    expect(points(times, day, "count", null)).toEqual([{ label: "2026-12-01", value: 1 }, { label: "2026-12-02", value: 2 }]);
  });
});

describe("what a live component prepares from its props", () => {
  test("a prop that has not streamed in yet is incomplete, not an error", () => {
    expect(prepareTable({})).toEqual({ kind: "incomplete" });
    expect(prepareTable({ query: "crmTasksDue", args: {} })).toEqual({ kind: "incomplete" });
    expect(prepareTable({ query: "crmTasksDue", args: {}, columns: ["title", undefined] })).toEqual({ kind: "incomplete" });
    expect(prepareStat({ query: "crmTasksDue", args: {} })).toEqual({ kind: "incomplete" });
    expect(prepareChart({ kind: "bar", query: "crmDealsByStage", args: {} })).toEqual({ kind: "incomplete" });
  });

  test("says what is wrong once the props are all there", () => {
    expect(prepareTable({ query: "nope", args: {}, columns: ["a"] })).toMatchObject({ kind: "error" });
    expect(prepareTable({ query: "crmTasksDue", args: {}, columns: ["nope"] })).toMatchObject({ kind: "error" });
    expect(prepareTable({ query: "crmTasksDue", args: {}, columns: [] })).toMatchObject({ kind: "error" });
    expect(prepareStat({ query: "crmTasksDue", args: {}, aggregate: "sum" })).toMatchObject({ kind: "error" });
    expect(prepareStat({ query: "crmTasksDue", args: {}, aggregate: "sum", column: "title" })).toMatchObject({ kind: "error" });
    expect(prepareStat({ query: "crmTasksDue", args: {}, aggregate: "avg" })).toMatchObject({ kind: "error" });
    expect(prepareChart({ kind: "pie", query: "crmTasksDue", args: {}, categoryColumn: "status", aggregate: "count" })).toMatchObject({ kind: "error" });
  });

  test("accepts good props", () => {
    expect(prepareTable({ query: "crmTasksDue", args: {}, columns: ["title", "dueAt"] })).toMatchObject({ kind: "ready" });
    expect(prepareStat({ query: "crmDealsByStage", args: {}, aggregate: "sum", column: "amountCents" })).toMatchObject({ kind: "ready" });
    expect(prepareChart({ kind: "line", query: "crmDealsByStage", args: { stage: "won" }, categoryColumn: "stage", aggregate: "count" })).toMatchObject({ kind: "ready" });
    expect(findColumn(findQuery("crmDealsByStage")!, "amountCents")?.type).toBe("cents");
  });
});
