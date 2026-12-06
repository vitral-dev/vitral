// The live binding: the one place that subscribes. A live component hands it the requests the catalog
// allowed (src/catalog.ts `check`); it adds the tenant, subscribes with `useQuery`, and draws the
// loading, refused and live states around whatever the component shows.
import { useQuery } from "@vitral-dev/client/react";
import {
  Component,
  createContext,
  useContext,
  useEffect,
  useRef,
  useState,
  type ReactNode,
} from "react";
import type { CatalogQuery, Request } from "./catalog";
import { isCapped, rowsOf, type Row } from "./data";

/** The tenant the host runs every query for. A screen cannot choose it. */
const TenantContext = createContext<string | null>(null);

export function TenantProvider({ tenantId, children }: { tenantId: string; children: ReactNode }) {
  return <TenantContext.Provider value={tenantId}>{children}</TenantContext.Provider>;
}

export function Skeleton({ label }: { label: string }) {
  return <div className="skeleton" role="status" aria-busy="true" aria-label={label} />;
}

export function Problem({ children }: { children: ReactNode }) {
  return (
    <p className="problem" role="alert">
      {children}
    </p>
  );
}

/** `useQuery` throws when the engine refuses a query (not a member of the tenant, a handler that threw). */
class RefusedBoundary extends Component<{ children: ReactNode }, { error: Error | null }> {
  state: { error: Error | null } = { error: null };

  static getDerivedStateFromError(error: Error) {
    return { error };
  }

  render() {
    if (this.state.error === null) return this.props.children;
    return (
      <Problem>
        The engine refused the query: {this.state.error.message}.{" "}
        <button type="button" onClick={() => this.setState({ error: null })}>
          Try again
        </button>
      </Problem>
    );
  }
}

type Results = readonly (unknown | undefined)[];

/**
 * One `useQuery` per request, a component each (the number of requests changes with the screen, the
 * number of hooks in a component must not). Every level mounts at once: the requests do not wait for
 * each other.
 */
function Chain({
  requests,
  tenantId,
  done,
  render,
}: {
  requests: readonly Request[];
  tenantId: string;
  done: Results;
  render: (results: Results) => ReactNode;
}) {
  const [first, ...rest] = requests;
  // `tenantId` goes last: nothing a screen passes can replace it.
  const result = useQuery(first!.fn, { ...first!.args, tenantId });
  const results = [...done, result];
  if (rest.length === 0) return <>{render(results)}</>;
  return <Chain requests={rest} tenantId={tenantId} done={results} render={render} />;
}

const FLASH_MS = 600;

/** True for a moment after a result that was already on screen is replaced. */
function useFlash(results: Results): boolean {
  const [flashing, setFlashing] = useState(false);
  const previous = useRef<Results>(results);
  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  useEffect(() => {
    const before = previous.current;
    previous.current = results;
    if (results.some((result, i) => before[i] !== undefined && result !== undefined && before[i] !== result)) {
      setFlashing(true);
      clearTimeout(timer.current);
      timer.current = setTimeout(() => setFlashing(false), FLASH_MS);
    }
  });
  useEffect(() => () => clearTimeout(timer.current), []);
  return flashing;
}

function Frame({ results, children }: { results: Results; children: (results: Results) => ReactNode }) {
  const flashing = useFlash(results);
  const loaded = results.every((result) => result !== undefined);
  return (
    <div className="live-frame">
      <span className="live-badge" data-flash={flashing} title="Redraws by itself when the data changes">
        <span aria-hidden="true">●</span> live
      </span>
      {loaded ? children(results) : <Skeleton label="Loading" />}
    </div>
  );
}

/**
 * Shows `children(rows)` for the live rows of `query`. `requests` come from `check` in the catalog.
 * Until every request has answered it shows a skeleton; the engine refusing one shows an error with a
 * retry; an empty result is left to `children` (it gets `[]`). `capped` is true when a request
 * returned as many rows as its `limit`: the rows may be only part of the data.
 */
export function LiveRows({
  query,
  requests,
  children,
}: {
  query: CatalogQuery;
  requests: readonly Request[];
  children: (rows: Row[], capped: boolean) => ReactNode;
}) {
  const tenantId = useContext(TenantContext);
  if (tenantId === null) return <Problem>No tenant is set: wrap the screen in a TenantProvider.</Problem>;
  // A new set of requests starts a new subscription tree (and clears an old refusal).
  const key = JSON.stringify(requests);
  return (
    <RefusedBoundary key={key}>
      <Chain
        requests={requests}
        tenantId={tenantId}
        done={[]}
        render={(results) => <Frame results={results}>{(loaded) => children(rowsOf(query, loaded), isCapped(query, requests, loaded))}</Frame>}
      />
    </RefusedBoundary>
  );
}
