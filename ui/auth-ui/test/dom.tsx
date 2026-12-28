// DOM helpers for the form tests. Not a test file.
//
// Every DOM test imports Testing Library from here, never directly: Bun evaluates a CommonJS
// package imported statically before the importing file's other imports run, so
// `@testing-library/dom` would bind `screen` before `./happy-dom` registered a document. The
// dynamic import below runs after `./happy-dom`.
import "./happy-dom";
import { StrictMode, type ReactElement } from "react";

const rtl = await import("@testing-library/react");
export const { act, cleanup, fireEvent, render, screen, waitFor, within } = rtl;
import type { AuthClient } from "../src/core/client";
import { AuthUIProvider, type AuthUIProviderProps } from "../src/react";

export function renderWith(client: AuthClient, ui: ReactElement, o: Omit<AuthUIProviderProps, "client" | "children"> & { strict?: boolean } = {}) {
  const { strict, ...provider } = o;
  const tree = (
    <AuthUIProvider client={client} {...provider}>
      {ui}
    </AuthUIProvider>
  );
  return render(strict ? <StrictMode>{tree}</StrictMode> : tree);
}

/** The form whose part is `name.form` (the first one, or the one titled `title`). */
export function formOf(name: string, title?: string | RegExp): HTMLElement {
  const all = Array.from(document.querySelectorAll<HTMLElement>(`[data-vitral-auth-part="${name}.form"]`));
  const found = title === undefined ? all[0] : all.find((f) => within(f).queryByRole("heading", { name: title }));
  if (!found) throw new Error(`no ${name} form`);
  return found;
}

export function input(label: string | RegExp, scope: HTMLElement = document.body): HTMLInputElement {
  return within(scope).getByLabelText(label) as HTMLInputElement;
}

export function type(label: string | RegExp, value: string, scope: HTMLElement = document.body): HTMLInputElement {
  const el = input(label, scope);
  fireEvent.change(el, { target: { value } });
  return el;
}

export function submit(el: HTMLElement): void {
  const form = el.closest("form");
  if (!form) throw new Error("no form");
  fireEvent.submit(form);
}

export async function alertText(): Promise<HTMLElement> {
  return await screen.findByRole("alert");
}

export function spy<T extends unknown[]>() {
  const calls: T[] = [];
  const fn = (...args: T) => {
    calls.push(args);
  };
  return Object.assign(fn, { calls });
}

export async function until(pred: () => boolean, what = "condition"): Promise<void> {
  await waitFor(() => {
    if (!pred()) throw new Error(`waiting for ${what}`);
  });
}

/** Lets answers that are already on their way arrive, inside `act`. */
export async function settle(): Promise<void> {
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
}

/** Records every console call during `fn` and returns the text of all of them. */
export async function captureConsole(fn: () => Promise<void>): Promise<string> {
  const seen: string[] = [];
  const methods = ["log", "info", "warn", "error", "debug"] as const;
  const saved = methods.map((m) => console[m]);
  for (const m of methods) {
    console[m] = (...args: unknown[]) => {
      seen.push(args.map((a) => (typeof a === "string" ? a : Bun.inspect(a))).join(" "));
    };
  }
  try {
    await fn();
  } finally {
    methods.forEach((m, i) => {
      console[m] = saved[i];
    });
  }
  return seen.join("\n");
}
