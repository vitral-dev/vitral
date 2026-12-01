/**
 * Collapsible JSON tree. Children render when the node is open.
 * Arrays longer than {@link JSON_PAGE} ask before showing the rest.
 */

import { useState } from "react";
import type { Translate } from "./cells";
import { JSON_PAGE } from "./query";
import type { DataBrowserUI } from "./slots";

export interface JsonViewerProps {
  value: unknown;
  label: string;
  ui: DataBrowserUI;
  tx: Translate;
  onCopy: (text: string) => void;
}

export function JsonViewer(props: JsonViewerProps) {
  return (
    <div className="vdb-json" aria-label={props.label}>
      <JsonNode {...props} value={props.value} path="$" startOpen />
    </div>
  );
}

function JsonNode({
  value,
  path,
  startOpen,
  ui,
  tx,
  onCopy,
}: JsonViewerProps & { value: unknown; path: string; startOpen: boolean }) {
  const complex = Array.isArray(value) || (value !== null && typeof value === "object");
  const [open, setOpen] = useState(startOpen);
  const [limit, setLimit] = useState(JSON_PAGE);
  if (!complex) {
    return (
      <div className="vdb-json-leaf">
        <span className="vdb-mono">{path}</span>
        <span className="vdb-mono">{scalarText(value)}</span>
        <ui.Button variant="ghost" onClick={() => onCopy(path)}>
          {tx("json.copyPath")}
        </ui.Button>
        <ui.Button variant="ghost" onClick={() => onCopy(scalarText(value))}>
          {tx("json.copyValue")}
        </ui.Button>
      </div>
    );
  }
  const entries = Array.isArray(value)
    ? value.map((item, index) => [`[${index}]`, item] as const)
    : Object.entries(value as Record<string, unknown>).map(([key, item]) => [`.${key}`, item] as const);
  const shown = entries.slice(0, limit);
  return (
    <div className="vdb-json-node">
      <ui.Button variant="ghost" aria-expanded={open} aria-label={tx(open ? "json.collapse" : "json.expand", { path })} onClick={() => setOpen((current) => !current)}>
        <span className="vdb-mono">{path}</span>
        <span>{Array.isArray(value) ? tx("cell.jsonItems", { count: value.length }) : tx("cell.jsonKeys", { count: entries.length })}</span>
      </ui.Button>
      <ui.Button variant="ghost" onClick={() => onCopy(path)}>
        {tx("json.copyPath")}
      </ui.Button>
      {open ? (
        <div className="vdb-json-children">
          {shown.map(([suffix, item]) => (
            <JsonNode key={`${path}${suffix}`} value={item} path={`${path}${suffix}`} startOpen={false} ui={ui} tx={tx} onCopy={onCopy} label="" />
          ))}
          {entries.length > limit ? (
            <ui.Button variant="outline" onClick={() => setLimit((current) => current + JSON_PAGE)}>
              {tx("json.more", { count: entries.length - limit })}
            </ui.Button>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}

function scalarText(value: unknown): string {
  if (typeof value === "string") return value;
  if (value === undefined) return "";
  const text = JSON.stringify(value);
  return text ?? "";
}
