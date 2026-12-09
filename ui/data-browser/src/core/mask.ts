/**
 * Mask rows before they leave the console server.
 *
 * The engine does not emit `{t:"masked"}`. `maskPage` and `maskRowResponse`
 * rewrite engine cells so a later console server can apply the mask
 * before it responds. The browser then receives the mask and not the raw
 * value. Reveal is a separate server call. This helper has no flag that
 * puts the raw value back.
 *
 * Against the admin token, and in OSS until the engine masks, the value has
 * already reached the caller. That path is UX hygiene, not a security boundary against the admin token.
 *
 * Secret names use a substring regex as the baseline:
 * `/(pass(word)?|secret|token|api_?key|private_?key|otp|totp|ssn|cvv)/i`.
 * Lowercase compounds such as `passwordhash` and `accesstoken` match.
 * Two narrow exceptions sit on top of that match. A trailing metric segment
 * (`count`, `counts`, `total`, `length`, `size`, `used`) keeps
 * `tokenCount` and `tokensUsed` visible. The words `compass`, `passport`,
 * and `tokenizer` are removed before the regex runs, so those names stay
 * visible and `passwordcompass` does not.
 *
 * Names that still match, and usually should not: `secretSauce`, `passRate`,
 * `tokenId`, `otpEnabled`, `emailStatus`. A later `sensitive` flag on
 * `defineTable` is the real fix.
 *
 * Emails match the name (`email`, `correo`, `e-mail`) or a value that is
 * only an email address. The preview is `j•••@d•••.com` (first character of
 * the local part, first character of the first domain label, last label).
 * A secret name wins over an email-shaped value. System columns `id`,
 * `tenantId`, and `table` are not masked by value shape.
 *
 * `maskJson` walks objects and arrays. A secret key is replaced entirely,
 * at any depth. An email-shaped string is masked the same way. `json` cells
 * (including `_doc` and `v.object` fields) go through it. A `trunc` preview
 * is rewritten when it is complete JSON. When the preview is cut off and
 * still contains a matching key or an email, the whole preview is masked.
 *
 * Phone, CURP, RFC, and card numbers are not in the v1 list. They stay behind
 * `OPT_IN_NAME_PATTERNS`, which is off unless a caller passes it.
 */

import type { Cell, MaskedCell, RowResponse, RowsResponse, SqlType } from "./contract";

/** Full mask for a secret. Four bullets, so the length is not leaked. */
export const SECRET_MASK = "••••";

/** Substring match. Documented exceptions are applied on top. */
export const SECRET_NAME_PATTERN = /pass(?:word)?|secret|token|api_?key|private_?key|otp|totp|ssn|cvv/i;

/**
 * Not applied unless `MaskOptions.extraNamePatterns` lists them.
 * Off by default. Not part of the v1 list or the email rule.
 */
export const OPT_IN_NAME_PATTERNS = ["phone", "telephone", "tel", "mobile", "curp", "rfc", "card", "cvc"] as const;

/**
 * The v1 regex matches these. A metric suffix, or one of the three words,
 * keeps the name visible.
 */
export const AVOIDED_NAME_HITS = ["compass", "passport", "tokenizer", "tokenCount", "tokensUsed", "passwordLength", "apiKeyCount"] as const;

/** This matcher still hides these. Hygiene, not a boundary. */
export const KNOWN_NAME_HITS = ["secretSauce", "passRate", "tokenId", "otpEnabled", "emailStatus"] as const;

const METRIC_SUFFIX = new Set(["count", "counts", "total", "length", "size", "used"]);

/** Removed before the v1 regex so the embedded `pass` or `token` does not hide the name. */
const NAME_EXCEPTIONS = ["passport", "compass", "tokenizer"] as const;

const SECRET_WORD = /^(?:pass(?:word)?|passwd|secret|token|otp|totp|ssn|cvv|apikey|privatekey)s?$/;

const EMAIL_WORD = /^(?:email|correo)s?$/;

/** Whole value, not an email mentioned inside a sentence. */
const EMAIL_VALUE = /^[^\s@]{1,64}@[^\s@]+\.[^\s@]{2,}$/;

/**
 * The only email preview `maskedDisplay` will show.
 * One character, three bullets, `@`, one character, three bullets, `.`, last label.
 */
const MASKED_EMAIL_PREVIEW = /^[^\s@]\u2022{3}@[^\s@]\u2022{3}\.[^\s@.]{2,}$/u;

/** Value-shaped emails on these columns stay visible. An app may use an email as a tenant. */
const SYSTEM_COLUMNS = new Set(["id", "tenantId", "table"]);

export interface MaskOptions {
  /** Whole-segment (or adjacent-segment) names. Ignored when omitted or empty. */
  extraNamePatterns?: readonly string[];
}

export function columnSegments(name: string): string[] {
  const spaced = name.replace(/([a-z0-9])([A-Z])/g, "$1 $2").replace(/([A-Z]+)([A-Z][a-z])/g, "$1 $2");
  return spaced
    .split(/[^A-Za-z0-9]+/)
    .map((part) => part.toLowerCase())
    .filter((part) => part.length > 0);
}

export function isSecretColumn(name: string): boolean {
  if (hasMetricSuffix(name)) return false;
  const text = stripNameExceptions(name);
  if (hasSecretPattern(text)) return true;
  return segmentSecret(text);
}

export function isEmailColumn(name: string): boolean {
  const parts = columnSegments(name);
  if (parts.length === 0 || metricTail(parts)) return false;
  if (parts.some((part) => EMAIL_WORD.test(stripDigits(part)))) return true;
  for (let i = 0; i < parts.length - 1; i += 1) {
    const left = parts[i];
    const right = parts[i + 1];
    if (left === "e" && right !== undefined && (stripDigits(right) === "mail" || stripDigits(right) === "mails")) return true;
  }
  return false;
}

/**
 * `jane@doe.com` → `j•••@d•••.com`. `null` when the whole string is not an email.
 * The last domain label stays visible. The rest of the address does not.
 */
export function partialEmail(value: string): string | null {
  const text = value.trim();
  if (!EMAIL_VALUE.test(text)) return null;
  const at = text.lastIndexOf("@");
  const local = text.slice(0, at);
  const domain = text.slice(at + 1);
  const labels = domain.split(".");
  const firstLabel = labels[0];
  const lastLabel = labels[labels.length - 1];
  if (!local || !firstLabel || !lastLabel) return null;
  const localChar = [...local][0];
  const hostChar = [...firstLabel][0];
  if (!localChar || !hostChar) return null;
  return `${localChar}•••@${hostChar}•••.${lastLabel}`;
}

/**
 * Text to put on screen, on the clipboard, and in CSV.
 * A secret preview is ignored. An email preview is used only when it is
 * exactly `X•••@Y•••.tld`, so a raw address cannot ride along in `preview`.
 */
export function maskedDisplay(cell: MaskedCell): string {
  if (cell.kind === "email" && cell.preview !== undefined && isMaskedEmailPreview(cell.preview)) return cell.preview;
  return SECRET_MASK;
}

/** One cell. Already-masked input is returned without a raw preview. `null` stays `null`. */
export function maskCell(column: string, cell: Cell, options?: MaskOptions): Cell {
  if (isMasked(cell)) return sanitizeMasked(cell);
  if (cell === null) return null;
  if (isSecretColumn(column) || matchesExtra(column, options?.extraNamePatterns)) {
    return { t: "masked", kind: "secret" };
  }
  if (isEmailColumn(column)) return maskEmailCell(cell);
  if (isJsonCell(cell)) {
    if (isSystemColumn(column) && typeof cell.v === "string") return cell;
    return { t: "json", v: maskJson(cell.v, options) };
  }
  if (isTruncCell(cell)) return maskTruncCell(column, cell, options);
  if (!isSystemColumn(column)) {
    const preview = typeof cell === "string" ? partialEmail(cell) : null;
    if (preview) return { t: "masked", kind: "email", preview };
  }
  return cell;
}

export function maskCells(columns: readonly string[], cells: readonly Cell[], options?: MaskOptions): Cell[] {
  return cells.map((cell, index) => maskCell(columns[index] ?? "", cell, options));
}

/** Rows in, masked cells out. The shape the console server applies before it responds. */
export function maskRows<R extends { cells: readonly Cell[] }>(
  columns: readonly string[],
  rows: readonly R[],
  options?: MaskOptions,
): R[] {
  return rows.map((row) => ({ ...row, cells: maskCells(columns, row.cells, options) }));
}

export function maskPage(page: RowsResponse, options?: MaskOptions): RowsResponse {
  return {
    columns: page.columns,
    nextCursor: page.nextCursor,
    elapsedMs: page.elapsedMs,
    rows: maskRows(page.columns, page.rows, options),
  };
}

/**
 * `GET …/rows/{id}`. Masks `values` (the drawer and "Load full value").
 * `id` and `tenantId` on the envelope stay as they are, including when the
 * tenant is an email address.
 */
export function maskRowResponse(row: RowResponse, options?: MaskOptions): RowResponse {
  const values = maskJson(row.values, options);
  return {
    id: row.id,
    tenantId: row.tenantId,
    bytes: row.bytes,
    values: isPlainObject(values) ? values : {},
  };
}

/**
 * Mask by key at any depth. A secret key's value is replaced with `••••`
 * and is not walked. Email-shaped strings are masked. Arrays are walked.
 * The result does not contain the original secret.
 */
export function maskJson(value: unknown, options?: MaskOptions): unknown {
  return maskJsonValue(value, undefined, options);
}

function maskJsonValue(value: unknown, key: string | undefined, options: MaskOptions | undefined): unknown {
  if (key !== undefined && (isSecretColumn(key) || matchesExtra(key, options?.extraNamePatterns))) {
    return SECRET_MASK;
  }
  if (key !== undefined && isEmailColumn(key)) {
    if (typeof value === "string") return partialEmail(value) ?? SECRET_MASK;
    return SECRET_MASK;
  }
  if (Array.isArray(value)) return value.map((item) => maskJsonValue(item, undefined, options));
  if (isPlainObject(value)) {
    const out: Record<string, unknown> = {};
    for (const childKey of Object.keys(value)) {
      Object.defineProperty(out, childKey, {
        value: maskJsonValue(value[childKey], childKey, options),
        enumerable: true,
        writable: true,
        configurable: true,
      });
    }
    return out;
  }
  if (typeof value === "string") {
    if (key !== undefined && isSystemColumn(key)) return value;
    return partialEmail(value) ?? value;
  }
  return value;
}

type TruncCell = { t: "trunc"; preview: string; bytes: number; sqlType: SqlType };

function maskTruncCell(column: string, cell: TruncCell, options: MaskOptions | undefined): Cell {
  const system = isSystemColumn(column);
  const whole = partialEmail(cell.preview);
  if (whole && !system) return { t: "masked", kind: "email", preview: whole };
  const rewritten = rewriteTruncPreview(cell.preview, options, system);
  if (rewritten === cell.preview) return cell;
  if (rewritten === null) return { ...cell, preview: SECRET_MASK };
  return { ...cell, preview: rewritten };
}

/**
 * Complete JSON is masked with `maskJson`. A cut-off preview that still
 * contains a matching key or an email is replaced entirely (`null`).
 * On a system column, an email-shaped preview is left as-is.
 */
function rewriteTruncPreview(preview: string, options: MaskOptions | undefined, system: boolean): string | null {
  const parsed = tryParseJson(preview);
  if (parsed.ok) {
    const masked = system && typeof parsed.value === "string" ? parsed.value : maskJson(parsed.value, options);
    if (JSON.stringify(masked) === JSON.stringify(parsed.value)) return preview;
    return JSON.stringify(masked);
  }
  if (previewHasSensitiveContent(preview, options, system)) return null;
  return preview;
}

function previewHasSensitiveContent(preview: string, options: MaskOptions | undefined, system: boolean): boolean {
  if (!system && hasEmailSubstring(preview)) return true;
  const re = /"((?:\\.|[^"\\])*)"\s*:/g;
  for (const match of preview.matchAll(re)) {
    const raw = match[1] ?? "";
    let key: string;
    try {
      const parsed = JSON.parse(`"${raw}"`);
      if (typeof parsed !== "string") return true;
      key = parsed;
    } catch {
      return true;
    }
    if (isSecretColumn(key) || isEmailColumn(key) || matchesExtra(key, options?.extraNamePatterns)) return true;
  }
  return false;
}

function hasEmailSubstring(preview: string): boolean {
  return /[^\s@"']{1,64}@[^\s@"']+\.[^\s@"']{2,}/.test(preview);
}

function tryParseJson(text: string): { ok: true; value: unknown } | { ok: false } {
  try {
    return { ok: true, value: JSON.parse(text) };
  } catch {
    return { ok: false };
  }
}

function maskEmailCell(cell: Cell): MaskedCell {
  const preview = emailPreviewOf(cell);
  const masked: MaskedCell = { t: "masked", kind: "email" };
  if (preview) masked.preview = preview;
  return masked;
}

function sanitizeMasked(cell: MaskedCell): MaskedCell {
  if (cell.kind === "secret") return { t: "masked", kind: "secret" };
  if (cell.preview !== undefined && isMaskedEmailPreview(cell.preview)) {
    return { t: "masked", kind: "email", preview: cell.preview };
  }
  return { t: "masked", kind: "email" };
}

function isMaskedEmailPreview(preview: string): boolean {
  return MASKED_EMAIL_PREVIEW.test(preview);
}

function isMasked(cell: Cell): cell is MaskedCell {
  return cell !== null && typeof cell === "object" && cell.t === "masked";
}

function isJsonCell(cell: Cell): cell is { t: "json"; v: unknown } {
  return cell !== null && typeof cell === "object" && cell.t === "json";
}

function isTruncCell(cell: Cell): cell is TruncCell {
  return cell !== null && typeof cell === "object" && cell.t === "trunc";
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isSystemColumn(name: string): boolean {
  return SYSTEM_COLUMNS.has(name);
}

function emailPreviewOf(cell: Cell): string | null {
  if (typeof cell === "string") return partialEmail(cell);
  if (typeof cell === "object" && cell !== null && cell.t === "trunc") return partialEmail(cell.preview);
  if (typeof cell === "object" && cell !== null && cell.t === "json" && typeof cell.v === "string") return partialEmail(cell.v);
  return null;
}

function hasSecretPattern(text: string): boolean {
  return new RegExp(SECRET_NAME_PATTERN.source, "i").test(text);
}

function stripNameExceptions(name: string): string {
  let text = name;
  for (const word of NAME_EXCEPTIONS) text = text.replace(new RegExp(word, "ig"), "");
  return text;
}

function hasMetricSuffix(name: string): boolean {
  return metricTail(columnSegments(name));
}

function segmentSecret(name: string): boolean {
  const parts = columnSegments(name);
  if (parts.length === 0 || metricTail(parts)) return false;
  if (parts.some((part) => SECRET_WORD.test(stripDigits(part)))) return true;
  for (let i = 0; i < parts.length - 1; i += 1) {
    const left = parts[i];
    const right = parts[i + 1];
    if (left !== undefined && right !== undefined && secretPair(left, right)) return true;
  }
  return false;
}

function matchesExtra(name: string, patterns: readonly string[] | undefined): boolean {
  if (!patterns || patterns.length === 0) return false;
  const parts = columnSegments(name);
  if (parts.length === 0 || metricTail(parts)) return false;
  for (const pattern of patterns) {
    const needle = columnSegments(pattern);
    if (needle.length > 0 && containsSequence(parts, needle)) return true;
  }
  return false;
}

function containsSequence(parts: readonly string[], needle: readonly string[]): boolean {
  if (needle.length > parts.length) return false;
  for (let i = 0; i <= parts.length - needle.length; i += 1) {
    let matches = true;
    for (let j = 0; j < needle.length; j += 1) {
      if (parts[i + j] !== needle[j]) {
        matches = false;
        break;
      }
    }
    if (matches) return true;
  }
  return false;
}

function metricTail(parts: readonly string[]): boolean {
  if (parts.length < 2) return false;
  const last = parts[parts.length - 1];
  return last !== undefined && METRIC_SUFFIX.has(stripDigits(last));
}

function secretPair(left: string, right: string): boolean {
  const key = stripDigits(right);
  return (key === "key" || key === "keys") && (left === "api" || left === "private");
}

function stripDigits(segment: string): string {
  return segment.replace(/\d+$/, "");
}
