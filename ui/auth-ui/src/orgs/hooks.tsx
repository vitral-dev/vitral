// Provider and hooks over `client/orgs`. Every read is one live subscription; a removed member's
// read ends in `forbidden` through the same subscription.
import { createContext, useCallback, useContext, useEffect, useMemo, useState, useSyncExternalStore, type ReactNode } from "react";
import {
  activeOrgStore,
  createOrgsClient,
  type ActiveOrgStore,
  type InvitationPreview,
  type InvitationRef,
  type MyInvitation,
  type OnError,
  type OnValue,
  type Org,
  type OrgDetail,
  type OrgInvitation,
  type OrgMember,
  type OrgPermissions,
  type OrgsClient,
  type OrgsError,
  type OrgsTransport,
  type Unsubscribe,
} from "../vitral/orgs";

interface OrgsContextValue {
  orgs: OrgsClient;
  store: ActiveOrgStore;
  /** Controlled mode: the app owns the active org (an id or a slug, e.g. from the URL). */
  controlled: boolean;
  activeOrgId: string | null | undefined;
  onActiveOrgChange?: (orgId: string | null) => void;
}

const OrgsContext = createContext<OrgsContextValue | null>(null);

export interface OrgsProviderProps {
  /** A `VitralClient` (or anything with its `subscribe` and `mutation`), or an `OrgsClient`. */
  client: OrgsTransport | OrgsClient;
  /**
   * Pass it to own the active org (URL-slug apps): an org id or slug, or `null`. Leave it out to
   * keep it in `localStorage` (`vitral-orgs:v1:active`), shared across tabs.
   */
  activeOrgId?: string | null;
  /** Called by `setActive`. In controlled mode it is the only effect of `setActive`. */
  onActiveOrgChange?: (orgId: string | null) => void;
  /** Where the uncontrolled choice lives. Default: `activeOrgStore()`. */
  store?: ActiveOrgStore;
  children?: ReactNode;
}

function isOrgsClient(client: OrgsTransport | OrgsClient): client is OrgsClient {
  return typeof (client as OrgsClient).watchMine === "function";
}

export function OrgsProvider(p: OrgsProviderProps) {
  const { client, store: given, activeOrgId, onActiveOrgChange } = p;
  const orgs = useMemo(() => (isOrgsClient(client) ? client : createOrgsClient(client)), [client]);
  const store = useMemo(() => given ?? activeOrgStore(), [given]);
  const controlled = activeOrgId !== undefined;
  const value = useMemo<OrgsContextValue>(
    () => ({ orgs, store, controlled, activeOrgId, onActiveOrgChange }),
    [orgs, store, controlled, activeOrgId, onActiveOrgChange],
  );
  return <OrgsContext.Provider value={value}>{p.children}</OrgsContext.Provider>;
}

function useOrgsContext(hook: string): OrgsContextValue {
  const ctx = useContext(OrgsContext);
  if (!ctx) throw new Error(`${hook} needs <OrgsProvider client>`);
  return ctx;
}

/** `undefined` while the first result has not arrived. */
export interface Live<T> {
  data: T | undefined;
  error: OrgsError | null;
  isLoading: boolean;
}

/**
 * One subscription per `key`; `null` skips. A new key drops the old state, so a result for other
 * arguments is never shown for these.
 */
function useLive<T>(key: string | null, start: (onValue: OnValue<T>, onError: OnError) => Unsubscribe): Live<T> {
  const [state, setState] = useState<{ key: string | null; data: T | undefined; error: OrgsError | null }>({
    key: null,
    data: undefined,
    error: null,
  });
  // `start` changes every render; `key` is what decides a new subscription.
  useEffect(() => {
    if (key === null) return;
    let active = true;
    const stop = start(
      (data) => {
        if (active) setState({ key, data, error: null });
      },
      (error) => {
        if (active) setState((prev) => ({ key, data: prev.key === key ? prev.data : undefined, error }));
      },
    );
    return () => {
      active = false;
      stop();
    };
  }, [key]);
  if (key === null || state.key !== key) return { data: undefined, error: null, isLoading: key !== null };
  return { data: state.data, error: state.error, isLoading: state.data === undefined && state.error === null };
}

/** The OrgsClient: every mutation, returning `{ ok, value } | { ok: false, error: { code } }`. */
export function useOrgActions(): OrgsClient {
  return useOrgsContext("useOrgActions").orgs;
}

/** My orgs (`orgs:mine`), sorted by name. */
export function useOrganizations(): Live<Org[]> {
  const { orgs } = useOrgsContext("useOrganizations");
  return useLive<Org[]>("mine", (onValue, onError) => orgs.watchMine(onValue, onError));
}

function byName(a: Org, b: Org): number {
  return a.name < b.name ? -1 : a.name > b.name ? 1 : a.orgId < b.orgId ? -1 : a.orgId > b.orgId ? 1 : 0;
}

export interface ActiveOrganization {
  /** `undefined` while `orgs:mine` loads; `null` when there is none. */
  org: Org | null | undefined;
  setActive: (orgId: string | null) => void;
}

/**
 * The active org, checked against `orgs:mine`. Uncontrolled: the stored choice, or the first org
 * by name when it is not one of mine, or `null`. The fallback is not written back: an org created
 * or joined a moment ago is stored before `orgs:mine` brings it, and must win once it arrives.
 * Controlled: the org whose id or slug is `activeOrgId`, or `null`; no fallback.
 */
export function useActiveOrganization(): ActiveOrganization {
  const ctx = useOrgsContext("useActiveOrganization");
  const { store, controlled, activeOrgId, onActiveOrgChange } = ctx;
  const stored = useSyncExternalStore(store.subscribe, store.get, store.get);
  const mine = useOrganizations().data;
  const wanted = controlled ? (activeOrgId ?? null) : stored;
  let org: Org | null | undefined;
  if (mine === undefined) org = undefined;
  else {
    const match = wanted === null ? undefined : mine.find((o) => o.orgId === wanted || (controlled && o.slug === wanted));
    if (match) org = match;
    else if (controlled) org = null;
    else org = [...mine].sort(byName)[0] ?? null;
  }
  const setActive = useCallback(
    (orgId: string | null) => {
      if (!controlled) store.set(orgId);
      onActiveOrgChange?.(orgId);
    },
    [controlled, store, onActiveOrgChange],
  );
  return { org, setActive };
}

export function useOrganization(orgId: string | null | undefined): Live<OrgDetail> {
  const { orgs } = useOrgsContext("useOrganization");
  return useLive<OrgDetail>(orgId ? `get\u0000${orgId}` : null, (onValue, onError) => orgs.watchOrg(orgId!, onValue, onError));
}

export function useOrgPermissions(orgId: string | null | undefined): Live<OrgPermissions> {
  const { orgs } = useOrgsContext("useOrgPermissions");
  return useLive<OrgPermissions>(orgId ? `perm\u0000${orgId}` : null, (onValue, onError) =>
    orgs.watchPermissions(orgId!, onValue, onError),
  );
}

export interface MembersState extends Live<OrgMember[]> {
  /** No more rows than these (or the 1000 cap was reached). */
  isDone: boolean;
  /** Grows the page by `pageSize` on the same reactive subscription (up to 1000 rows). */
  loadMore: () => void;
}

export const MEMBERS_MAX = 1000;

export function useMembers(orgId: string | null | undefined, o: { pageSize?: number } = {}): MembersState {
  const { orgs } = useOrgsContext("useMembers");
  const pageSize = Math.min(MEMBERS_MAX, Math.max(1, Math.floor(o.pageSize ?? 50)));
  const [want, setWant] = useState<{ orgId: string | null | undefined; n: number }>({ orgId, n: pageSize });
  const numItems = want.orgId === orgId ? Math.max(want.n, pageSize) : pageSize;
  const live = useLive<{ items: OrgMember[]; isDone: boolean }>(
    orgId ? `members\u0000${orgId}\u0000${numItems}` : null,
    (onValue, onError) => orgs.watchMembers(orgId!, { numItems }, onValue, onError),
  );
  const isDone = live.data ? live.data.isDone || numItems >= MEMBERS_MAX : false;
  const loadMore = useCallback(() => {
    setWant({ orgId, n: Math.min(MEMBERS_MAX, numItems + pageSize) });
  }, [orgId, numItems, pageSize]);
  return { data: live.data?.items, error: live.error, isLoading: live.isLoading, isDone, loadMore };
}

export function useInvitations(orgId: string | null | undefined): Live<OrgInvitation[]> {
  const { orgs } = useOrgsContext("useInvitations");
  return useLive<OrgInvitation[]>(orgId ? `inv\u0000${orgId}` : null, (onValue, onError) =>
    orgs.watchInvitations(orgId!, onValue, onError),
  );
}

export function useMyInvitations(): Live<MyInvitation[]> {
  const { orgs } = useOrgsContext("useMyInvitations");
  return useLive<MyInvitation[]>("myinv", (onValue, onError) => orgs.watchMyInvitations(onValue, onError));
}

export function useInvitationPreview(ref: InvitationRef | null | undefined): Live<InvitationPreview> {
  const { orgs } = useOrgsContext("useInvitationPreview");
  const key = ref ? `preview\u0000${ref.orgId}\u0000${ref.invitationId}\u0000${ref.token}` : null;
  return useLive<InvitationPreview>(key, (onValue, onError) => orgs.watchPreview(ref!, onValue, onError));
}
