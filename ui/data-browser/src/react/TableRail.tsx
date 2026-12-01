/**
 * Grouped table rail. Search is local. `/` focuses it from the screen.
 * `access: "hidden"` is never listed, even if a group still contains it.
 * System tables (`read_only`, `redacted`, or a protected name) show a lock
 * label, not a control that edits them.
 */

import type { TableInfo } from "../core";
import { formatCount } from "../core";
import type { Translate } from "./cells";
import type { TableGroupId } from "./query";
import type { DataBrowserUI } from "./slots";

export interface RailGroups {
  schema: readonly TableInfo[];
  undeclared: readonly TableInfo[];
  system: readonly TableInfo[];
}

export interface TableRailProps {
  ui: DataBrowserUI;
  tx: Translate;
  locale: string;
  groups: RailGroups;
  selected?: string;
  query: string;
  onQuery: (value: string) => void;
  searchId: string;
  onSelect: (name: string) => void;
}

const ORDER: readonly { id: TableGroupId; label: string }[] = [
  { id: "schema", label: "tables.withSchema" },
  { id: "undeclared", label: "tables.undeclared" },
  { id: "system", label: "tables.system" },
];

/** A hidden table stays off the rail. Search still matches the visible name. */
function listedInRail(table: TableInfo, needle: string): boolean {
  if (table.access === "hidden") return false;
  return needle.length === 0 || table.name.toLowerCase().includes(needle);
}

export function TableRail(props: TableRailProps) {
  const { ui, tx } = props;
  const needle = props.query.trim().toLowerCase();
  return (
    <nav className="vdb-rail" aria-label={tx("tables.rail")}>
      <ui.Input id={props.searchId} type="search" aria-label={tx("tables.search")} placeholder={tx("tables.search")} value={props.query} onChange={props.onQuery} />
      {ORDER.map((group) => {
        const tables = props.groups[group.id].filter((table) => listedInRail(table, needle));
        if (tables.length === 0) return null;
        return (
          <section key={group.id} className="vdb-rail-group" aria-label={tx(group.label)}>
            <h2>{tx(group.label)}</h2>
            <ul>
              {tables.map((table) => {
                const label = table.name === "_documents" ? tx("tables.allDocuments") : table.name;
                const estimate = table.estimatedRows === null ? null : tx("rows.estimate", { count: formatCount(table.estimatedRows, props.locale) });
                return (
                  <li key={table.name}>
                    <ui.Button
                      variant={props.selected === table.name ? "default" : "ghost"}
                      aria-current={props.selected === table.name ? "page" : undefined}
                      onClick={() => props.onSelect(table.name)}
                    >
                      <span>{label}</span>
                      {group.id === "system" ? <ui.Badge variant="outline">{tx("table.protected")}</ui.Badge> : null}
                      {estimate ? <span className="vdb-estimate">{estimate}</span> : null}
                    </ui.Button>
                  </li>
                );
              })}
            </ul>
          </section>
        );
      })}
    </nav>
  );
}

export function railOrder(groups: RailGroups): string[] {
  return [...groups.schema, ...groups.undeclared, ...groups.system].filter((table) => table.access !== "hidden").map((table) => table.name);
}
