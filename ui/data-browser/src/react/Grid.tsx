/**
 * react-data-grid wrapper. Callers depend on this shape, not on the grid
 * package, so a later swap does not rewrite the screen.
 *
 * Virtualization stays on. The next page loads when the scroll position is
 * within two viewports of the end. The id column is frozen.
 */

import { useEffect, useRef, type ReactNode } from "react";
import { DataGrid, SelectColumn, type Column, type DataGridHandle, type SortColumn } from "react-data-grid";
import type { Cell, Sort } from "../core";
import { shouldLoadMore } from "./query";

export interface GridRow {
  id: string;
  cells: Cell[];
}

export interface GridColumn {
  key: string;
  name: string;
  width: number;
  frozen?: boolean;
  sortable: boolean;
  alignEnd?: boolean;
  renderCell: (row: GridRow) => ReactNode;
}

export interface GridProps {
  label: string;
  columns: readonly GridColumn[];
  rows: readonly GridRow[];
  /** Loaded rows, plus one while another page exists. */
  rowCount: number;
  sort: Sort;
  selectedRows: ReadonlySet<string>;
  onSelectedRowsChange: (rows: ReadonlySet<string>) => void;
  onSort: (sort: Sort) => void;
  onActivate: (rowId: string) => void;
  onNearEnd: () => void;
  hasMore: boolean;
  onActiveCell?: (rowId: string, columnKey: string) => void;
  /** Return true when text was written. The grid then cancels the native copy. */
  onCopyCell?: (row: GridRow, columnKey: string) => boolean;
  widthOverrides?: ReadonlyMap<string, number>;
  onColumnResize?: (key: string, width: number) => void;
  /** Edit mode: Enter and F2 ask the screen to edit the cell. */
  editMode?: boolean;
  onEditRequest?: (row: GridRow, columnKey: string) => void;
  rowClass?: (row: GridRow) => string | undefined;
}

export function Grid({
  label,
  columns,
  rows,
  rowCount,
  sort,
  selectedRows,
  onSelectedRowsChange,
  onSort,
  onActivate,
  onNearEnd,
  hasMore,
  onActiveCell,
  onCopyCell,
  widthOverrides,
  onColumnResize,
  editMode,
  onEditRequest,
  rowClass,
}: GridProps) {
  const handle = useRef<DataGridHandle>(null);
  const nearEnd = useRef(onNearEnd);
  nearEnd.current = onNearEnd;

  useEffect(() => {
    const element = handle.current?.element;
    if (!element || !hasMore) return;
    if (shouldLoadMore(element)) nearEnd.current();
  }, [hasMore, rows.length]);

  const gridColumns: Column<GridRow>[] = [
    { ...SelectColumn, width: 48 },
    ...columns.map((column) => ({
      key: column.key,
      name: column.name,
      width: widthOverrides?.get(column.key) ?? column.width,
      frozen: column.frozen,
      sortable: column.sortable,
      resizable: true,
      draggable: false,
      headerCellClass: "vdb-col-header",
      cellClass: column.alignEnd ? "vdb-num" : undefined,
      renderCell: ({ row }: { row: GridRow }) => column.renderCell(row),
    })),
  ];

  const sortColumns: readonly SortColumn[] = [{ columnKey: sort.column, direction: sort.dir === "desc" ? "DESC" : "ASC" }];

  return (
    <DataGrid
      ref={handle}
      className="vdb-grid"
      aria-label={label}
      aria-rowcount={rowCount}
      columns={gridColumns}
      rows={rows}
      rowKeyGetter={(row) => row.id}
      enableVirtualization
      sortColumns={sortColumns}
      onSortColumnsChange={(next) => {
        const first = next[0];
        if (!first) {
          onSort({ column: "id", dir: "asc" });
          return;
        }
        onSort({ column: first.columnKey, dir: first.direction === "DESC" ? "desc" : "asc" });
      }}
      selectedRows={selectedRows}
      onSelectedRowsChange={onSelectedRowsChange}
      onCellClick={(args) => {
        onActiveCell?.(args.row.id, args.column.key);
        if (args.column.key !== "rdg-select-column") onActivate(args.row.id);
      }}
      onActivePositionChange={(args) => {
        if (args.row && args.column) onActiveCell?.(args.row.id, args.column.key);
      }}
      rowClass={rowClass}
      onCellKeyDown={(args, event) => {
        if (args.mode !== "ACTIVE") return;
        // `column` is absent when a whole row is active (tree grids). This
        // grid is flat, and `row` is set in ACTIVE mode. Guard both anyway.
        if (!args.column || !args.row) return;
        if (editMode && (event.key === "Enter" || event.key === "F2") && !event.metaKey && !event.ctrlKey) {
          event.preventGridDefault();
          event.preventDefault();
          onEditRequest?.(args.row, args.column.key);
          return;
        }
        if (event.key === "Enter") {
          event.preventGridDefault();
          onActivate(args.row.id);
        }
      }}
      onCellCopy={(args, event) => {
        if (onCopyCell?.(args.row, args.column.key)) event.preventDefault();
      }}
      onColumnResize={(column, width) => onColumnResize?.(column.key, width)}
      onScroll={(event) => {
        if (shouldLoadMore(event.currentTarget)) nearEnd.current();
      }}
      style={{ height: "100%", minHeight: "16rem" }}
    />
  );
}
