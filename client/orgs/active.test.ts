import { expect, test } from "bun:test";
import { ACTIVE_ORG_KEY, activeOrgStore, type ActiveOrgStorage, type StorageEvents } from "./active";

/** A `localStorage` shared by tabs: each write notifies the others (like the browser). */
function browser() {
  const data = new Map<string, string>();
  const tabs: Set<(e: { key: string | null; newValue: string | null }) => void>[] = [];
  const tab = (): { storage: ActiveOrgStorage; events: StorageEvents } => {
    const mine = new Set<(e: { key: string | null; newValue: string | null }) => void>();
    tabs.push(mine);
    const others = (e: { key: string | null; newValue: string | null }) => {
      for (const set of tabs) if (set !== mine) for (const l of set) l(e);
    };
    return {
      storage: {
        getItem: (k) => data.get(k) ?? null,
        setItem: (k, v) => {
          data.set(k, v);
          others({ key: k, newValue: v });
        },
        removeItem: (k) => {
          data.delete(k);
          others({ key: k, newValue: null });
        },
      },
      events: {
        addEventListener: (_t, l) => mine.add(l),
        removeEventListener: (_t, l) => mine.delete(l),
      },
    };
  };
  return { data, tab, listeners: () => tabs.reduce((n, s) => n + s.size, 0), clear: () => {
    data.clear();
    for (const set of tabs) for (const l of set) l({ key: null, newValue: null });
  } };
}

test("persists under the versioned key and syncs across tabs", () => {
  const b = browser();
  const a = activeOrgStore(b.tab());
  const c = activeOrgStore(b.tab());
  const seen: (string | null)[] = [];
  const stop = c.subscribe((v) => seen.push(v));
  a.set("org_1");
  expect(b.data.get(ACTIVE_ORG_KEY)).toBe("org_1");
  expect(c.get()).toBe("org_1");
  expect(seen).toEqual(["org_1"]);
  a.set("org_1");
  expect(seen).toEqual(["org_1"]);
  c.set(null);
  expect(a.get()).toBeNull();
  b.data.set("other", "x");
  b.clear();
  expect(seen).toEqual(["org_1", null, null]);
  stop();
  expect(b.listeners()).toBe(0);
});

test("own changes notify this tab; another key does not", () => {
  const b = browser();
  const store = activeOrgStore({ ...b.tab(), key: "app:active" });
  const seen: (string | null)[] = [];
  store.subscribe((v) => seen.push(v));
  store.set("org_2");
  expect(seen).toEqual(["org_2"]);
  const other = activeOrgStore(b.tab());
  other.set("org_9");
  expect(seen).toEqual(["org_2"]);
  expect(store.get()).toBe("org_2");
});

test("without storage it lives in memory; a broken storage falls back too", () => {
  const mem = activeOrgStore({ storage: null, events: null });
  expect(mem.get()).toBeNull();
  mem.set("org_3");
  expect(mem.get()).toBe("org_3");
  const broken: ActiveOrgStorage = {
    getItem: () => {
      throw new Error("blocked");
    },
    setItem: () => {
      throw new Error("quota");
    },
    removeItem: () => undefined,
  };
  const s = activeOrgStore({ storage: broken, events: null });
  s.set("org_4");
  expect(s.get()).toBe("org_4");
  // Values that are not an id: nothing.
  s.set("");
  expect(s.get()).toBeNull();
});
