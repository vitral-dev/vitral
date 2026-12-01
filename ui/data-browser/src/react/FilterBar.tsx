/**
 * Query bar: tenant scope, filter chips, sort, and the cost hint.
 * A filter is added only after `checkFilter` accepts it.
 */

import { useEffect, useState } from "react";
import type { ColumnInfo, Filter, FilterOp, Sort } from "../core";
import { FILTER_OP_KEY, checkFilter, makeFilter, opNeedsValue, opsFor } from "../core";
import type { Translate } from "./cells";
import { scansWholeTable } from "./query";
import type { DataBrowserUI } from "./slots";

export interface FilterBarProps {
  ui: DataBrowserUI;
  tx: Translate;
  columns: readonly ColumnInfo[];
  filters: readonly Filter[];
  sort: Sort;
  tenantId?: string;
  pageSize: number;
  pageSizes: readonly number[];
  onFilters: (filters: Filter[]) => void;
  onTenant: (tenantId: string | undefined) => void;
  onPageSize: (size: number) => void;
  onCount: () => void;
  onRefresh: () => void;
  countLabel?: string;
  tenantInputId: string;
}

export function FilterBar(props: FilterBarProps) {
  const { ui, tx } = props;
  const scan = scansWholeTable(props.sort, props.filters);
  const contains = props.filters.some((filter) => filter.op === "contains");
  const sortDir = props.sort.dir === "desc" ? tx("sort.desc") : tx("sort.asc");

  return (
    <div className="vdb-query">
      <div className="vdb-query-line">
        <TenantField {...props} />
        {props.filters.map((filter, index) => (
          <ui.Badge key={`${filter.column}-${filter.op}-${index}`} variant="secondary">
            <span>{chipLabel(filter, tx)}</span>
            <ui.Button
              variant="ghost"
              aria-label={tx("filter.remove", { label: chipLabel(filter, tx) })}
              onClick={() => props.onFilters(props.filters.filter((_, item) => item !== index))}
            >
              ×
            </ui.Button>
          </ui.Badge>
        ))}
        <AddFilter {...props} />
        <span className="vdb-sort">
          {tx("sort.label", { column: props.sort.column })} {sortDir}
        </span>
        <span className="vdb-cost" data-cost={scan ? "scan" : "indexed"}>
          {scan ? tx("cost.scan") : tx("cost.indexed")}
        </span>
      </div>
      {props.sort.column !== "id" ? <p className="vdb-cost-note">{tx("sort.scanWarning")}</p> : null}
      {contains ? <p className="vdb-cost-note">{tx("cost.contains")}</p> : null}
      <div className="vdb-query-actions">
        <ui.Button variant="outline" onClick={props.onCount}>
          {tx("rows.countExact")}
        </ui.Button>
        {props.countLabel ? <span>{props.countLabel}</span> : null}
        <ui.Button variant="ghost" onClick={props.onRefresh} aria-label={tx("action.refresh")}>
          {tx("action.refresh")}
        </ui.Button>
        <ui.Select
          aria-label={tx("query.pageSize")}
          value={String(props.pageSize)}
          onChange={(value) => props.onPageSize(Number(value))}
          options={props.pageSizes.map((size) => ({ value: String(size), label: String(size) }))}
        />
      </div>
    </div>
  );
}

function TenantField(props: FilterBarProps) {
  const { ui, tx } = props;
  const [draft, setDraft] = useState(props.tenantId ?? "");
  useEffect(() => {
    setDraft(props.tenantId ?? "");
  }, [props.tenantId]);
  return (
    <form
      className="vdb-tenant"
      onSubmit={(event) => {
        event.preventDefault();
        const next = draft.trim();
        props.onTenant(next.length > 0 ? next : undefined);
      }}
    >
      <ui.Input id={props.tenantInputId} aria-label={tx("filter.tenant")} value={draft} onChange={setDraft} placeholder={tx("filter.tenant")} />
      {props.tenantId ? (
        <ui.Badge variant="outline">
          {tx("filter.tenant")}: {props.tenantId}
          <ui.Button
            variant="ghost"
            aria-label={tx("filter.removeTenant")}
            onClick={() => {
              setDraft("");
              props.onTenant(undefined);
            }}
          >
            ×
          </ui.Button>
        </ui.Badge>
      ) : null}
    </form>
  );
}

function AddFilter(props: FilterBarProps) {
  const { ui, tx, columns } = props;
  const usable = columns.filter((column) => column.filterOps.length > 0);
  const [open, setOpen] = useState(false);
  const [columnName, setColumnName] = useState(usable[0]?.name ?? "");
  const column = usable.find((item) => item.name === columnName) ?? usable[0];
  const ops = column ? opsFor(column.sqlType).filter((op) => column.filterOps.includes(op)) : [];
  const [op, setOp] = useState<FilterOp>(ops[0] ?? "eq");
  const [value, setValue] = useState("");
  const [error, setError] = useState<string | null>(null);
  const selectedOp = ops.includes(op) ? op : (ops[0] ?? "eq");

  function apply() {
    if (!column) return;
    const draft = makeFilter(column.name, selectedOp, opNeedsValue(selectedOp) ? parseValue(selectedOp, value) : undefined);
    const checked = checkFilter(draft, column);
    if (!checked.ok) {
      setError(tx(`error.${checked.code}`));
      return;
    }
    setError(null);
    setValue("");
    setOpen(false);
    props.onFilters([...props.filters, checked.filter]);
  }

  return (
    <ui.Popover
      open={open}
      onOpenChange={setOpen}
      label={tx("filter.add")}
      trigger={
        <ui.Button variant="outline" aria-expanded={open} onClick={() => setOpen((current) => !current)}>
          {tx("filter.add")}
        </ui.Button>
      }
    >
      <form
        className="vdb-filter-form"
        onSubmit={(event) => {
          event.preventDefault();
          apply();
        }}
      >
        <ui.Select
          aria-label={tx("filter.column")}
          value={column?.name ?? ""}
          onChange={(next) => {
            setColumnName(next);
            const nextColumn = usable.find((item) => item.name === next);
            const nextOps = nextColumn ? opsFor(nextColumn.sqlType).filter((item) => nextColumn.filterOps.includes(item)) : [];
            setOp(nextOps[0] ?? "eq");
          }}
          options={usable.map((item) => ({ value: item.name, label: item.name }))}
        />
        <ui.Select
          aria-label={tx("filter.operator")}
          value={selectedOp}
          onChange={(next) => setOp(next as FilterOp)}
          options={ops.map((item) => ({ value: item, label: tx(FILTER_OP_KEY[item]) }))}
        />
        {opNeedsValue(selectedOp) ? <ui.Input aria-label={tx("filter.value")} value={value} onChange={setValue} /> : null}
        {error ? (
          <p role="alert" className="vdb-alert">
            {error}
          </p>
        ) : null}
        <ui.Button type="submit">{tx("filter.apply")}</ui.Button>
      </form>
    </ui.Popover>
  );
}

function parseValue(op: FilterOp, value: string): string | string[] {
  if (op === "in") {
    return value
      .split(",")
      .map((item) => item.trim())
      .filter((item) => item.length > 0);
  }
  return value;
}

function chipLabel(filter: Filter, tx: Translate): string {
  const op = tx(FILTER_OP_KEY[filter.op]);
  if (filter.value === undefined) return `${filter.column} ${op}`;
  const value = Array.isArray(filter.value) ? filter.value.join(", ") : String(filter.value);
  return `${filter.column} ${op} ${value}`;
}
