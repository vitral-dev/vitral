/**
 * Read-only schema. The browser shows `defineTable`. It does not edit it
 * and it does not offer a control that creates a table.
 */

import type { TableInfo } from "../core";
import type { Translate } from "./cells";
import { defineTableSnippet } from "./query";
import type { DataBrowserUI } from "./slots";

export interface SchemaViewProps {
  ui: DataBrowserUI;
  tx: Translate;
  table: TableInfo;
  onCopy: (text: string) => void;
}

export function SchemaView({ ui, tx, table, onCopy }: SchemaViewProps) {
  const snippet = table.declared ? defineTableSnippet(table) : "";
  return (
    <div className="vdb-schema">
      <p>{tx("schema.readOnly")}</p>
      <p>
        <ui.Badge variant="outline">{table.strict === true ? tx("schema.strict") : tx("schema.notStrict")}</ui.Badge>
      </p>
      {table.declared ? null : <p>{tx("schema.undeclared")}</p>}
      <h2>{tx("schema.columns")}</h2>
      <table>
        <thead>
          <tr>
            <th>{tx("schema.name")}</th>
            <th>{tx("schema.type")}</th>
            <th>{tx("schema.sqlType")}</th>
          </tr>
        </thead>
        <tbody>
          {table.columns.map((column) => (
            <tr key={column.name}>
              <td className="vdb-mono">{column.name}</td>
              <td>
                {column.kind}
                {column.refTable ? ` → ${column.refTable}` : ""}
                {column.optional ? ` · ${tx("schema.optional")}` : ` · ${tx("schema.required")}`}
              </td>
              <td>{column.sqlType}</td>
            </tr>
          ))}
        </tbody>
      </table>
      <h2>{tx("schema.indexes")}</h2>
      {table.indexes.length === 0 ? (
        <p>{tx("schema.noIndexes")}</p>
      ) : (
        <ul>
          {table.indexes.map((index) => (
            <li key={index.name}>
              <span className="vdb-mono">{index.name}</span> ({index.fields.join(", ")})
            </li>
          ))}
        </ul>
      )}
      {snippet ? (
        <div>
          <ui.Button variant="outline" onClick={() => onCopy(snippet)}>
            {tx("schema.copy")}
          </ui.Button>
          <pre className="vdb-snippet">{snippet}</pre>
        </div>
      ) : null}
    </div>
  );
}
