import { expect, test } from "bun:test";
import {
  base64Preview,
  cellText,
  dateHint,
  formatBase64Label,
  formatBytes,
  formatCell,
  formatEstimate,
  formatNumericString,
  formatTruncatedLabel,
  jsonPreview,
} from "../src/core/format";

test("numeric strings keep every digit and take grouping from the locale", () => {
  expect(formatNumericString("9007199254740993", "en-US")).toBe("9,007,199,254,740,993");
  expect(formatNumericString("-1.5", "en-US")).toBe("-1.5");
  expect(formatNumericString("10.50", "en-US")).toBe("10.50");
  expect(formatNumericString("1e+21", "en-US")).toBe("1e+21");
  expect(formatNumericString("nope", "en-US")).toBe("nope");
  const decimal = new Intl.NumberFormat("de-DE").formatToParts(1.1).find((part) => part.type === "decimal")?.value;
  expect(formatNumericString("1.5", "de-DE")).toBe(`1${decimal}5`);
  expect(formatNumericString("1234", "es")).toBe(new Intl.NumberFormat("es", { maximumFractionDigits: 0 }).format(1234));
  expect(formatNumericString("12345", "es")).toBe(new Intl.NumberFormat("es", { maximumFractionDigits: 0 }).format(12345));
  expect(formatNumericString("1234567", "en-IN")).toBe(new Intl.NumberFormat("en-IN", { maximumFractionDigits: 0 }).format(1234567));
  expect(formatNumericString("12345678901234", "en-IN")).toBe(new Intl.NumberFormat("en-IN", { maximumFractionDigits: 0 }).format(12345678901234));
  expect(formatNumericString("9007199254740993", "en-US")).toBe("9,007,199,254,740,993");
  expect(formatNumericString("9007199254740993", "en-IN")).toBe("9,00,71,99,25,47,40,993");
  expect(formatNumericString("10.50", "es")).toBe(`10${new Intl.NumberFormat("es").formatToParts(1.1).find((part) => part.type === "decimal")?.value}50`);
});

test("byte sizes use decimal units", () => {
  expect(formatBytes(48000, "en-US")).toBe("48 KB");
  expect(formatBytes(12300, "en-US")).toBe("12.3 KB");
  expect(formatBytes(10241, "en-US")).toBe("10.2 KB");
  expect(formatBytes(0, "en-US")).toBe("0 B");
  expect(formatBytes(999, "en-US")).toBe("999 B");
  expect(formatBytes(1000, "en-US")).toBe("1 KB");
  expect(formatBytes(1500, "en-US")).toBe("1.5 KB");
  expect(formatBytes(999_999, "en-US")).toBe("1 MB");
  expect(formatBytes(1_500_000, "en-US")).toBe("1.5 MB");
  expect(formatBytes(-1, "en-US")).toBe("—");
  expect(formatBytes(Number.NaN, "en-US")).toBe("—");
  const decimal = new Intl.NumberFormat("de-DE").formatToParts(1.1).find((part) => part.type === "decimal")?.value;
  expect(formatBytes(12300, "de-DE")).toBe(`12${decimal}3 KB`);
});

test("truncated label, estimate, and JSON preview", () => {
  expect(formatTruncatedLabel(48000, "en-US", "Truncated · {size}")).toBe("Truncated · 48 KB");
  expect(formatEstimate(340, "en-US")).toBe("≈ 340");
  expect(formatEstimate(12000, "en-US")).toBe("≈ 12,000");
  expect(formatEstimate(null, "en-US")).toBe("—");
  expect(jsonPreview({ n: 1, tags: ["a"] })).toEqual({ kind: "object", count: 2, text: "{…} 2 keys" });
  expect(jsonPreview([1, 2, 3]).text).toBe("[…] 3 items");
  expect(jsonPreview("hi")).toEqual({ kind: "scalar", text: '"hi"' });
  expect(jsonPreview(null)).toEqual({ kind: "scalar", text: "null" });
});

test("date hint is a UTC instant for At and Time columns", () => {
  expect(dateHint("createdAt", "1000000000000")).toBe(new Date(1_000_000_000_000).toISOString());
  expect(dateHint("createdAt", "1000000000000")).toMatch(/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$/);
  expect(dateHint("startTime", "1e12")).toBe(new Date(1e12).toISOString());
  expect(dateHint("createdAt", String(1e13))).not.toBeNull();
  expect(dateHint("createdAt", String(1e12 - 1))).toBeNull();
  expect(dateHint("createdAt", String(1e13 + 1))).toBeNull();
  expect(dateHint("amount", "1700000000000")).toBeNull();
  expect(dateHint("created_at", "1700000000000")).toBeNull();
  expect(dateHint("createdAt", "hello")).toBeNull();
});

test("base64 preview is the first 32 decoded bytes past 1 KB", () => {
  expect(base64Preview("abcd".repeat(256))).toBeNull();
  const raw = new Uint8Array(12300);
  for (let i = 0; i < raw.length; i += 1) raw[i] = i % 256;
  const text = Buffer.from(raw).toString("base64");
  const preview = base64Preview(text);
  expect(preview).not.toBeNull();
  expect(preview?.decodedBytes).toBe(12300);
  expect(preview?.hex).toBe(Buffer.from(raw.subarray(0, 32)).toString("hex"));
  expect(formatBase64Label(preview!, "en-US", "base64 · {size}")).toBe("base64 · 12.3 KB");
  expect(base64Preview(`${"not base64!".repeat(200)}`)).toBeNull();
});

test("cell text keeps stored numbers and compact JSON", () => {
  expect(cellText(null)).toBe("");
  expect(cellText(false)).toBe("false");
  expect(cellText({ t: "num", v: "9007199254740993" })).toBe("9007199254740993");
  expect(cellText({ t: "json", v: { n: 1 } })).toBe('{"n":1}');
  expect(cellText({ t: "trunc", preview: "abcd", bytes: 48000, sqlType: "text" })).toBe("abcd");
  expect(cellText({ t: "masked", kind: "secret" })).toBe("••••");
  expect(cellText({ t: "masked", kind: "secret", preview: "hunter2" })).toBe("••••");
  expect(cellText({ t: "masked", kind: "email", preview: "j•••@d•••.com" })).toBe("j•••@d•••.com");
  expect(cellText({ t: "masked", kind: "email" })).toBe("••••");
  expect(cellText({ t: "masked", kind: "email", preview: "jane@doe.com" })).toBe("••••");
  expect(cellText({ t: "masked", kind: "email", preview: "j•••@doe.com" })).toBe("••••");
  expect(cellText({ t: "masked", kind: "email", preview: "jj•••@d•••.com" })).toBe("••••");
  expect(formatCell({ t: "masked", kind: "email", preview: "j•••@d•••.com" }, "en-US")).toBe("j•••@d•••.com");
  expect(formatCell({ t: "num", v: "9007199254740993" }, "en-US")).toBe("9,007,199,254,740,993");
  expect(formatCell({ t: "json", v: { a: 1, b: 2 } }, "en-US")).toBe("{…} 2 keys");
});
