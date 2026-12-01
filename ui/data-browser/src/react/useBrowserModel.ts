/**
 * Read state for one screen. The URL is controlled by the app.
 * Mode is not part of that URL. Pending edits are not either.
 *
 * A `busy` response retries once, after `retryAfter`. A second `busy` stops.
 */

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { CapabilitiesContext, Cell, CountResponse, ErrorCode, Messages, RowResponse, RowsRequest, Sort, TableInfo, UrlState } from "../core";
import {
  DEFAULT_PAGE_SIZE,
  DEFAULT_PROTECTED_TABLES,
  checkCountRequest,
  checkRowsRequest,
  decodeUrlState,
  deriveCapabilities,
  encodeUrlState,
  t,
  type CapabilitiesResult,
} from "../core";
import type { DataBrowserAdapter } from "./adapter";
import { asRequestError, DataBrowserRequestError } from "./adapter";
import { cellCacheKey } from "./cells";
import { MAX_LOADED_ROWS, limitLoadedRows, jsonToCell, tableGroup, type TableGroupId } from "./query";

const EMPTY_TABLES: TableInfo[] = [];
const DEFAULT_CONTEXT: CapabilitiesContext = { userCanWrite: false, editingEnabled: false };

export type HistoryMode = "replace" | "push";

export type AsyncState<T> =
  | { status: "idle" }
  | { status: "loading" }
  | { status: "busy"; retryAfter: number }
  | { status: "error"; error: DataBrowserRequestError }
  | { status: "ready"; data: T };

export interface LoadedPage {
  columns: string[];
  rows: { id: string; cells: Cell[] }[];
  nextCursor: string | null;
  capped: boolean;
}

export interface BrowserModel {
  catalog: AsyncState<{ tables: TableInfo[]; capabilities?: { writes?: boolean } }>;
  reloadCatalog: () => void;
  groups: Record<TableGroupId, TableInfo[]>;
  readable: TableInfo[];
  table: TableInfo | null;
  tableName?: string;
  unknownTable: boolean;
  capabilities: CapabilitiesResult;
  urlState: UrlState;
  sort: Sort;
  pageSize: number;
  commit: (next: UrlState, history: HistoryMode) => void;
  rows: AsyncState<LoadedPage>;
  banner: DataBrowserRequestError | null;
  reloadRows: () => void;
  loadMore: () => void;
  detail: AsyncState<RowResponse>;
  count: AsyncState<CountResponse>;
  runCount: () => void;
  reveal: (rowId: string, column: string) => Promise<void>;
  loadFull: (rowId: string, column: string) => Promise<void>;
  revealed: ReadonlyMap<string, Cell>;
  fullValues: ReadonlyMap<string, Cell>;
  canReveal: boolean;
  live: string;
  setLive: (message: string) => void;
}

export function useBrowserModel(input: {
  adapter: DataBrowserAdapter;
  url: string | URLSearchParams;
  onUrlChange: (params: URLSearchParams, history: HistoryMode) => void;
  capabilitiesContext?: CapabilitiesContext;
  messages: Messages;
}): BrowserModel {
  const adapterRef = useRef(input.adapter);
  adapterRef.current = input.adapter;
  const onUrlChangeRef = useRef(input.onUrlChange);
  onUrlChangeRef.current = input.onUrlChange;
  const messagesRef = useRef(input.messages);
  messagesRef.current = input.messages;

  const [catalogTick, setCatalogTick] = useState(0);
  const [rowTick, setRowTick] = useState(0);
  const [catalog, setCatalog] = useState<AsyncState<{ tables: TableInfo[]; capabilities?: { writes?: boolean } }>>({ status: "loading" });
  const [rows, setRows] = useState<AsyncState<LoadedPage>>({ status: "idle" });
  const [banner, setBanner] = useState<DataBrowserRequestError | null>(null);
  const [detail, setDetail] = useState<AsyncState<RowResponse>>({ status: "idle" });
  const [count, setCount] = useState<AsyncState<CountResponse>>({ status: "idle" });
  const [revealed, setRevealed] = useState<ReadonlyMap<string, Cell>>(() => new Map());
  const [fullValues, setFullValues] = useState<ReadonlyMap<string, Cell>>(() => new Map());
  const [live, setLive] = useState("");

  const pageRef = useRef<LoadedPage | null>(null);
  const loadingMore = useRef(false);
  const generation = useRef(0);
  const countGen = useRef(0);
  const requestedTable = useRef("");
  const revealScope = useRef({ table: "", filter: "", row: "" });

  useEffect(() => {
    let cancelled = false;
    setCatalog({ status: "loading" });
    adapterRef.current.tables().then(
      (data) => {
        if (!cancelled) setCatalog({ status: "ready", data: { tables: data.tables, capabilities: data.capabilities } });
      },
      (error) => {
        if (!cancelled) setCatalog({ status: "error", error: asRequestError(error) });
      },
    );
    return () => {
      cancelled = true;
    };
  }, [input.adapter, catalogTick]);

  const tables = catalog.status === "ready" ? catalog.data.tables : EMPTY_TABLES;
  const context = input.capabilitiesContext ?? DEFAULT_CONTEXT;
  const capabilities = useMemo(
    () =>
      deriveCapabilities(
        {
          tables: tables.map((table) => ({ name: table.name, declared: table.declared, access: table.access })),
          capabilities: catalog.status === "ready" ? catalog.data.capabilities : undefined,
        },
        context,
      ),
    [tables, catalog, context],
  );

  const protectedNames = useMemo(() => new Set(context.protectedTables ?? DEFAULT_PROTECTED_TABLES), [context.protectedTables]);
  const groups = useMemo(() => {
    const grouped: Record<TableGroupId, TableInfo[]> = { schema: [], undeclared: [], system: [] };
    for (const table of tables) {
      const group = tableGroup(table, protectedNames);
      if (group) grouped[group].push(table);
    }
    return grouped;
  }, [tables, protectedNames]);
  const readable = useMemo(() => [...groups.schema, ...groups.undeclared, ...groups.system], [groups]);

  const urlKey = typeof input.url === "string" ? input.url : input.url.toString();
  const decoded = useMemo(() => decodeUrlState(urlKey), [urlKey]);
  const table = readable.find((item) => item.name === decoded.table) ?? null;
  const validated = useMemo(
    () => (table ? decodeUrlState(urlKey, { columns: table.columns }) : decoded),
    [table, urlKey, decoded],
  );
  const urlState: UrlState = {
    ...validated,
    table: decoded.table,
  };
  const sort: Sort = urlState.sort ?? { column: "id", dir: "asc" };
  const pageSize = urlState.limit ?? DEFAULT_PAGE_SIZE;
  const unknownTable = catalog.status === "ready" && Boolean(decoded.table) && !table;

  const commit = useCallback((next: UrlState, history: HistoryMode) => {
    onUrlChangeRef.current(encodeUrlState(next), history);
  }, []);

  useEffect(() => {
    if (catalog.status !== "ready") return;
    const decodedNow = decodeUrlState(input.url);
    if (decodedNow.table) {
      requestedTable.current = "";
      return;
    }
    const first = readable[0];
    if (!first || requestedTable.current === first.name) return;
    requestedTable.current = first.name;
    commit({ ...decodedNow, table: first.name }, "replace");
  }, [catalog.status, input.url, readable, commit]);

  const built = useMemo(() => {
    if (!table) return null;
    const columns = table.columns.filter((column) => !column.hiddenByDefault).map((column) => column.name);
    return checkRowsRequest(
      {
        filters: urlState.filters,
        sort: urlState.sort,
        tenantId: urlState.tenantId,
        limit: pageSize,
        columns: columns.length > 0 ? columns : undefined,
      },
      table.columns,
    );
  }, [table, urlState.filters, urlState.sort, urlState.tenantId, pageSize]);

  const rowsRequest: RowsRequest | null = built && built.ok ? built.request : null;
  const requestError: ErrorCode | null = built && !built.ok ? built.code : null;
  const queryKey = JSON.stringify({ table: table?.name ?? null, request: rowsRequest, error: requestError, rowTick });

  const tableNameRef = useRef<string | undefined>(table?.name);
  tableNameRef.current = table?.name;
  const requestRef = useRef<RowsRequest | null>(rowsRequest);
  requestRef.current = rowsRequest;
  const requestErrorRef = useRef<ErrorCode | null>(requestError);
  requestErrorRef.current = requestError;

  const attemptRef = useRef<(tableName: string, rowsRequest: RowsRequest, append: boolean) => Promise<void>>(async () => {});
  attemptRef.current = async (tableName, rowsRequest, append) => {
    const ticket = generation.current;
    let retried = false;
    while (generation.current === ticket) {
      try {
        const page = await adapterRef.current.rows(tableName, rowsRequest);
        if (generation.current !== ticket) return;
        setRows((current) => {
          const base = append && current.status === "ready" ? current.data.rows : [];
          const seen = new Set(base.map((row) => row.id));
          const added = page.rows.filter((row) => !seen.has(row.id));
          const limited = limitLoadedRows(base.concat(added), page.nextCursor);
          const data: LoadedPage = {
            columns: page.columns,
            rows: limited.rows,
            nextCursor: limited.nextCursor,
            capped: limited.capped,
          };
          pageRef.current = data;
          return { status: "ready", data };
        });
        if (append) setLive(t(messagesRef.current, "grid.loadedMore", { count: page.rows.length }));
        return;
      } catch (error) {
        if (generation.current !== ticket) return;
        const parsed = asRequestError(error);
        if (parsed.code === "busy" && !retried) {
          retried = true;
          const retryAfter = parsed.retryAfter ?? 1;
          if (!append) setRows({ status: "busy", retryAfter });
          await new Promise<void>((resolve) => {
            setTimeout(resolve, retryAfter * 1000);
          });
          if (generation.current !== ticket) return;
          continue;
        }
        if (append) setBanner(parsed);
        else setRows({ status: "error", error: parsed });
        return;
      }
    }
  };

  useEffect(() => {
    generation.current += 1;
    countGen.current += 1;
    loadingMore.current = false;
    pageRef.current = null;
    setBanner(null);
    setCount({ status: "idle" });
    const tableName = tableNameRef.current;
    const current = requestRef.current;
    const failed = requestErrorRef.current;
    if (!tableName || !current) {
      setRows(failed ? { status: "error", error: new DataBrowserRequestError(failed) } : { status: "idle" });
      return () => {
        generation.current += 1;
      };
    }
    setRows({ status: "loading" });
    void attemptRef.current(tableName, current, false);
    return () => {
      generation.current += 1;
    };
  }, [queryKey]);

  const loadMore = useCallback(() => {
    const page = pageRef.current;
    const tableName = tableNameRef.current;
    const current = requestRef.current;
    if (!page?.nextCursor || !tableName || !current || loadingMore.current) return;
    if (page.capped || page.rows.length >= MAX_LOADED_ROWS) return;
    loadingMore.current = true;
    void attemptRef.current(tableName, { ...current, cursor: page.nextCursor }, true).finally(() => {
      loadingMore.current = false;
    });
  }, []);

  const rowId = urlState.rowId;
  useEffect(() => {
    const tableName = table?.name;
    if (!tableName || !rowId) {
      setDetail({ status: "idle" });
      return;
    }
    let cancelled = false;
    setDetail({ status: "loading" });
    adapterRef.current.row(tableName, rowId).then(
      (data) => {
        if (!cancelled) setDetail({ status: "ready", data });
      },
      (error) => {
        if (!cancelled) setDetail({ status: "error", error: asRequestError(error) });
      },
    );
    return () => {
      cancelled = true;
    };
  }, [table?.name, rowId, rowTick]);

  const filterKey = JSON.stringify(urlState.filters);
  revealScope.current = { table: table?.name ?? "", filter: filterKey, row: urlState.rowId ?? "" };

  useEffect(() => {
    setFullValues(new Map());
  }, [table?.name]);

  // A revealed value belongs to this view. Table, filter, and
  // row changes drop it. A response that arrives after that is ignored.
  useEffect(() => {
    setRevealed(new Map());
  }, [table?.name, filterKey, urlState.rowId]);

  const reveal = useCallback(async (id: string, column: string) => {
    const tableName = tableNameRef.current;
    const fn = adapterRef.current.reveal;
    if (!tableName || !fn) return;
    const started = { ...revealScope.current };
    let cell: Cell;
    try {
      cell = await fn({ table: tableName, id, column });
    } catch (error) {
      const now = revealScope.current;
      if (now.table !== started.table || now.filter !== started.filter) return;
      if (now.row !== started.row && now.row !== id) return;
      setBanner(asRequestError(error));
      return;
    }
    const now = revealScope.current;
    if (now.table !== started.table || now.filter !== started.filter) return;
    if (now.row !== started.row && now.row !== id) return;
    setRevealed((current) => {
      const next = new Map(current);
      next.set(cellCacheKey(id, column), cell);
      return next;
    });
  }, []);

  const loadFull = useCallback(async (id: string, column: string) => {
    const tableName = tableNameRef.current;
    if (!tableName) return;
    try {
      const row = await adapterRef.current.row(tableName, id);
      const value = Object.prototype.hasOwnProperty.call(row.values, column) ? row.values[column] : undefined;
      setFullValues((current) => {
        const next = new Map(current);
        next.set(cellCacheKey(id, column), jsonToCell(value));
        return next;
      });
    } catch (error) {
      setBanner(asRequestError(error));
    }
  }, []);

  const runCount = useCallback(() => {
    const tableName = tableNameRef.current;
    const current = table;
    if (!tableName || !current) return;
    const checked = checkCountRequest({ filters: urlState.filters, tenantId: urlState.tenantId, mode: "exact" }, current.columns);
    if (!checked.ok) {
      countGen.current += 1;
      setCount({ status: "error", error: new DataBrowserRequestError(checked.code) });
      return;
    }
    const ticket = ++countGen.current;
    setCount({ status: "loading" });
    adapterRef.current.count(tableName, checked.request).then(
      (data) => {
        if (countGen.current !== ticket) return;
        setCount({ status: "ready", data });
      },
      (error) => {
        if (countGen.current !== ticket) return;
        setCount({ status: "error", error: asRequestError(error) });
      },
    );
  }, [table, urlState.filters, urlState.tenantId]);

  return {
    catalog,
    reloadCatalog: () => setCatalogTick((value) => value + 1),
    groups,
    readable,
    table,
    tableName: table?.name,
    unknownTable,
    capabilities,
    urlState,
    sort,
    pageSize,
    commit,
    rows,
    banner,
    reloadRows: () => setRowTick((value) => value + 1),
    loadMore,
    detail,
    count,
    runCount,
    reveal,
    loadFull,
    revealed,
    fullValues,
    canReveal: typeof input.adapter.reveal === "function",
    live,
    setLive,
  };
}
