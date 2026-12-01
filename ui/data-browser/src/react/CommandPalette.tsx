/**
 * ⌘K palette. Tables and columns. A pasted id opens that document in the
 * current table. There is no function runner here.
 */

import { useEffect, useMemo, useRef, useState } from "react";
import type { TableInfo } from "../core";
import type { Translate } from "./cells";
import type { DataBrowserUI } from "./slots";

export interface CommandPaletteProps {
  open: boolean;
  onClose: () => void;
  ui: DataBrowserUI;
  tx: Translate;
  tables: readonly TableInfo[];
  currentTable?: string;
  onTable: (name: string) => void;
  onColumn: (table: string, column: string) => void;
  onOpenId: (id: string) => void;
}

interface Hit {
  id: string;
  group: string;
  label: string;
  run: () => void;
}

export function CommandPalette(props: CommandPaletteProps) {
  const { ui, tx } = props;
  const [query, setQuery] = useState("");
  const [active, setActive] = useState(0);
  const inputRef = useRef<HTMLInputElement | null>(null);

  useEffect(() => {
    if (!props.open) return;
    setQuery("");
    setActive(0);
  }, [props.open]);

  const hits = useMemo(() => buildHits(props, query), [props, query]);

  if (!props.open) return null;
  const current = hits[Math.min(active, Math.max(hits.length - 1, 0))];

  function choose(hit: Hit | undefined) {
    if (!hit) return;
    hit.run();
    props.onClose();
  }

  return (
    <div className="vdb-palette-backdrop" role="presentation" onMouseDown={props.onClose}>
      <div
        role="dialog"
        aria-label={tx("palette.label")}
        className="vdb-palette"
        onMouseDown={(event) => event.stopPropagation()}
      >
        <input
          ref={inputRef}
          className="vdb-input"
          autoFocus
          aria-label={tx("palette.placeholder")}
          placeholder={tx("palette.placeholder")}
          value={query}
          onChange={(event) => {
            setQuery(event.target.value);
            setActive(0);
          }}
          onKeyDown={(event) => {
            if (event.key === "Escape") {
              event.preventDefault();
              event.stopPropagation();
              props.onClose();
              return;
            }
            if (event.key === "ArrowDown") {
              event.preventDefault();
              setActive((index) => Math.min(index + 1, Math.max(hits.length - 1, 0)));
            } else if (event.key === "ArrowUp") {
              event.preventDefault();
              setActive((index) => Math.max(index - 1, 0));
            } else if (event.key === "Enter") {
              event.preventDefault();
              choose(current);
            }
          }}
        />
        {hits.length === 0 ? (
          <p>{tx("palette.empty")}</p>
        ) : (
          <ul role="listbox" aria-label={tx("palette.label")}>
            {hits.map((hit, index) => (
              <li key={hit.id}>
                <button
                  type="button"
                  role="option"
                  aria-selected={index === active}
                  className="vdb-button vdb-button-ghost"
                  onMouseEnter={() => setActive(index)}
                  onClick={() => choose(hit)}
                >
                  <span className="vdb-palette-group">{hit.group}</span>
                  <span>{hit.label}</span>
                </button>
              </li>
            ))}
          </ul>
        )}
      </div>
    </div>
  );
}

function buildHits(props: CommandPaletteProps, raw: string): Hit[] {
  const query = raw.trim().toLowerCase();
  const hits: Hit[] = [];
  const tables = props.tables.filter((table) => query.length === 0 || table.name.toLowerCase().includes(query));
  for (const table of tables) {
    hits.push({
      id: `table:${table.name}`,
      group: props.tx("palette.tables"),
      label: table.name === "_documents" ? props.tx("tables.allDocuments") : table.name,
      run: () => props.onTable(table.name),
    });
  }
  const columnTables = query.length === 0 ? props.tables.filter((table) => table.name === props.currentTable) : props.tables;
  for (const table of columnTables) {
    for (const column of table.columns) {
      if (column.hiddenByDefault && query.length === 0) continue;
      if (query.length > 0 && !column.name.toLowerCase().includes(query) && !table.name.toLowerCase().includes(query)) continue;
      if (query.length > 0 && !`${table.name} ${column.name}`.toLowerCase().includes(query) && !column.name.toLowerCase().includes(query)) continue;
      hits.push({
        id: `column:${table.name}:${column.name}`,
        group: props.tx("palette.columns"),
        label: `${table.name} · ${column.name}`,
        run: () => props.onColumn(table.name, column.name),
      });
    }
  }
  if (query.length >= 4 && !props.tables.some((table) => table.name.toLowerCase() === query)) {
    hits.push({
      id: `id:${raw.trim()}`,
      group: props.tx("palette.open"),
      label: props.tx("palette.openId", { id: raw.trim() }),
      run: () => props.onOpenId(raw.trim()),
    });
  }
  return hits.slice(0, 40);
}
