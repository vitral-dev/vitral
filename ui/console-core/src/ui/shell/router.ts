/**
 * Minimal history router. The console has few routes and they come from the
 * module registry, so a router dependency is not worth it.
 */

import { useSyncExternalStore } from "react";
import type { NavigateOptions } from "../../registry";

const EVENT = "vitral-console:navigate";

export interface ConsoleLocation {
  pathname: string;
  search: string;
}

function subscribe(onChange: () => void): () => void {
  window.addEventListener("popstate", onChange);
  window.addEventListener(EVENT, onChange);
  return () => {
    window.removeEventListener("popstate", onChange);
    window.removeEventListener(EVENT, onChange);
  };
}

let cached: ConsoleLocation = { pathname: "/", search: "" };

function snapshot(): ConsoleLocation {
  const { pathname, search } = window.location;
  if (cached.pathname !== pathname || cached.search !== search) cached = { pathname, search };
  return cached;
}

export function useConsoleLocation(): ConsoleLocation {
  return useSyncExternalStore(subscribe, snapshot, snapshot);
}

/** Navigate within the console. Only same-origin paths are accepted. */
export function navigate(to: string, options: NavigateOptions = {}): void {
  if (!isInternalPath(to)) return;
  const current = `${window.location.pathname}${window.location.search}`;
  if (to === current) return;
  if (options.replace) window.history.replaceState(null, "", to);
  else window.history.pushState(null, "", to);
  window.dispatchEvent(new Event(EVENT));
}

/** A path on this origin: `/x`, not `//host` or `/\host`. */
export function isInternalPath(value: string): boolean {
  return value.startsWith("/") && !value.startsWith("//") && !value.startsWith("/\\") && !/[\u0000-\u001f]/.test(value);
}

/** `next` from the login URL, if it is a console page. */
export function safeNext(search: string): string | null {
  const next = new URLSearchParams(search).get("next");
  if (next === null || !isInternalPath(next)) return null;
  if (next === "/login" || next.startsWith("/login?") || next.startsWith("/api/") || next.startsWith("/assets/")) return null;
  return next;
}
