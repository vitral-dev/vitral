import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import {
  PaginatedQuery,
  VitralQueryError,
  fnName,
  isSessionError,
  type ArgsOfRef,
  type Args,
  type AuthState,
  type FnLike,
  type Json,
  type OptimisticUpdate,
  type PaginatedState,
  type VitralClient,
  type ReturnsOfRef,
} from "./vitral";

const VitralContext = createContext<VitralClient | null>(null);

export function VitralProvider({ client, children }: { client: VitralClient; children: ReactNode }) {
  return <VitralContext.Provider value={client}>{children}</VitralContext.Provider>;
}

function useClient(hook: string): VitralClient {
  const client = useContext(VitralContext);
  if (!client) throw new Error(`${hook} requires VitralProvider`);
  return client;
}

/**
 * `useQuery(api.x, args)`; `"skip"` does not subscribe. `undefined` while loading.
 *
 * If the query fails (no access, the handler threw, invalid arguments, …), it throws `VitralQueryError`
 * during render, toward the nearest error boundary. Previously it stayed `undefined` forever, which
 * looked the same as loading. A later result for the same query clears the error. Socket session
 * errors (`NOT_LOGGED_IN`, `not authenticated`, …: `isSessionError`) are not thrown: `useVitralAuth`
 * and `client.onAuthError` report them, and the query is requested again when the credential changes.
 */
export function useQuery<F extends FnLike>(
  ref: F,
  args: ArgsOfRef<F> | "skip",
): ReturnsOfRef<F> | undefined {
  const client = useClient("useQuery");
  const fn = fnName(ref);
  const skip = args === "skip";
  const argsKey = skip ? "" : JSON.stringify(args ?? {});
  const key = skip ? "" : `${fn}\u0000${argsKey}`;
  const [state, setState] = useState<{ key: string; value: Json | undefined; error?: VitralQueryError }>({
    key: "",
    value: undefined,
  });

  useEffect(() => {
    if (skip) return;
    let active = true;
    const unsubscribe = client.subscribe(
      fn,
      JSON.parse(argsKey) as Args,
      (result) => {
        if (active) setState({ key, value: result });
      },
      (message) => {
        if (!active || isSessionError(message)) return;
        setState({ key, value: undefined, error: new VitralQueryError(message, fn) });
      },
    );
    return () => {
      active = false;
      unsubscribe();
    };
  }, [client, fn, argsKey, key, skip]);

  if (skip || state.key !== key) return undefined;
  if (state.error) throw state.error;
  return state.value as ReturnsOfRef<F>;
}

export type ReactMutation<F extends FnLike> = ((args: ArgsOfRef<F>) => Promise<ReturnsOfRef<F>>) & {
  /** The same mutation, applying `update` to the local state until the server's state arrives. */
  withOptimisticUpdate(update: (store: Parameters<OptimisticUpdate>[0], args: ArgsOfRef<F>) => void): ReactMutation<F>;
};

function makeMutation<F extends FnLike>(client: VitralClient, fn: string, update?: OptimisticUpdate): ReactMutation<F> {
  const call = ((args: ArgsOfRef<F>) =>
    client.mutation(fn, args as unknown as Args, update ? { optimisticUpdate: update } : undefined)) as ReactMutation<F>;
  call.withOptimisticUpdate = (next) => makeMutation<F>(client, fn, next as unknown as OptimisticUpdate);
  return call;
}

export function useMutation<F extends FnLike>(ref: F): ReactMutation<F> {
  const client = useClient("useMutation");
  const fn = fnName(ref);
  return useMemo(() => makeMutation<F>(client, fn), [client, fn]);
}

type PageItem<F> = ReturnsOfRef<F> extends { page: (infer T)[] } ? T : Json;

/**
 * `usePaginatedQuery(api.list, args, { initialNumItems })` → `{ results, status, loadMore }`.
 * The function receives `paginationOpts` in addition to `args`.
 *
 * Like `useQuery`: if a page fails (the first one or one from `loadMore`), it throws `VitralQueryError`
 * during render, toward the nearest error boundary. Previously it stayed in `LoadingFirstPage` or
 * `LoadingMore` forever. A later result clears the error. Session errors (`isSessionError`) are
 * not thrown.
 */
export function usePaginatedQuery<F extends FnLike>(
  ref: F,
  args: Omit<ArgsOfRef<F>, "paginationOpts"> | "skip",
  opts: { initialNumItems: number },
): PaginatedState<PageItem<F>> & { loadMore: (numItems: number) => void; isLoading: boolean } {
  const client = useClient("usePaginatedQuery");
  const fn = fnName(ref);
  const skip = args === "skip";
  const argsKey = skip ? "" : JSON.stringify(args ?? {});
  // The state carries the query key: with different args, the render no longer shows the old list.
  const key = skip ? "" : `${fn}\u0000${argsKey}\u0000${opts.initialNumItems}`;
  const [state, setState] = useState<{
    key: string;
    value: PaginatedState<PageItem<F>>;
    error?: VitralQueryError;
  }>({
    key: "",
    value: { results: [], status: "LoadingFirstPage" },
  });
  const query = useRef<{ key: string; q: PaginatedQuery<PageItem<F>> } | null>(null);

  useEffect(() => {
    if (skip) return;
    const q = new PaginatedQuery<PageItem<F>>(
      client,
      fn,
      JSON.parse(argsKey) as Args,
      opts.initialNumItems,
      (value) => {
        if (query.current?.q === q) setState({ key, value });
      },
      (message) => {
        if (query.current?.q !== q || isSessionError(message)) return;
        const error = new VitralQueryError(message, fn);
        setState((prev) => ({ key, value: prev.value, error }));
      },
    );
    query.current = { key, q };
    return () => {
      q.dispose();
      if (query.current?.q === q) query.current = null;
    };
  }, [client, fn, argsKey, skip, opts.initialNumItems, key]);

  const loadMore = useCallback(
    (numItems: number) => {
      if (query.current?.key === key) query.current.q.loadMore(numItems);
    },
    [key],
  );
  if (!skip && state.key === key && state.error) throw state.error;
  const current = !skip && state.key === key ? state.value : { results: [], status: "LoadingFirstPage" as const };
  return {
    results: current.results,
    status: current.status,
    loadMore,
    isLoading: current.status === "LoadingFirstPage" || current.status === "LoadingMore",
  };
}

/** `{ isLoading, isAuthenticated }` of the WebSocket, as set by `client.setAuth`. */
export function useVitralAuth(): AuthState {
  const client = useClient("useVitralAuth");
  const [state, setState] = useState<AuthState>(() => client.getAuthState());
  useEffect(() => client.onAuthChange(setState), [client]);
  return state;
}

export function Authenticated({ children }: { children: ReactNode }) {
  const { isLoading, isAuthenticated } = useVitralAuth();
  return isLoading || !isAuthenticated ? null : <>{children}</>;
}

export function Unauthenticated({ children }: { children: ReactNode }) {
  const { isLoading, isAuthenticated } = useVitralAuth();
  return isLoading || isAuthenticated ? null : <>{children}</>;
}

export function AuthLoading({ children }: { children: ReactNode }) {
  const { isLoading } = useVitralAuth();
  return isLoading ? <>{children}</> : null;
}
