/**
 * CSV for "copy selected rows". The server export is a later route.
 *
 * RFC 4180: a field that contains `,`, `"`, CR, or LF is quoted, and each
 * `"` inside it is doubled. Records are separated by CRLF. The text is
 * UTF-8 with a leading BOM so a spreadsheet keeps the encoding.
 *
 * Formula injection: a field whose first character is `=`, `+`, `-`, `@`,
 * tab, CR, LF, or the full-width `＝＋－＠` is prefixed with `'`. A negative
 * number (`-1.5`) gets that prefix too. That is what stops a spreadsheet
 * from evaluating it.
 *
 * Cells use `cellText`: stored numeric strings, compact JSON, the truncation
 * preview. A masked cell stays masked (`••••` or the email preview). The
 * raw value is not in the cell. The screen rehydrates a truncated cell
 * through the row endpoint before calling this. More than {@link COPY_ROW_CAP}
 * rows throws.
 */

import type { Cell } from "./contract";
import { cellText } from "./format";

/** Copy selected rows stops here. The same cap as a later bulk edit. */
export const COPY_ROW_CAP = 500;

const FORMULA_START: ReadonlySet<string> = new Set(["=", "+", "-", "@", "\t", "\r", "\n", "＝", "＋", "－", "＠"]);

export function escapeCsvField(value: string): string {
  let text = value;
  const first = text[0];
  if (first !== undefined && FORMULA_START.has(first)) text = `'${text}`;
  if (/[",\r\n]/.test(text)) return `"${text.replace(/"/g, '""')}"`;
  return text;
}

export function rowsToCsv(columns: readonly string[], rows: readonly { cells: readonly Cell[] }[]): string {
  if (rows.length > COPY_ROW_CAP) {
    throw new RangeError(`copy is capped at ${COPY_ROW_CAP} rows`);
  }
  const lines = [columns.map((column) => escapeCsvField(column)).join(",")];
  for (const row of rows) {
    const fields: string[] = [];
    for (let i = 0; i < columns.length; i += 1) {
      const cell = row.cells[i];
      fields.push(escapeCsvField(cellText(cell === undefined ? null : cell)));
    }
    lines.push(fields.join(","));
  }
  return `\uFEFF${lines.join("\r\n")}`;
}
