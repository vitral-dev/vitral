/**
 * Docked inspector. Fields and JSON. It pushes the grid; it is not a modal,
 * so arrow keys can move through rows while this stays open.
 * Under a narrow viewport the screen puts the same body in the Sheet slot.
 */

import type { ReactNode } from "react";
import type { Cell, ColumnInfo, InspectorPane, RowResponse } from "../core";
import { maskJson } from "../core";
import { CellView, cellCacheKey, displayCell, type Translate } from "./cells";
import { JsonViewer } from "./JsonViewer";
import type { DataBrowserUI } from "./slots";

export interface InspectorProps {
  ui: DataBrowserUI;
  tx: Translate;
  locale: string;
  rowId?: string;
  columns: readonly ColumnInfo[];
  pageCells: ReadonlyMap<string, Cell>;
  detail: RowResponse | null;
  loading: boolean;
  error?: string;
  pane: InspectorPane;
  onPane: (pane: InspectorPane) => void;
  onClose: () => void;
  revealed: ReadonlyMap<string, Cell>;
  onReveal: (column: string) => void;
  canReveal: boolean;
  onCopy: (text: string) => void;
  /** Replaces the read-only fields and JSON while a write form is open. */
  editor?: ReactNode;
  /** Heading used for a new document, which has no server id. */
  heading?: string;
}

export function Inspector(props: InspectorProps) {
  const { ui, tx } = props;
  // Copy and the JSON pane stay masked. A reveal is only the field cell.
  const values = props.detail ? (maskJson(props.detail.values) as Record<string, unknown>) : null;
  return (
    <div className="vdb-inspector-body">
      <header className="vdb-inspector-head">
        <h2>{props.heading ?? props.rowId ?? tx("inspector.title")}</h2>
        <ui.Button variant="ghost" aria-label={tx("inspector.close")} onClick={props.onClose}>
          {tx("inspector.close")}
        </ui.Button>
      </header>
      {props.editor ? null : props.rowId ? (
        <div role="tablist" aria-label={tx("inspector.title")}>
          <Tab ui={ui} selected={props.pane === "fields"} label={tx("inspector.fields")} onSelect={() => props.onPane("fields")} />
          <Tab ui={ui} selected={props.pane === "json"} label={tx("inspector.json")} onSelect={() => props.onPane("json")} />
        </div>
      ) : (
        <p>{tx("inspector.empty")}</p>
      )}
      {props.loading ? (
        <p role="status" aria-busy="true">
          {tx("inspector.loading")}
        </p>
      ) : null}
      {props.error ? (
        <p role="alert" className="vdb-alert">
          {props.error}
        </p>
      ) : null}
      {props.editor}
      {!props.editor && props.rowId && props.pane === "fields" ? (
        <dl className="vdb-fields">
          {fieldNames(props.columns, props.detail?.values).map((name) => {
            const column = props.columns.find((item) => item.name === name);
            const raw = props.detail ? props.detail.values[name] : undefined;
            const override = props.rowId ? props.revealed.get(cellCacheKey(props.rowId, name)) : undefined;
            const cell = displayCell(name, raw, props.pageCells.get(name), override);
            return (
              <div key={name}>
                <dt>{name}</dt>
                <dd>
                  <CellView
                    column={name}
                    cell={cell}
                    locale={props.locale}
                    tx={tx}
                    ui={ui}
                    canReveal={props.canReveal}
                    onReveal={() => props.onReveal(name)}
                    refTable={column?.refTable}
                  />
                </dd>
              </div>
            );
          })}
        </dl>
      ) : null}
      {!props.editor && props.rowId && props.pane === "json" && values ? (
        <JsonViewer value={values} label={tx("inspector.json")} ui={ui} tx={tx} onCopy={props.onCopy} />
      ) : null}
      {props.detail && !props.editor ? (
        <div className="vdb-inspector-actions">
          <ui.Button variant="outline" onClick={() => props.onCopy(props.detail?.id ?? "")}>
            {tx("drawer.copyId")}
          </ui.Button>
          <ui.Button variant="outline" onClick={() => props.onCopy(JSON.stringify(values ?? {}))}>
            {tx("drawer.copyJson")}
          </ui.Button>
        </div>
      ) : null}
    </div>
  );
}

function Tab({ ui, selected, label, onSelect }: { ui: DataBrowserUI; selected: boolean; label: string; onSelect: () => void }) {
  return (
    <ui.Button variant={selected ? "default" : "ghost"} role="tab" aria-selected={selected} aria-label={label} onClick={onSelect}>
      {label}
    </ui.Button>
  );
}

function fieldNames(columns: readonly ColumnInfo[], values: Record<string, unknown> | undefined): string[] {
  const names = columns.map((column) => column.name);
  if (values) {
    for (const key of Object.keys(values)) {
      if (!names.includes(key)) names.push(key);
    }
  }
  return names;
}


