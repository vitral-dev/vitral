/**
 * One grid or inspector cell. Masks and truncation are text, not color.
 * A masked cell shows the bullet mask (or the partial email) and Reveal.
 * Reveal calls the adapter. It does not put back a value the page already hid.
 */

import type { Cell, MaskedCell } from "../core";
import {
  base64Preview,
  dateHint,
  formatBase64Label,
  formatCell,
  formatTruncatedLabel,
  jsonPreview,
  maskCell,
  maskedDisplay,
} from "../core";
import { isMaskedCell, jsonToCell } from "./query";
import type { DataBrowserUI } from "./slots";

export type Translate = (key: string, vars?: Record<string, string | number>) => string;

export interface CellViewProps {
  column: string;
  cell: Cell;
  locale: string;
  tx: Translate;
  ui: DataBrowserUI;
  onLoadFull?: () => void;
  onReveal?: () => void;
  canReveal?: boolean;
  onOpenRef?: () => void;
  refTable?: string;
}

export function CellView({ column, cell, locale, tx, ui, onLoadFull, onReveal, canReveal, onOpenRef, refTable }: CellViewProps) {
  if (cell === null) return <span className="vdb-empty">{tx("cell.empty")}</span>;
  if (isMaskedCell(cell)) return <MaskedView column={column} cell={cell} tx={tx} ui={ui} onReveal={onReveal} canReveal={canReveal} />;
  if (typeof cell === "object" && cell.t === "trunc") {
    return (
      <span className="vdb-trunc">
        <span className="vdb-ellipsis">{cell.preview}</span>
        <ui.Badge variant="outline">{formatTruncatedLabel(cell.bytes, locale, tx("cell.truncated"))}</ui.Badge>
        {onLoadFull ? (
          <ui.Button variant="ghost" onClick={onLoadFull}>
            {tx("cell.loadFull")}
          </ui.Button>
        ) : null}
      </span>
    );
  }
  if (typeof cell === "object" && cell.t === "json") return <JsonCell value={cell.v} column={column} tx={tx} />;
  if (typeof cell === "object" && cell.t === "num") {
    const hint = dateHint(column, cell.v);
    return (
      <span className="vdb-num" title={hint ?? undefined}>
        {formatCell(cell, locale)}
      </span>
    );
  }
  if (typeof cell === "string") {
    const encoded = base64Preview(cell);
    if (encoded) {
      return (
        <span className="vdb-mono" title={encoded.hex}>
          {formatBase64Label(encoded, locale, tx("cell.base64"))}
        </span>
      );
    }
    if (onOpenRef && refTable) {
      return (
        <ui.Button variant="ghost" onClick={onOpenRef}>
          {cell}
          <span className="vdb-sr">{tx("cell.openRef", { table: refTable })}</span>
        </ui.Button>
      );
    }
    return <span className="vdb-ellipsis">{cell}</span>;
  }
  return <span>{formatCell(cell, locale)}</span>;
}

function MaskedView({
  column,
  cell,
  tx,
  ui,
  onReveal,
  canReveal,
}: {
  column: string;
  cell: MaskedCell;
  tx: Translate;
  ui: DataBrowserUI;
  onReveal?: () => void;
  canReveal?: boolean;
}) {
  const label = cell.kind === "email" ? tx("cell.maskedEmail") : tx("cell.masked");
  return (
    <span className="vdb-mask">
      <span className="vdb-mono" aria-hidden="true">
        {maskedDisplay(cell)}
      </span>
      <span className="vdb-sr">{label}</span>
      <ui.Button variant="ghost" onClick={onReveal} disabled={!canReveal || !onReveal} aria-label={tx("cell.revealColumn", { column })}>
        {tx("cell.reveal")}
      </ui.Button>
    </span>
  );
}

function JsonCell({ value, column, tx }: { value: unknown; column: string; tx: Translate }) {
  if (/vector|embedding/i.test(column) && Array.isArray(value) && value.length > 0 && value.every((item) => typeof item === "number")) {
    return <span className="vdb-mono">{tx("cell.vector", { count: value.length })}</span>;
  }
  const preview = jsonPreview(value);
  if (preview.kind === "array") return <span className="vdb-mono">{tx("cell.jsonItems", { count: preview.count ?? 0 })}</span>;
  if (preview.kind === "object") return <span className="vdb-mono">{tx("cell.jsonKeys", { count: preview.count ?? 0 })}</span>;
  return <span className="vdb-mono">{preview.text}</span>;
}

export function cellCacheKey(rowId: string, column: string): string {
  return `${rowId}\u0000${column}`;
}

/**
 * A loaded row value wins over a truncated page cell.
 * Secret and email columns are masked again here. While `row()` is in
 * flight, or after it fails, the inspector still has only the page cell,
 * so that cell is masked too. An override is a value just revealed.
 */
export function displayCell(column: string, raw: unknown, pageCell: Cell | undefined, override: Cell | undefined): Cell {
  if (override) return override;
  if (raw !== undefined) return maskCell(column, jsonToCell(raw));
  if (pageCell === undefined) return null;
  return maskCell(column, pageCell);
}
