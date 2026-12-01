/**
 * Data browser. Layout v2: grouped rail, query bar, virtualized grid,
 * docked inspector, schema tab, and the command palette.
 *
 * Write controls render only when `writeAdapter` is set and
 * `deriveCapabilities` allows the mode. Without that adapter the screen
 * stays view-only. Mode and pending edits are never written to the URL.
 */

import { useEffect, useId, useRef, useState } from "react";
import type { BrowserTab, CapabilitiesContext, CapabilitiesResult, Cell, LiteralValue, Messages, Sort, UrlState, WriteEnvironment } from "../core";
import {
  COPY_ROW_CAP,
  DEFAULT_PAGE_SIZE,
  PAGE_SIZES,
  cellText,
  downgradeCapabilities,
  formatCount,
  isPageSize,
  maskCell,
  reasonMessageKey,
  rowsToCsv,
  t,
  type DataBrowserWriteAdapter,
} from "../core";
import type { DataBrowserAdapter } from "./adapter";
import { DataBrowserRequestError } from "./adapter";
import { CellView, cellCacheKey, displayCell, type Translate } from "./cells";
import { CommandPalette } from "./CommandPalette";
import { FilterBar } from "./FilterBar";
import { Grid, type GridColumn, type GridRow } from "./Grid";
import { Inspector } from "./Inspector";
import { SHORTCUTS, isTypingTarget } from "./keyboard";
import { DEFINE_TABLE_EXAMPLE, defaultColumnWidth, stateFiltersForTable } from "./query";
import { SchemaView } from "./SchemaView";
import type { DataBrowserUI } from "./slots";
import { TableRail, railOrder } from "./TableRail";
import { useBrowserModel, type HistoryMode, type LoadedPage } from "./useBrowserModel";
import { EDIT_IDLE_MS, useWriteSession } from "./useWriteSession";
import { ActivityPanel, EditableCell, EditActions, TrayBody, WriteDialogs, WriteInspector, WriteNotice, cellIsMasked } from "./write-ui";

const TABS: readonly BrowserTab[] = ["data", "schema", "activity"];
const INSPECTOR_MIN = 320;
const INSPECTOR_MAX = 720;
const SKELETON_ROWS = 8;

export interface DataBrowserProps {
  adapter: DataBrowserAdapter;
  ui: DataBrowserUI;
  messages: Messages;
  /** BCP 47 tag for numbers and dates. Defaults to `en`. */
  locale?: string;
  /** Controlled query. `mode` is ignored and never written back. */
  url: string | URLSearchParams;
  onUrlChange: (params: URLSearchParams, history: HistoryMode) => void;
  capabilitiesContext?: CapabilitiesContext;
  /** Scopes remembered column widths. Omitted widths stay in memory. */
  deploymentId?: string;
  /** Production chip. The app picks the color through the Badge slot. */
  environment?: string;
  /**
   * Writes. Absent means the screen stays view-only, even when the catalog
   * reports `capabilities.writes`.
   */
  writeAdapter?: DataBrowserWriteAdapter;
  /** Production asks the user to type the table name before a delete. Default `production`. */
  writeEnvironment?: WriteEnvironment;
  /** Edit mode returns to view after this many milliseconds without input. Default 15 minutes. */
  editIdleMs?: number;
  /** Literal members keyed `${table}.${column}`. The catalog does not send them yet. */
  literals?: Readonly<Record<string, readonly LiteralValue[]>>;
  /** Tables whose documents cannot be replaced as JSON. */
  vectorTables?: readonly string[];
}

export function DataBrowser(props: DataBrowserProps) {
  const locale = props.locale ?? "en";
  const tx: Translate = (key, vars) => t(props.messages, key, vars);
  const model = useBrowserModel({
    adapter: props.adapter,
    url: props.url,
    onUrlChange: props.onUrlChange,
    capabilitiesContext: props.capabilitiesContext,
    messages: props.messages,
  });
  const ui = props.ui;
  const reactId = useId();
  const searchId = `${reactId}-tables`;
  const tenantInputId = `${reactId}-tenant`;
  const [query, setQuery] = useState("");
  const [palette, setPalette] = useState(false);
  const [help, setHelp] = useState(false);
  const [pinned, setPinned] = useState(false);
  const [selected, setSelected] = useState<ReadonlySet<string>>(() => new Set());
  const [active, setActive] = useState<{ rowId: string; column: string } | null>(null);
  const [inspectorWidth, setInspectorWidth] = useState(480);
  const [narrow, setNarrow] = useState(false);
  const [widths, setWidths] = useState<Map<string, number>>(() => new Map());
  const tab: BrowserTab = model.urlState.tab ?? "data";
  const [forcedCaps, setForcedCaps] = useState<CapabilitiesResult | null>(null);
  const capabilities = forcedCaps ?? model.capabilities;
  const tableCaps = capabilities.tables.find((item) => item.name === model.tableName) ?? null;
  const writesEnabled = Boolean(props.writeAdapter) && capabilities.modeAvailable;
  const session = useWriteSession({
    enabled: writesEnabled,
    writeAdapter: props.writeAdapter,
    environment: props.writeEnvironment ?? "production",
    table: model.table,
    caps: tableCaps,
    tenantId: model.urlState.tenantId,
    rowId: model.urlState.rowId,
    literals: props.literals,
    vectorTables: props.vectorTables,
    idleMs: props.editIdleMs ?? EDIT_IDLE_MS,
    readRow: (table, id) => props.adapter.row(table, id),
    revealedValues: (rowId) => revealedRecord(model.revealed, rowId),
    onApplied: () => model.reloadRows(),
    onDowngrade: (downgrade) => setForcedCaps((current) => downgradeCapabilities(current ?? model.capabilities, downgrade)),
  });
  const inspectorOpen = Boolean(model.urlState.rowId) || pinned || Boolean(session.composerId);

  useEffect(() => {
    setSelected(new Set());
    setActive(null);
    setPinned(false);
    session.closeComposer();
    if (!model.tableName) return;
    setWidths(readWidths(widthsKey(props.deploymentId, model.tableName)));
  }, [model.tableName, props.deploymentId]);

  useEffect(() => {
    if (typeof window.matchMedia !== "function") return;
    const media = window.matchMedia("(max-width: 1099px)");
    const apply = () => setNarrow(media.matches);
    apply();
    media.addEventListener("change", apply);
    return () => media.removeEventListener("change", apply);
  }, []);

  const actions = useRef({
    palette,
    help,
    inspectorOpen,
  });
  actions.current = { palette, help, inspectorOpen };

  function commit(next: UrlState, history: HistoryMode) {
    model.commit(next, history);
  }

  function openTable(name: string, history: HistoryMode) {
    const go = () => {
      const next = model.readable.find((item) => item.name === name);
      if (!next) return;
      const kept = stateFiltersForTable(model.urlState.filters, model.urlState.sort, next);
      commit(
        {
          table: name,
          filters: kept.filters,
          sort: kept.sort,
          tenantId: model.urlState.tenantId,
          limit: model.urlState.limit,
          tab: model.urlState.tab,
        },
        history,
      );
    };
    if (name === model.tableName) {
      go();
      return;
    }
    session.requestLeave(go);
  }

  function closeInspector() {
    session.closeComposer();
    setPinned(false);
    if (model.urlState.rowId) commit({ ...model.urlState, rowId: undefined }, "replace");
  }

  function activate(rowId: string) {
    setActive((current) => ({ rowId, column: current?.column ?? "id" }));
    setPinned(false);
    commit({ ...model.urlState, rowId }, "replace");
  }

  function toggleInspector() {
    if (model.urlState.rowId || pinned) {
      closeInspector();
      return;
    }
    const rowId = active?.rowId;
    if (rowId) activate(rowId);
    else setPinned(true);
  }

  function moveTable(direction: -1 | 1) {
    const needle = query.trim().toLowerCase();
    const names = railOrder(model.groups).filter((name) => needle.length === 0 || name.toLowerCase().includes(needle));
    if (names.length === 0) return;
    const index = model.tableName ? names.indexOf(model.tableName) : -1;
    const next = names[(index + direction + names.length) % names.length];
    if (next && next !== model.tableName) openTable(next, "push");
  }

  function copyText(text: string, live?: string) {
    const clipboard = navigator.clipboard;
    if (clipboard && typeof clipboard.writeText === "function") {
      void clipboard.writeText(text).catch(() => undefined);
    }
    model.setLive(live ?? tx("copy.copied"));
  }

  function copyCell(): boolean {
    const page = readyPage(model.rows);
    const rowId = active?.rowId;
    const column = active?.column;
    if (!page || !rowId || !column || column === "rdg-select-column") return false;
    const row = page.rows.find((item) => item.id === rowId);
    if (!row) return false;
    copyText(cellText(copiedCell(column, pageCell(page, row, column), row.id, model.fullValues)));
    return true;
  }

  function copyRow(): boolean {
    const page = readyPage(model.rows);
    const rowId = model.urlState.rowId ?? active?.rowId;
    if (!page || !rowId) return false;
    const row = page.rows.find((item) => item.id === rowId);
    if (!row) return false;
    const columns = displayColumns(page);
    const values: Record<string, string> = {};
    for (const column of columns) values[column] = cellText(maskCell(column, pageCell(page, row, column)));
    copyText(JSON.stringify(values));
    return true;
  }

  useEffect(() => {
    function onKey(event: KeyboardEvent) {
      const meta = event.metaKey || event.ctrlKey;
      const current = actions.current;
      if (event.key === "Escape") {
        if (current.palette) {
          setPalette(false);
          event.preventDefault();
          return;
        }
        if (current.help) {
          setHelp(false);
          event.preventDefault();
          return;
        }
        if (session.editing) {
          session.cancelEdit();
          event.preventDefault();
          return;
        }
        if (current.inspectorOpen) {
          closeInspector();
          event.preventDefault();
        }
        return;
      }
      if (meta && event.shiftKey && event.key.toLowerCase() === "e") {
        if (writesEnabled && session.open) {
          event.preventDefault();
          session.setMode(session.mode === "edit" ? "view" : "edit");
        }
        return;
      }
      if (meta && event.key === "Enter") {
        if (writesEnabled && session.open && !session.reviewOpen && !session.conflict && !session.leaveOpen) {
          event.preventDefault();
          session.apply();
        }
        return;
      }
      if (meta && event.key.toLowerCase() === "k") {
        setPalette((open) => !open);
        event.preventDefault();
        return;
      }
      if (isTypingTarget(event.target) || current.palette) return;
      if (session.reviewOpen || session.conflict || session.leaveOpen) return;
      if (writesEnabled && session.open && session.mode === "edit") {
        if (event.key === "n" && !meta) {
          event.preventDefault();
          session.newDocument();
          return;
        }
        if (meta && event.key.toLowerCase() === "d") {
          event.preventDefault();
          const source = model.urlState.rowId ?? active?.rowId;
          if (source) session.duplicate(source);
          return;
        }
        if (meta && event.key === "Backspace") {
          event.preventDefault();
          const ids = selected.size > 0 ? [...selected] : [model.urlState.rowId ?? active?.rowId].filter((id): id is string => Boolean(id));
          if (ids.length > 0) session.deleteSelection(ids);
          return;
        }
        if (meta && event.key.toLowerCase() === "z") {
          event.preventDefault();
          if (event.shiftKey) session.redoLocal();
          else session.undoLocal();
          return;
        }
        if ((event.key === "F2" || event.key === "Enter") && !meta && active && active.column !== "rdg-select-column") {
          if (session.beginEdit(active.rowId, active.column)) {
            event.preventDefault();
            return;
          }
        }
      }
      if (event.key === "/") {
        document.getElementById(searchId)?.focus();
        event.preventDefault();
        return;
      }
      if (event.key === "?") {
        setHelp((open) => !open);
        event.preventDefault();
        return;
      }
      if (event.key === "[") moveTable(-1);
      else if (event.key === "]") moveTable(1);
      else if (event.key === "r" && !meta) session.requestLeave(() => model.reloadRows());
      else if (event.key === "i" && !meta) toggleInspector();
      else if (event.key === "Enter" && !meta && !event.altKey) {
        const target = event.target;
        if (target instanceof HTMLElement && (target.tagName === "BUTTON" || target.tagName === "A" || target.tagName === "SUMMARY")) return;
        const loaded = readyPage(model.rows);
        if (!model.urlState.rowId && loaded && loaded.rows.length > 0) {
          activate(active?.rowId ?? loaded.rows[0]!.id);
          event.preventDefault();
        }
      }
      else if (meta && event.shiftKey && event.key.toLowerCase() === "c") {
        // Same scope as ⌘C: the grid's row shortcut, not the page's selection.
        if (!isGridEventTarget(event.target)) return;
        if (copyRow()) event.preventDefault();
      } else if (meta && event.key.toLowerCase() === "c" && !event.shiftKey) {
        // ⌘C copies the active grid cell. Anywhere else, the browser copies
        // the user's selection. preventDefault only when a cell was written.
        if (!isGridEventTarget(event.target)) return;
        if (copyCell()) event.preventDefault();
      }
    }
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  });

  const page = readyPage(model.rows);
  const columns = page && model.table ? gridColumns() : [];
  const reason = capabilities.modeReason ?? "engine_no_writes";

  function gridColumns(): GridColumn[] {
    if (!page || !model.table) return [];
    const catalog = model.table.columns;
    return displayColumns(page).map((key) => {
      const info = catalog.find((column) => column.name === key);
      return {
        key,
        name: key,
        width: defaultColumnWidth({ name: key, sqlType: info?.sqlType, kind: info?.kind }),
        frozen: key === "id",
        sortable: info?.sortable === true,
        alignEnd: info?.sqlType === "numeric" || info?.kind === "number" || info?.kind === "int64",
        renderCell: (row) => {
          const cell = shownCell(key, pageCell(page, row, key), row.id, model.fullValues, model.revealed);
          const truncated = cell !== null && typeof cell === "object" && cell.t === "trunc";
          const field = session.form?.fields.find((item) => item.name === key);
          const doc = session.hydrated(row.id);
          return (
            <EditableCell
              ui={ui}
              tx={tx}
              column={key}
              field={field}
              editing={session.editing?.rowId === row.id && session.editing.column === key}
              editMode={session.mode === "edit" && session.open}
              seed={session.editorSeed(row.id, key)}
              masked={cellIsMasked(key, doc?.masked, doc?.revealed)}
              diff={session.fieldDiff(row.id, key)}
              deleted={session.isDeleted(row.id) && key === "id"}
              onCommit={(value) => session.commitField(row.id, key, value)}
              onCancel={session.cancelEdit}
              onBegin={() => session.beginEdit(row.id, key)}
            >
              <CellView
                column={key}
                cell={cell}
                locale={locale}
                tx={tx}
                ui={ui}
                canReveal={model.canReveal}
                onReveal={() => void model.reveal(row.id, key)}
                onLoadFull={truncated ? () => void model.loadFull(row.id, key) : undefined}
                refTable={info?.refTable}
                onOpenRef={
                  typeof cell === "string" && info?.refTable && model.readable.some((item) => item.name === info.refTable)
                    ? () => commit({ table: info.refTable, filters: [], tenantId: model.urlState.tenantId, rowId: cell }, "push")
                    : undefined
                }
              />
            </EditableCell>
          );
        },
      };
    });
  }

  function onSort(sort: Sort) {
    const omit = sort.column === "id" && sort.dir === "asc";
    commit({ ...model.urlState, sort: omit ? undefined : sort }, "replace");
  }

  function rememberWidth(key: string, width: number) {
    setWidths((current) => {
      const next = new Map(current);
      next.set(key, width);
      if (model.tableName) writeWidths(widthsKey(props.deploymentId, model.tableName), next);
      return next;
    });
  }

  const selectedRow = page?.rows.find((row) => row.id === model.urlState.rowId);
  const pageCells = new Map<string, Cell>();
  if (page && selectedRow) {
    for (const key of displayColumns(page)) pageCells.set(key, maskCell(key, pageCell(page, selectedRow, key)));
  }

  const writeRowId = session.composerId ?? model.urlState.rowId ?? "";
  // Protected, read-only, and undeclared tables stay read-only in Edit.
  // A new document is the insert case: it needs canInsert, not canEdit.
  const formAllowed = session.composerId ? tableCaps?.canInsert === true : tableCaps?.canEdit === true;
  const showWriteForm = session.mode === "edit" && session.open && session.form !== null && writeRowId.length > 0 && formAllowed;
  const inspector = model.table ? (
    <Inspector
      ui={ui}
      tx={tx}
      locale={locale}
      rowId={model.urlState.rowId}
      columns={model.table.columns}
      pageCells={pageCells}
      detail={model.detail.status === "ready" ? model.detail.data : null}
      loading={model.detail.status === "loading"}
      error={model.detail.status === "error" ? errorText(tx, model.detail.error) : undefined}
      pane={model.urlState.pane ?? "fields"}
      onPane={(pane) => commit({ ...model.urlState, pane: pane === "fields" ? undefined : pane }, "replace")}
      onClose={closeInspector}
      revealed={model.revealed}
      canReveal={model.canReveal}
      onReveal={(column) => {
        const rowId = model.urlState.rowId;
        if (rowId) void model.reveal(rowId, column);
      }}
      onCopy={copyText}
      heading={session.composerId ? tx("write.newDocument") : undefined}
      editor={
        showWriteForm ? (
          <WriteInspector ui={ui} tx={tx} session={session} rowId={writeRowId} serverRowId={session.composerId ? undefined : model.urlState.rowId} />
        ) : undefined
      }
    />
  ) : null;

  return (
    <div className="vdb" data-mode={session.mode}>
      <header className="vdb-top" data-editing={session.mode === "edit" ? "true" : "false"}>
        <div>
          <p className="vdb-kicker">{tx("nav.data")}</p>
          <h1>{tx("title")}</h1>
        </div>
        {props.environment ? <ui.Badge variant="environment">{props.environment}</ui.Badge> : null}
        <div data-slot="mode-switch">
          {props.writeAdapter && session.open && ui.ModeSwitch ? (
            <ui.ModeSwitch
              mode={session.mode}
              onChange={session.setMode}
              viewLabel={tx("mode.view")}
              editLabel={tx("mode.edit")}
              label={tx("mode.switch")}
            />
          ) : (
            <ui.Tooltip
              content={
                <>
                  <span>{tx(reasonMessageKey(reason))}</span>
                  {reason === "editing_off" ? <span>{tx("mode.editingOffSettings")}</span> : null}
                </>
              }
            >
              <ui.Badge variant="mode">{tx("mode.readOnly")}</ui.Badge>
            </ui.Tooltip>
          )}
        </div>
        <ui.Button variant="outline" aria-label={tx("palette.label")} onClick={() => setPalette(true)}>
          <ui.Kbd>⌘K</ui.Kbd>
        </ui.Button>
        <ui.Popover
          open={help}
          onOpenChange={setHelp}
          label={tx("keyboard.label")}
          trigger={
            <ui.Button variant="ghost" aria-label={tx("keyboard.label")} aria-expanded={help} onClick={() => setHelp((open) => !open)}>
              <ui.Kbd>?</ui.Kbd>
            </ui.Button>
          }
        >
          <ul className="vdb-shortcuts">
            {SHORTCUTS.map((item) => (
              <li key={item.message}>
                <ui.Kbd>{item.keys}</ui.Kbd>
                <span>{tx(item.message)}</span>
              </li>
            ))}
          </ul>
        </ui.Popover>
      </header>
      <div className="vdb-body">
        <TableRail
          ui={ui}
          tx={tx}
          locale={locale}
          groups={model.groups}
          selected={model.tableName}
          query={query}
          onQuery={setQuery}
          searchId={searchId}
          onSelect={(name) => openTable(name, "push")}
        />
        <main className="vdb-main">
          {model.catalog.status === "error" ? (
            <div role="alert" className="vdb-alert">
              <p>{errorText(tx, model.catalog.error)}</p>
              <ui.Button onClick={model.reloadCatalog}>{tx("action.retry")}</ui.Button>
            </div>
          ) : null}
          {model.unknownTable ? (
            <p role="alert" className="vdb-alert">
              {tx("error.unknown_table")}
            </p>
          ) : null}
          {model.table ? (
            <div role="tablist" aria-label={model.table.name}>
              {TABS.map((item) => (
                <button
                  key={item}
                  type="button"
                  role="tab"
                  className={tab === item ? "vdb-tab vdb-tab-on" : "vdb-tab"}
                  aria-selected={tab === item}
                  onClick={() => commit({ ...model.urlState, tab: item === "data" ? undefined : item }, "replace")}
                >
                  {tx(`tabs.${item}`)}
                </button>
              ))}
            </div>
          ) : null}
          <div role="tabpanel" aria-label={model.table ? tx(`tabs.${tab}`) : tx("title")} className="vdb-panel-body">
            {tab === "schema" && model.table ? <SchemaView ui={ui} tx={tx} table={model.table} onCopy={copyText} /> : null}
            {tab === "activity" && model.table ? (
              props.writeAdapter?.audit ? (
                <ActivityPanel adapter={props.writeAdapter} table={model.table.name} ui={ui} tx={tx} />
              ) : (
                <p>{tx("tabs.activityEmpty")}</p>
              )
            ) : null}
            {tab === "data" ? (
              <>
                {model.table ? (
                  <FilterBar
                    ui={ui}
                    tx={tx}
                    columns={model.table.columns}
                    filters={model.urlState.filters}
                    sort={model.sort}
                    tenantId={model.urlState.tenantId}
                    pageSize={model.pageSize}
                    pageSizes={PAGE_SIZES}
                    tenantInputId={tenantInputId}
                    countLabel={countLabel(model.count, locale, tx)}
                    onFilters={(filters) => commit({ ...model.urlState, filters }, "replace")}
                    onTenant={(tenantId) => commit({ ...model.urlState, tenantId }, "replace")}
                    onPageSize={(size) => {
                      if (!isPageSize(size)) return;
                      commit({ ...model.urlState, limit: size === DEFAULT_PAGE_SIZE ? undefined : size }, "replace");
                    }}
                    onCount={model.runCount}
                    onRefresh={() => session.requestLeave(() => model.reloadRows())}
                  />
                ) : null}
                <div className="vdb-query-actions">
                  <ui.DropdownMenu
                    label={tx("query.menu")}
                    trigger={<span aria-hidden="true">⋯</span>}
                    items={[
                      {
                        id: "csv",
                        label: tx("export.csv"),
                        disabled: !page || page.rows.length === 0,
                        onSelect: () => {
                          if (!page) return;
                          const over = page.rows.length > COPY_ROW_CAP;
                          const source = over ? { ...page, rows: page.rows.slice(0, COPY_ROW_CAP) } : page;
                          const stopped = tx("export.truncated", { count: COPY_ROW_CAP });
                          try {
                            copyText(csvOf(source), over ? stopped : undefined);
                          } catch {
                            model.setLive(stopped);
                          }
                        },
                      },
                    ]}
                  />
                </div>
                {session.mode === "edit" && session.open && tableCaps ? (
                  <EditActions
                    ui={ui}
                    tx={tx}
                    canInsert={tableCaps.canInsert}
                    canDelete={tableCaps.canDelete}
                    onNew={session.newDocument}
                    onDuplicate={() => {
                      const source = model.urlState.rowId ?? active?.rowId;
                      if (source) session.duplicate(source);
                    }}
                    onDelete={() => {
                      const ids = selected.size > 0 ? [...selected] : [model.urlState.rowId ?? active?.rowId].filter((id): id is string => Boolean(id));
                      if (ids.length > 0) session.deleteSelection(ids);
                    }}
                    duplicateDisabled={!model.urlState.rowId && !active}
                    deleteDisabled={selected.size === 0 && !model.urlState.rowId && !active}
                  />
                ) : null}
                <RowsView
                  ui={ui}
                  tx={tx}
                  model={model}
                  columns={columns}
                  widths={widths}
                  selected={selected}
                  onSelected={setSelected}
                  onSort={onSort}
                  onActivate={activate}
                  onActive={(rowId, column) => setActive({ rowId, column })}
                  editMode={session.mode === "edit" && session.open}
                  onEditRequest={(row, column) => {
                    if (column === "rdg-select-column") return;
                    if (!session.beginEdit(row.id, column)) activate(row.id);
                  }}
                  rowClass={(row) => (session.isDeleted(row.id) ? "vdb-row-delete" : undefined)}
                  onNewDocument={session.mode === "edit" && session.open && tableCaps?.canInsert ? session.newDocument : undefined}
                  onCopyCell={(row, column) => {
                    if (!page || column === "rdg-select-column") return false;
                    copyText(cellText(copiedCell(column, pageCell(page, row, column), row.id, model.fullValues)));
                    return true;
                  }}
                  onResize={rememberWidth}
                  onClear={() => commit({ ...model.urlState, filters: [], tenantId: undefined }, "replace")}
                  onSortById={() => commit({ ...model.urlState, sort: undefined }, "replace")}
                  onNarrow={() => document.getElementById(tenantInputId)?.focus()}
                />
              </>
            ) : null}
          </div>
        </main>
        {inspectorOpen && inspector && narrow ? (
          <ui.Sheet open title={tx("inspector.title")} onOpenChange={(open) => { if (!open) closeInspector(); }}>
            {inspector}
          </ui.Sheet>
        ) : null}
        {inspectorOpen && inspector && !narrow ? (
          <aside className="vdb-inspector" role="complementary" aria-label={tx("inspector.title")} style={{ width: inspectorWidth }}>
            <div
              role="separator"
              aria-orientation="vertical"
              aria-label={tx("inspector.resize")}
              aria-valuemin={INSPECTOR_MIN}
              aria-valuemax={INSPECTOR_MAX}
              aria-valuenow={inspectorWidth}
              tabIndex={0}
              className="vdb-resize"
              onPointerDown={(event) => startResize(event, inspectorWidth, setInspectorWidth)}
              onKeyDown={(event) => {
                if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
                event.preventDefault();
                setInspectorWidth((current) => clampWidth(current + (event.key === "ArrowLeft" ? 16 : -16)));
              }}
            />
            <ui.Panel title={tx("inspector.title")}>{inspector}</ui.Panel>
          </aside>
        ) : null}
      </div>
      <div data-slot="tray" data-empty={session.showTray ? "false" : "true"} aria-live="polite">
        <ui.Tray>{session.showTray && model.tableName ? <TrayBody ui={ui} tx={tx} session={session} table={model.tableName} /> : null}</ui.Tray>
      </div>
      <WriteNotice ui={ui} tx={tx} session={session} />
      <WriteDialogs ui={ui} tx={tx} session={session} />
      <p className="vdb-sr" role="status" aria-live="polite">
        {model.live}
      </p>
      <CommandPalette
        open={palette}
        onClose={() => setPalette(false)}
        ui={ui}
        tx={tx}
        tables={model.readable}
        currentTable={model.tableName}
        onTable={(name) => openTable(name, "push")}
        onColumn={(name) => openTable(name, name === model.tableName ? "replace" : "push")}
        onOpenId={(id) => {
          const tableName = model.tableName ?? model.readable.find((item) => item.name === "_documents")?.name;
          if (!tableName) return;
          commit({ ...model.urlState, table: tableName, rowId: id, tab: undefined }, "replace");
        }}
      />
    </div>
  );
}

function RowsView(props: {
  ui: DataBrowserUI;
  tx: Translate;
  model: ReturnType<typeof useBrowserModel>;
  columns: readonly GridColumn[];
  widths: ReadonlyMap<string, number>;
  selected: ReadonlySet<string>;
  onSelected: (rows: ReadonlySet<string>) => void;
  onSort: (sort: Sort) => void;
  onActivate: (rowId: string) => void;
  onActive: (rowId: string, column: string) => void;
  onCopyCell: (row: { id: string; cells: Cell[] }, column: string) => boolean;
  onResize: (key: string, width: number) => void;
  onClear: () => void;
  onSortById: () => void;
  onNarrow: () => void;
  editMode?: boolean;
  onEditRequest?: (row: GridRow, column: string) => void;
  rowClass?: (row: GridRow) => string | undefined;
  onNewDocument?: () => void;
}) {
  const { ui, tx, model } = props;
  if (model.catalog.status === "loading" || model.catalog.status === "idle") {
    return (
      <p role="status" aria-label={tx("loading.label")}>
        {tx("loading.label")}
      </p>
    );
  }
  if (model.catalog.status === "ready" && !model.table && !model.unknownTable && model.readable.length === 0) {
    return (
      <div className="vdb-empty">
        <p>{tx("empty.noTables")}</p>
        <pre className="vdb-snippet">{DEFINE_TABLE_EXAMPLE}</pre>
      </div>
    );
  }
  if (!model.table || model.unknownTable) return null;
  if (model.rows.status === "error") {
    const code = model.rows.error.code;
    const timedOut = code === "query_timeout" || code === "timeout";
    return (
      <div role="alert" className="vdb-alert">
        <p>{errorText(tx, model.rows.error)}</p>
        {timedOut ? (
          <>
            <ui.Button onClick={props.onSortById}>{tx("action.sortById")}</ui.Button>
            <ui.Button onClick={props.onNarrow}>{tx("action.narrowByTenant")}</ui.Button>
          </>
        ) : (
          <ui.Button onClick={model.reloadRows}>{tx("action.retry")}</ui.Button>
        )}
      </div>
    );
  }
  if (model.rows.status === "busy") {
    return (
      <p role="status">
        {tx("error.busyAuto", { seconds: model.rows.retryAfter })}
      </p>
    );
  }
  if (model.rows.status !== "ready") {
    return (
      <div role="status" aria-busy="true" aria-label={tx("loading.rows")} className="vdb-loading">
        {Array.from({ length: SKELETON_ROWS }, (_, index) => (
          <div key={index} className="vdb-skeleton-row">
            <ui.Skeleton aria-hidden />
          </div>
        ))}
      </div>
    );
  }
  const data = model.rows.data;
  if (data.rows.length === 0) {
    const constrained = model.urlState.filters.length > 0 || Boolean(model.urlState.tenantId);
    return (
      <div className="vdb-empty">
        <p>{constrained ? tx("empty.filtered") : tx("empty.table")}</p>
        {constrained ? <ui.Button onClick={props.onClear}>{tx("filter.clear")}</ui.Button> : null}
        {props.onNewDocument ? <ui.Button onClick={props.onNewDocument}>{tx("write.newDocument")}</ui.Button> : null}
      </div>
    );
  }
  return (
    <div className="vdb-grid-wrap">
      {model.banner ? (
        <p role="alert" className="vdb-alert">
          {errorText(tx, model.banner)}
        </p>
      ) : null}
      {data.capped ? <p role="status">{tx("limit.reached", { count: data.rows.length })}</p> : null}
      <Grid
        label={tx("grid.label", { table: model.table.name })}
        columns={props.columns}
        rows={data.rows}
        rowCount={data.rows.length + (data.nextCursor ? 1 : 0)}
        sort={model.sort}
        selectedRows={props.selected}
        onSelectedRowsChange={props.onSelected}
        onSort={props.onSort}
        onActivate={props.onActivate}
        onNearEnd={model.loadMore}
        hasMore={Boolean(data.nextCursor) && !data.capped}
        onActiveCell={props.onActive}
        onCopyCell={props.onCopyCell}
        widthOverrides={props.widths}
        onColumnResize={props.onResize}
        editMode={props.editMode}
        onEditRequest={props.onEditRequest}
        rowClass={props.rowClass}
      />
    </div>
  );
}

function revealedRecord(revealed: ReadonlyMap<string, Cell>, rowId: string): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  const prefix = `${rowId}\u0000`;
  for (const [key, cell] of revealed) {
    if (!key.startsWith(prefix)) continue;
    const column = key.slice(prefix.length);
    if (cell === null || typeof cell === "string" || typeof cell === "boolean") {
      out[column] = cell;
      continue;
    }
    if (cell.t === "num") out[column] = cell.v;
    else if (cell.t === "json") out[column] = cell.v;
    else if (cell.t === "trunc") out[column] = cell.preview;
  }
  return out;
}

function countLabel(
  count: ReturnType<typeof useBrowserModel>["count"],
  locale: string,
  tx: Translate,
): string | undefined {
  if (count.status === "loading") return tx("loading.label");
  if (count.status === "error") return errorText(tx, count.error);
  if (count.status !== "ready" || count.data.value === null) return undefined;
  if (count.data.capped) return tx("rows.countCapped", { count: formatCount(count.data.value, locale) });
  return formatCount(count.data.value, locale);
}

function errorText(tx: Translate, error: DataBrowserRequestError): string {
  const key = `error.${error.code}`;
  const text = tx(key);
  return text === key ? tx("error.generic") : text;
}

function readyPage(rows: ReturnType<typeof useBrowserModel>["rows"]): LoadedPage | null {
  return rows.status === "ready" ? rows.data : null;
}

function displayColumns(page: LoadedPage): string[] {
  return page.columns.includes("id") ? page.columns.slice() : ["id", ...page.columns];
}

function pageCell(page: LoadedPage, row: { id: string; cells: Cell[] }, key: string): Cell {
  if (key === "id" && !page.columns.includes("id")) return row.id;
  const index = page.columns.indexOf(key);
  if (index < 0) return null;
  return row.cells[index] ?? null;
}

const NO_REVEALS: ReadonlyMap<string, Cell> = new Map();

function shownCell(
  key: string,
  raw: Cell,
  rowId: string,
  fullValues: ReadonlyMap<string, Cell>,
  revealed: ReadonlyMap<string, Cell>,
): Cell {
  const cache = cellCacheKey(rowId, key);
  const revealedCell = revealed.get(cache);
  const full = fullValues.get(cache);
  const override = revealedCell ?? (full ? maskCell(key, full) : undefined);
  return displayCell(key, undefined, maskCell(key, raw), override);
}

/** Clipboard text. A revealed value stays on screen and is not copied. */
function copiedCell(key: string, raw: Cell, rowId: string, fullValues: ReadonlyMap<string, Cell>): Cell {
  return shownCell(key, raw, rowId, fullValues, NO_REVEALS);
}

function isGridEventTarget(target: EventTarget | null): boolean {
  return target instanceof Element && target.closest(".vdb-grid") !== null;
}

function csvOf(page: LoadedPage): string {
  const columns = displayColumns(page);
  return rowsToCsv(
    columns,
    page.rows.map((row) => ({
      cells: columns.map((key) => maskCell(key, pageCell(page, row, key))),
    })),
  );
}

function clampWidth(width: number): number {
  return Math.min(INSPECTOR_MAX, Math.max(INSPECTOR_MIN, Math.round(width)));
}

function startResize(event: { clientX: number; preventDefault: () => void }, startWidth: number, setWidth: (value: number) => void) {
  event.preventDefault();
  const startX = event.clientX;
  function move(ev: PointerEvent) {
    setWidth(clampWidth(startWidth + (startX - ev.clientX)));
  }
  function up() {
    window.removeEventListener("pointermove", move);
    window.removeEventListener("pointerup", up);
  }
  window.addEventListener("pointermove", move);
  window.addEventListener("pointerup", up);
}

function widthsKey(deploymentId: string | undefined, table: string): string {
  return `vdb.columnWidths:${deploymentId ?? "local"}:${table}`;
}

function readWidths(key: string): Map<string, number> {
  try {
    const raw = localStorage.getItem(key);
    if (!raw) return new Map();
    const parsed = JSON.parse(raw) as unknown;
    if (!parsed || typeof parsed !== "object") return new Map();
    const map = new Map<string, number>();
    for (const [name, value] of Object.entries(parsed)) {
      if (typeof value === "number" && Number.isFinite(value) && value >= 40 && value <= 800) map.set(name, value);
    }
    return map;
  } catch {
    return new Map();
  }
}

function writeWidths(key: string, widths: ReadonlyMap<string, number>) {
  try {
    localStorage.setItem(key, JSON.stringify(Object.fromEntries(widths)));
  } catch {
    // Private mode and blocked storage keep the in-memory width.
  }
}
