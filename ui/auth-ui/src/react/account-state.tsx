// What the account screens share: the client, the account summary, and a revision that grows with
// every change, so turning TOTP on in one screen updates the others.
import { createContext, useCallback, useContext, useEffect, useId, useMemo, useState, type ReactNode } from "react";
import type { AccountClient, AccountSummary } from "../core/account";
import type { AuthResult } from "../core/client";
import { authError, type AuthError } from "../core/errors";
import type { ActionKit } from "./kit";
import { Title } from "./password";

export interface AccountScreenProps {
  /** Overrides the client of `AccountProvider` for this screen. Create it once, not on every render. */
  client?: AccountClient;
  className?: string;
  onError?: (error: AuthError) => void;
}

export interface Resource<T> {
  /** The last answer. It stays while a reload runs. */
  data: T | undefined;
  error: AuthError | null;
  isLoading: boolean;
  reload: () => void;
}

/** One read, repeated when `revision` changes. A null client reads nothing. */
export function useResource<T>(
  client: AccountClient | null,
  /** Must not depend on the render: it is not a dependency of the effect. */
  load: (client: AccountClient) => Promise<AuthResult<T>>,
  revision = 0,
): Resource<T> {
  const [state, setState] = useState<{ client: AccountClient | null; data: T | undefined; error: AuthError | null }>({
    client: null,
    data: undefined,
    error: null,
  });
  const [attempt, setAttempt] = useState(0);
  useEffect(() => {
    if (!client) return;
    let active = true;
    const settle = (result: AuthResult<T>) => {
      if (!active) return;
      setState((prev) =>
        result.ok
          ? { client, data: result.value, error: null }
          : { client, data: prev.client === client ? prev.data : undefined, error: result.error },
      );
    };
    // Adapters never reject; an app override might.
    load(client).then(settle, () => settle({ ok: false, error: authError("unknown", { detail: "adapter rejected" }) }));
    return () => {
      active = false;
    };
  }, [client, revision, attempt]);
  const reload = useCallback(() => setAttempt((n) => n + 1), []);
  if (!client || state.client !== client) return { data: undefined, error: null, isLoading: client !== null, reload };
  return { data: state.data, error: state.error, isLoading: state.data === undefined && state.error === null, reload };
}

export interface AccountState {
  client: AccountClient;
  /** `data` is undefined until the first answer. */
  summary: Resource<AccountSummary>;
  revision: number;
  /** Something about the account changed: every screen of this provider reads again. */
  changed: () => void;
}

const loadAccount = (client: AccountClient) => client.getAccount();

function useAccountState(client: AccountClient | null): Omit<AccountState, "client"> {
  const [revision, setRevision] = useState(0);
  const { data, error, isLoading, reload } = useResource(client, loadAccount, revision);
  const changed = useCallback(() => setRevision((n) => n + 1), []);
  return useMemo(
    () => ({ summary: { data, error, isLoading, reload }, revision, changed }),
    [data, error, isLoading, reload, revision, changed],
  );
}

const AccountContext = createContext<AccountState | null>(null);

export interface AccountProviderProps {
  /** Create it once (outside the component or in `useState`), and key the provider on the signed-in user. */
  client: AccountClient;
  children?: ReactNode;
}

/** Gives the account screens their client and one shared account summary. */
export function AccountProvider(p: AccountProviderProps) {
  const { client } = p;
  const state = useAccountState(client);
  const value = useMemo<AccountState>(() => ({ client, ...state }), [client, state]);
  return <AccountContext.Provider value={value}>{p.children}</AccountContext.Provider>;
}

/** The provider's state, or this component's own when it got another client. */
export function useAccount(override?: AccountClient): AccountState {
  const shared = useContext(AccountContext);
  const own = override && override !== shared?.client ? override : null;
  const state = useAccountState(own);
  if (own) return { client: own, ...state };
  if (!shared) throw new Error("auth-ui: pass `client` to the screen or render it inside <AccountProvider client>");
  return shared;
}

// ── markup shared by the screens ────────────────────────────────────────────

/** The heading of a screen, and how to move focus to it when the control that had it goes away. */
export function useScreenTitle(): { id: string; focus: () => void } {
  const id = `${useId()}-title`;
  const focus = useCallback(() => {
    if (typeof document !== "undefined") document.getElementById(id)?.focus();
  }, [id]);
  return { id, focus };
}

/** A screen that is not itself a form: it can hold several, one after another. */
export function Section(p: { kit: ActionKit; titleId: string; title: string; busy?: boolean; className?: string; children: ReactNode }) {
  return (
    <section aria-busy={p.kit.pending || p.busy === true} aria-labelledby={p.titleId} {...p.kit.part("section", p.className)}>
      <Title kit={p.kit} id={p.titleId}>
        {p.title}
      </Title>
      {p.children}
    </section>
  );
}

/** The first load, or a load that failed with a way to repeat it. It does not take the focus. */
export function LoadState(p: { kit: ActionKit; resource: Resource<unknown> }) {
  const { ui, part } = p.kit;
  const { Alert, Button, Notice } = ui.components;
  const id = `${useId()}-load`;
  if (p.resource.isLoading) return <Notice {...part("notice")}>{ui.t("common.loading")}</Notice>;
  if (!p.resource.error) return null;
  return (
    <>
      <Alert id={id} {...part("alert")}>
        {ui.renderError(p.resource.error, ui.t)}
      </Alert>
      <Button type="button" variant="secondary" onClick={p.resource.reload} {...part("button")}>
        {ui.t("common.retry")}
      </Button>
    </>
  );
}

/** Text for a date (ISO, or ms) in the UI's locale, or the date as it came when it cannot be read. */
export function formatDate(value: string | number, locale: string): string {
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return String(value);
  const style = { dateStyle: "medium", timeStyle: "short" } as const;
  try {
    return new Intl.DateTimeFormat(locale, style).format(date);
  } catch {
    // `es_MX` and the like are not BCP 47 tags.
    return new Intl.DateTimeFormat(undefined, style).format(date);
  }
}
