/**
 * Display helpers. Pass a locale; nothing here reads the runtime default.
 *
 * Numbers stay exact: grouping and the decimal separator come from `locale`,
 * and the digits are the ones in the string. Grouping uses
 * `Intl.NumberFormat` on the integer part when that part is a safe integer.
 * A longer integer keeps every digit and follows the same locale grouping
 * sizes. CSV uses `cellText` (the stored form). `formatCell` is the
 * on-screen form.
 *
 * A date hint is a UTC ISO instant, not a local time. It applies to a numeric
 * column whose name ends in `At` or `Time` and whose value is a whole number
 * of milliseconds from 1e12 through 1e13.
 */

import type { Cell } from "./contract";
import { splitNumericLiteral } from "./filters";
import { maskedDisplay } from "./mask";

const BYTE_UNITS = ["B", "KB", "MB", "GB", "TB", "PB"] as const;
const DATE_HINT_MIN = 1_000_000_000_000;
const DATE_HINT_MAX = 10_000_000_000_000;

/**
 * Stored text of a cell. Numbers are the decimal string. JSON is compact.
 * A trunc cell is its preview. A masked cell is the mask, never a raw value.
 */
export function cellText(cell: Cell): string {
  if (cell === null) return "";
  if (typeof cell === "string") return cell;
  if (typeof cell === "boolean") return cell ? "true" : "false";
  if (cell.t === "num") return cell.v;
  if (cell.t === "json") return formatJsonCompact(cell.v);
  if (cell.t === "trunc") return cell.preview;
  return maskedDisplay(cell);
}

/** On-screen text. Numeric cells are grouped for `locale`. */
export function formatCell(cell: Cell, locale: string): string {
  if (cell !== null && typeof cell === "object" && cell.t === "num") return formatNumericString(cell.v, locale);
  if (cell !== null && typeof cell === "object" && cell.t === "json") return jsonPreview(cell.v).text;
  return cellText(cell);
}

export function formatJsonCompact(value: unknown): string {
  try {
    const text = JSON.stringify(value);
    return text === undefined ? "" : text;
  } catch {
    return "";
  }
}

export interface JsonPreview {
  kind: "object" | "array" | "scalar";
  count?: number;
  text: string;
}

/**
 * One-line preview. Object and array counts use the English words from the
 * plan (`keys`, `items`). The React layer can substitute translated words
 * from `count` when it renders.
 */
export function jsonPreview(value: unknown): JsonPreview {
  if (Array.isArray(value)) {
    return { kind: "array", count: value.length, text: `[…] ${value.length} items` };
  }
  if (value !== null && typeof value === "object") {
    const count = Object.keys(value).length;
    return { kind: "object", count, text: `{…} ${count} keys` };
  }
  return { kind: "scalar", text: formatJsonCompact(value) };
}

/**
 * Group the integer part and swap in the locale's decimal separator.
 * A string that is not a numeric literal is returned unchanged.
 * The integer digits are never replaced, so a value past `Number.MAX_SAFE_INTEGER`
 * stays exact.
 */
export function formatNumericString(value: string, locale: string): string {
  const parts = splitNumericLiteral(value);
  if (!parts) return value;
  let out = parts.sign + groupDigits(parts.digits, locale);
  if (parts.fraction !== undefined) out += decimalSeparator(locale) + parts.fraction;
  if (parts.exponent !== undefined) out += parts.exponent;
  return out;
}

/**
 * Decimal units (1000), so 48000 bytes is `48 KB`. One fraction digit under 100
 * when the scaled value is not whole. Not a finite number, or negative, is `—`.
 */
export function formatBytes(bytes: number, locale: string): string {
  if (!Number.isFinite(bytes) || bytes < 0) return "—";
  let unit = 0;
  let value = Math.round(bytes);
  while (value >= 1000 && unit < BYTE_UNITS.length - 1) {
    value /= 1000;
    unit += 1;
  }
  let tenths = Math.round(value * 10);
  if (tenths >= 10_000 && unit < BYTE_UNITS.length - 1) {
    tenths = Math.round(tenths / 1000);
    unit += 1;
  }
  const whole = Math.trunc(tenths / 10);
  const frac = Math.abs(tenths % 10);
  const body = frac === 0 || whole >= 100 ? String(whole) : `${whole}${decimalSeparator(locale)}${frac}`;
  const name = BYTE_UNITS[unit] ?? "PB";
  return `${body} ${name}`;
}

/** `Truncated · 48 KB` once `template` contains `{size}`. */
export function formatTruncatedLabel(bytes: number, locale: string, template: string): string {
  return template.replaceAll("{size}", formatBytes(bytes, locale));
}

/** Rough catalog figure. `null` (no estimate) is `—`. */
export function formatEstimate(value: number | null, locale: string): string {
  if (value === null || !Number.isFinite(value)) return "—";
  const count = new Intl.NumberFormat(locale, { maximumFractionDigits: 0 }).format(Math.trunc(value));
  return `≈ ${count}`;
}

export function formatCount(value: number, locale: string): string {
  if (!Number.isFinite(value)) return "—";
  return new Intl.NumberFormat(locale, { maximumFractionDigits: 0 }).format(Math.trunc(value));
}

/**
 * ISO-8601 UTC tooltip, or `null` when the column or the value is not a
 * millisecond instant in range. Both ends are inclusive.
 */
export function dateHint(columnName: string, value: string): string | null {
  if (!columnName.endsWith("At") && !columnName.endsWith("Time")) return null;
  if (!splitNumericLiteral(value)) return null;
  const ms = Number(value);
  if (!Number.isSafeInteger(ms) || ms < DATE_HINT_MIN || ms > DATE_HINT_MAX) return null;
  return new Date(ms).toISOString();
}

export interface Base64Preview {
  decodedBytes: number;
  /** First 32 decoded bytes, lowercase hex, no separators. */
  hex: string;
}

const BASE64_RE = /^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/;

/**
 * A string longer than 1024 characters that is standard base64.
 * `null` otherwise. This is a display hint, same as masking: not a type.
 */
export function base64Preview(text: string): Base64Preview | null {
  if (text.length <= 1024 || !BASE64_RE.test(text)) return null;
  let binary: string;
  try {
    binary = atob(text);
  } catch {
    return null;
  }
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
  return { decodedBytes: bytes.length, hex: toHex(bytes, 32) };
}

/** `base64 · 12.3 KB` once `template` contains `{size}`. */
export function formatBase64Label(preview: Base64Preview, locale: string, template: string): string {
  return template.replaceAll("{size}", formatBytes(preview.decodedBytes, locale));
}

interface Grouping {
  primary: number;
  secondary: number;
  /** Group only when the integer has at least `primary + minimumGroupingDigits` digits. */
  minimumGroupingDigits: number;
  separator: string;
}

const groupingCache = new Map<string, Grouping>();

function groupDigits(digits: string, locale: string): string {
  if (/^(?:0|[1-9]\d*)$/.test(digits)) {
    const value = Number(digits);
    if (Number.isSafeInteger(value) && String(value) === digits) {
      const grouped = groupFromParts(digits, locale, value);
      if (grouped !== null) return grouped;
    }
  }
  return groupBySpec(digits, groupingSpec(locale));
}

/** `Intl` decides the groups. The characters written are the original digits. */
function groupFromParts(digits: string, locale: string, value: number): string | null {
  const parts = new Intl.NumberFormat(locale, { maximumFractionDigits: 0 }).formatToParts(value);
  let out = "";
  let index = 0;
  for (const part of parts) {
    if (part.type === "group") {
      out += part.value;
      continue;
    }
    if (part.type !== "integer") continue;
    const width = part.value.length;
    if (index + width > digits.length) return null;
    out += digits.slice(index, index + width);
    index += width;
  }
  if (index !== digits.length) return null;
  return out;
}

function groupBySpec(digits: string, spec: Grouping): string {
  if (!spec.separator || spec.primary < 1 || spec.secondary < 1) return digits;
  if (digits.length < spec.primary + spec.minimumGroupingDigits) return digits;
  const parts: string[] = [];
  let end = digits.length;
  const first = Math.max(0, end - spec.primary);
  parts.push(digits.slice(first, end));
  end = first;
  while (end > 0) {
    const start = Math.max(0, end - spec.secondary);
    parts.push(digits.slice(start, end));
    end = start;
  }
  return parts.reverse().join(spec.separator);
}

function groupingSpec(locale: string): Grouping {
  const cached = groupingCache.get(locale);
  if (cached) return cached;
  const spec = detectGrouping(locale);
  groupingCache.set(locale, spec);
  return spec;
}

function detectGrouping(locale: string): Grouping {
  const fmt = new Intl.NumberFormat(locale, { maximumFractionDigits: 0 });
  const parts = fmt.formatToParts(12_345_678_901_234);
  const segs: string[] = [];
  let separator = "";
  for (const part of parts) {
    if (part.type === "integer") segs.push(part.value);
    else if (part.type === "group" && separator === "") separator = part.value;
  }
  const none: Grouping = { primary: 3, secondary: 3, minimumGroupingDigits: 1_000_000, separator: "" };
  if (separator === "" || segs.length < 2) return none;
  const primary = segs[segs.length - 1]?.length ?? 3;
  const secondary = segs[segs.length - 2]?.length ?? primary;
  if (primary < 1 || secondary < 1) return none;
  let minimumGroupingDigits = 1;
  let found = false;
  for (let width = primary; width <= primary + 8; width += 1) {
    const sample = 10 ** (width - 1);
    const grouped = fmt.formatToParts(sample).some((part) => part.type === "group");
    if (grouped) {
      minimumGroupingDigits = width - primary;
      found = true;
      break;
    }
  }
  if (!found) return none;
  return { primary, secondary, minimumGroupingDigits, separator };
}

function decimalSeparator(locale: string): string {
  const part = new Intl.NumberFormat(locale).formatToParts(1.1).find((item) => item.type === "decimal");
  return part?.value ?? ".";
}

function toHex(bytes: Uint8Array, max: number): string {
  const n = Math.min(max, bytes.length);
  let out = "";
  for (let i = 0; i < n; i += 1) {
    const byte = bytes[i] ?? 0;
    out += byte.toString(16).padStart(2, "0");
  }
  return out;
}
