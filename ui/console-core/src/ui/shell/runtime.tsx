/**
 * What pages need from the host: how to react when the session ends and how
 * to sign out. The self-host shell provides the operator session; another
 * host can provide its own.
 */

import { createContext, useContext } from "react";

export interface ConsoleRuntime {
  /** Called when an API call answers 401. */
  onUnauthorized(): void;
  signOut(): Promise<void>;
}

const noop: ConsoleRuntime = {
  onUnauthorized() {},
  async signOut() {},
};

export const ConsoleRuntimeContext = createContext<ConsoleRuntime>(noop);

export function useConsoleRuntime(): ConsoleRuntime {
  return useContext(ConsoleRuntimeContext);
}
