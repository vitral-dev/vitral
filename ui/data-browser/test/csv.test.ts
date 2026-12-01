import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { COPY_ROW_CAP, escapeCsvField, rowsToCsv } from "../src/core/csv";
import { parseRowsResponse } from "../src/core/contract";

test("quotes, newlines, and formula prefixes", () => {
  expect(escapeCsvField("plain")).toBe("plain");
  expect(escapeCsvField('say "hi"')).toBe('"say ""hi"""');
  expect(escapeCsvField("a,b")).toBe('"a,b"');
  expect(escapeCsvField("a\nb")).toBe('"a\nb"');
  expect(escapeCsvField("=1+1")).toBe("'=1+1");
  expect(escapeCsvField("+1")).toBe("'+1");
  expect(escapeCsvField("-1.5")).toBe("'-1.5");
  expect(escapeCsvField("@sum")).toBe("'@sum");
  expect(escapeCsvField("\t=1")).toBe("'\t=1");
  expect(escapeCsvField("\rfoo")).toBe("\"'\rfoo\"");
  expect(escapeCsvField("\n=1")).toBe("\"'\n=1\"");
  expect(escapeCsvField("＝1")).toBe("'＝1");
  expect(escapeCsvField("＋1")).toBe("'＋1");
  expect(escapeCsvField("－1")).toBe("'－1");
  expect(escapeCsvField("＠cmd")).toBe("'＠cmd");
  expect(escapeCsvField("=1,2")).toBe(`"'=1,2"`);
  expect(escapeCsvField("10-2")).toBe("10-2");
  expect(escapeCsvField("=cmd")).toBe("'=cmd");
});

test("rows become CSV with a BOM, stored numbers, and the row cap", () => {
  expect(COPY_ROW_CAP).toBe(500);
  const csv = rowsToCsv(
    ["name", "amount", "note"],
    [
      { cells: ["hello", { t: "num", v: "-1.5" }, 'say "hi"'] },
      { cells: ["=1+1", null, "a,b\nc"] },
      { cells: [{ t: "json", v: { a: 1, b: 2 } }, { t: "num", v: "9007199254740993" }, false] },
    ],
  );
  expect(csv.startsWith("\uFEFF")).toBe(true);
  expect(csv.slice(1)).toBe(
    [
      "name,amount,note",
      "hello,'-1.5,\"say \"\"hi\"\"\"",
      "'=1+1,,\"a,b\nc\"",
      "\"{\"\"a\"\":1,\"\"b\"\":2}\",9007199254740993,false",
    ].join("\r\n"),
  );
  expect(csv).not.toContain("9,007,199,254,740,993");
  expect(() => rowsToCsv(["a"], Array.from({ length: 501 }, () => ({ cells: ["x"] })))).toThrow(RangeError);
  expect(rowsToCsv(["a"], Array.from({ length: 500 }, () => ({ cells: ["x"] }))).startsWith("\uFEFF")).toBe(true);
});

test("masked cells stay masked in CSV", () => {
  const csv = rowsToCsv(
    ["email", "password"],
    [
      {
        cells: [
          { t: "masked", kind: "email", preview: "j•••@d•••.com" },
          { t: "masked", kind: "secret", preview: "hunter2" },
        ],
      },
      { cells: [{ t: "masked", kind: "email", preview: "=•••@d•••.com" }, { t: "masked", kind: "secret" }] },
    ],
  );
  expect(csv).toContain("j•••@d•••.com");
  expect(csv).toContain("••••");
  expect(csv).toContain("'=•••@d•••.com");
  expect(csv).not.toContain("hunter2");
  expect(csv).not.toContain("jane");
});

test("a page fixture copies previews and does not group the int64", () => {
  const rows = parseRowsResponse(JSON.parse(readFileSync(join(import.meta.dir, "../contract/fixtures/rows-response.json"), "utf8")));
  expect(rows).not.toBeNull();
  if (!rows) return;
  const csv = rowsToCsv(rows.columns, rows.rows);
  expect(csv).toContain("9007199254740993");
  expect(csv).toContain("'-1.5");
  expect(csv).toContain("abcd");
  expect(csv).not.toContain("9,007,199,254,740,993");
});
