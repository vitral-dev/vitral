import { createContext, useContext, useEffect, useMemo, useState, type ReactNode } from "react";
import type { VitralClient } from "@vitral-dev/client";
import type { AuthClient, AuthState, VitralAuthClient } from "./auth";

const AuthContext = createContext<VitralAuthClient | null>(null);

/**
 * Provides the auth client to the hooks. With `client`, it attaches it (`auth.attach(client)`):
 * the WebSocket uses this session's token and re-authenticates when the session changes.
 */
export function VitralAuthProvider({
  auth,
  client,
  children,
}: {
  auth: VitralAuthClient;
  client?: VitralClient;
  children: ReactNode;
}) {
  useEffect(() => (client ? auth.attach(client) : undefined), [auth, client]);
  return <AuthContext.Provider value={auth}>{children}</AuthContext.Provider>;
}

export function useAuthClient(): VitralAuthClient {
  const auth = useContext(AuthContext);
  if (!auth) throw new Error("useAuthClient requires VitralAuthProvider");
  return auth;
}

/** Session state for this tab. It is a hint for the UI: the server does the authorizing. */
export function useAuth(): AuthState {
  const auth = useAuthClient();
  const [state, setState] = useState<AuthState>(() => auth.getState());
  useEffect(() => auth.subscribe(setState), [auth]);
  return state;
}

export type AuthActions = Pick<
  AuthClient,
  | "signIn"
  | "signUp"
  | "recovery"
  | "mfa"
  | "totp"
  | "passkeys"
  | "getAccount"
  | "changePassword"
  | "signOut"
  | "listSessions"
  | "revokeSession"
  | "revokeOtherSessions"
>;

/** Actions stay stable as long as the client does not change. */
export function useAuthActions(): AuthActions {
  const auth = useAuthClient();
  return useMemo(
    () => ({
      signIn: auth.signIn,
      signUp: auth.signUp,
      recovery: auth.recovery,
      mfa: auth.mfa,
      totp: auth.totp,
      passkeys: auth.passkeys,
      getAccount: () => auth.getAccount(),
      changePassword: (i) => auth.changePassword(i),
      signOut: () => auth.signOut(),
      listSessions: () => auth.listSessions(),
      revokeSession: (id) => auth.revokeSession(id),
      revokeOtherSessions: () => auth.revokeOtherSessions(),
    }),
    [auth],
  );
}
