// `useQuery` and `usePaginatedQuery` without React installed: a minimal in-memory React (hooks in order,
// effects after the render) and a fake client that stores the `subscribe` callbacks.
import { expect, mock, test } from "bun:test";
import { VitralQueryError, type Json, type VitralClient } from "./vitral";

type Slot = { value?: unknown; deps?: unknown[]; cleanup?: (() => void) | void };

let slots: Slot[] = [];
let cursor = 0;
let effects: (() => void)[] = [];
let current: unknown = null;
let rerender: () => void = () => {};

const sameDeps = (a: unknown[] | undefined, b: unknown[] | undefined) =>
  !!a && !!b && a.length === b.length && a.every((x, i) => Object.is(x, b[i]));

function useMemo<T>(make: () => T, deps: unknown[]): T {
  const i = cursor++;
  if (!slots[i] || !sameDeps(slots[i].deps, deps)) slots[i] = { value: make(), deps };
  return slots[i].value as T;
}

const fakeReact = {
  createContext: (value: unknown) => ({ Provider: () => null, value }),
  useContext: () => current,
  useState<T>(init: T | (() => T)) {
    const i = cursor++;
    if (!slots[i]) slots[i] = { value: typeof init === "function" ? (init as () => T)() : init };
    const set = (next: T | ((prev: T) => T)) => {
      slots[i].value = typeof next === "function" ? (next as (prev: T) => T)(slots[i].value as T) : next;
      rerender();
    };
    return [slots[i].value as T, set] as const;
  },
  useEffect(run: () => (() => void) | void, deps: unknown[]) {
    const i = cursor++;
    const prev = slots[i];
    if (prev && sameDeps(prev.deps, deps)) return;
    slots[i] = { deps };
    effects.push(() => {
      prev?.cleanup?.();
      slots[i].cleanup = run();
    });
  },
  useMemo,
  useCallback: <T>(fn: T, deps: unknown[]) => useMemo(() => fn, deps),
  useRef: <T>(init: T) => useMemo(() => ({ current: init }), []),
};

mock.module("react", () => ({ ...fakeReact, default: fakeReact }));
mock.module("react/jsx-dev-runtime", () => ({ jsxDEV: () => null, Fragment: "fragment" }));
mock.module("react/jsx-runtime", () => ({ jsx: () => null, jsxs: () => null, Fragment: "fragment" }));

const { useQuery, usePaginatedQuery } = await import("./react");

/** Fake client: every `subscribe` is recorded in `subs` with its callbacks. */
function fakeClient() {
  const subs: { fn: string; args: unknown; onResult: (r: Json, c: number) => void; onError?: (m: string) => void; live: boolean }[] = [];
  const client = {
    subscribe(fn: string, args: unknown, onResult: (r: Json, c: number) => void, onError?: (m: string) => void) {
      const sub = { fn, args, onResult, onError, live: true };
      subs.push(sub);
      return () => {
        sub.live = false;
      };
    },
  };
  return { client: client as unknown as VitralClient, subs };
}

/** Mounts `hook` in the fake React. `result.error` is what the last render threw. */
function renderHook<T>(client: VitralClient, hook: () => T) {
  slots = [];
  effects = [];
  const result: { value?: T; error?: unknown } = {};
  const render = () => {
    cursor = 0;
    current = client;
    try {
      result.value = hook();
      result.error = undefined;
    } catch (error) {
      result.value = undefined;
      result.error = error;
    }
    for (const run of effects.splice(0)) run();
  };
  rerender = render;
  render();
  return {
    result,
    rerender: render,
    unmount() {
      for (const slot of slots) slot?.cleanup?.();
      slots = [];
    },
  };
}

test("useQuery: undefined while loading, then the value", () => {
  const { client, subs } = fakeClient();
  const view = renderHook(client, () => useQuery("list", { tenantId: "t1" }));
  expect(view.result.value).toBeUndefined();
  expect(subs.length).toBe(1);
  expect(subs[0].onError).toBeFunction();
  subs[0].onResult([1, 2], 1);
  expect(view.result.value).toEqual([1, 2]);
  view.unmount();
  expect(subs[0].live).toBe(false);
});

test("useQuery: a failing query throws VitralQueryError, and a later result clears it", () => {
  const { client, subs } = fakeClient();
  const view = renderHook(client, () => useQuery("list", { tenantId: "t1" }));
  // Previously: without `onError`, the hook stayed `undefined` forever, the same as loading.
  subs[0].onError?.("no access to this tenant");
  expect(view.result.error).toBeInstanceOf(VitralQueryError);
  const error = view.result.error as VitralQueryError;
  expect(error.message).toBe("no access to this tenant");
  expect(error.fn).toBe("list");
  // Also after a value: a re-run that fails.
  subs[0].onResult([1], 2);
  expect(view.result.value).toEqual([1]);
  expect(view.result.error).toBeUndefined();
  subs[0].onError?.("the handler threw");
  expect((view.result.error as Error).message).toBe("the handler threw");
  view.unmount();
});

test("useQuery: a session error is not thrown", () => {
  const { client, subs } = fakeClient();
  const view = renderHook(client, () => useQuery("list", { tenantId: "t1" }));
  subs[0].onResult([1], 1);
  for (const message of ["NOT_LOGGED_IN", "not authenticated", "token expired", "invalid token", "invalid key"]) {
    subs[0].onError?.(message);
    expect(view.result.error).toBeUndefined();
    expect(view.result.value).toEqual([1]);
  }
  view.unmount();
});

test("useQuery: the error belongs to those args; other args load again", () => {
  const { client, subs } = fakeClient();
  let tenantId = "t1";
  const view = renderHook(client, () => useQuery("list", { tenantId }));
  subs[0].onError?.("no access to this tenant");
  expect(view.result.error).toBeInstanceOf(VitralQueryError);
  tenantId = "t2";
  view.rerender();
  expect(view.result.error).toBeUndefined();
  expect(view.result.value).toBeUndefined();
  expect(subs.length).toBe(2);
  expect(subs[0].live).toBe(false);
  // A late error from the previous subscription does not count.
  subs[0].onError?.("late");
  expect(view.result.error).toBeUndefined();
  subs[1].onResult([2], 1);
  expect(view.result.value).toEqual([2]);
  view.unmount();
});

test("useQuery: \"skip\" does not subscribe", () => {
  const { client, subs } = fakeClient();
  const view = renderHook(client, () => useQuery("list", "skip"));
  expect(view.result.value).toBeUndefined();
  expect(subs.length).toBe(0);
  view.unmount();
});

/** A page from `.paginate()`. */
const page = (items: number[], isDone: boolean): Json => ({ page: items, isDone, continueCursor: String(items.at(-1) ?? "") });

test("usePaginatedQuery: the first page fails and throws VitralQueryError; a later result clears it", () => {
  const { client, subs } = fakeClient();
  const view = renderHook(client, () => usePaginatedQuery("page", { tenantId: "t1" }, { initialNumItems: 2 }));
  expect(view.result.value?.status).toBe("LoadingFirstPage");
  expect(subs.length).toBe(1);
  expect(subs[0].onError).toBeFunction();
  // Previously: without `onError`, the hook stayed in `LoadingFirstPage` forever.
  subs[0].onError?.("no access to this tenant");
  expect(view.result.error).toBeInstanceOf(VitralQueryError);
  const error = view.result.error as VitralQueryError;
  expect(error.message).toBe("no access to this tenant");
  expect(error.fn).toBe("page");
  subs[0].onResult(page([1, 2], true), 2);
  expect(view.result.error).toBeUndefined();
  expect(view.result.value?.results).toEqual([1, 2]);
  expect(view.result.value?.status).toBe("Exhausted");
  view.unmount();
  expect(subs[0].live).toBe(false);
});

test("usePaginatedQuery: a failing loadMore page is also thrown", () => {
  const { client, subs } = fakeClient();
  const view = renderHook(client, () => usePaginatedQuery("page", {}, { initialNumItems: 2 }));
  subs[0].onResult(page([1, 2], false), 1);
  expect(view.result.value?.status).toBe("CanLoadMore");
  view.result.value?.loadMore(2);
  expect(subs.length).toBe(2);
  expect(subs[1].args).toEqual({ paginationOpts: { numItems: 2, cursor: "2" } });
  expect(view.result.value?.status).toBe("LoadingMore");
  subs[1].onError?.("the handler threw");
  expect(view.result.error).toBeInstanceOf(VitralQueryError);
  expect((view.result.error as Error).message).toBe("the handler threw");
  view.unmount();
});

test("usePaginatedQuery: a session error is not thrown", () => {
  const { client, subs } = fakeClient();
  const view = renderHook(client, () => usePaginatedQuery("page", {}, { initialNumItems: 2 }));
  subs[0].onResult(page([1], true), 1);
  for (const message of ["NOT_LOGGED_IN", "not authenticated", "token expired", "invalid token", "invalid key"]) {
    subs[0].onError?.(message);
    expect(view.result.error).toBeUndefined();
    expect(view.result.value?.results).toEqual([1]);
  }
  view.unmount();
});

test("usePaginatedQuery: an error from a dropped page or from other args does not count", () => {
  const { client, subs } = fakeClient();
  let tenantId = "t1";
  const view = renderHook(client, () => usePaginatedQuery("page", { tenantId }, { initialNumItems: 2 }));
  subs[0].onResult(page([1, 2], false), 1);
  view.result.value?.loadMore(2);
  // The first page's end cursor changes: the second page is dropped and requested again.
  subs[0].onResult(page([0, 1], false), 2);
  expect(subs[1].live).toBe(false);
  expect(subs.length).toBe(3);
  subs[1].onError?.("late");
  expect(view.result.error).toBeUndefined();
  tenantId = "t2";
  view.rerender();
  expect(subs[0].live).toBe(false);
  subs[0].onError?.("late");
  subs[2].onError?.("late");
  expect(view.result.error).toBeUndefined();
  expect(view.result.value?.status).toBe("LoadingFirstPage");
  view.unmount();
});
