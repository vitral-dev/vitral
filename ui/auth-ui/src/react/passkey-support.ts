import { useSyncExternalStore } from "react";
import type { AccountClient } from "../core/account";

/** It does not change while the page is open. */
const subscribe = () => () => undefined;

/**
 * Whether this browser can use passkeys. The server cannot know, so it renders as if it could and the
 * browser corrects it after hydration.
 */
export function usePasskeySupport(client: AccountClient): boolean {
  return useSyncExternalStore(
    subscribe,
    () => client.canUsePasskeys(),
    () => true,
  );
}
