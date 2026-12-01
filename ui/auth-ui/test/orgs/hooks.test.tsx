// Hooks of `@vitral-dev/auth-ui/orgs` over a fake transport that answers synchronously.
import { afterEach, expect, test } from "bun:test";
import type { ReactNode } from "react";
import {
  OrgsProvider,
  useActiveOrganization,
  useInvitationPreview,
  useMembers,
  useOrganization,
  useOrganizations,
} from "../../src/orgs";
import { act, cleanup, render } from "../dom";
import { fakeOrgs, memoryStore } from "./fake-orgs";

afterEach(() => cleanup());

const acme = { orgId: "org_a", name: "Acme", slug: "acme", role: "owner" };
const beta = { orgId: "org_b", name: "Beta", slug: "beta", role: "member" };
const zeta = { orgId: "org_z", name: "Zeta", slug: "zeta", role: "admin" };

/** Renders `hook` inside a provider and keeps its latest value. */
function probe<T>(hook: () => T, wrap: (children: ReactNode) => ReactNode) {
  const seen: { current: T | undefined } = { current: undefined };
  function Probe() {
    seen.current = hook();
    return null;
  }
  render(<>{wrap(<Probe />)}</>);
  return seen;
}

test("useOrganizations: undefined while loading, then the list", () => {
  const fake = fakeOrgs();
  const seen = probe(useOrganizations, (c) => <OrgsProvider client={fake.transport} store={memoryStore()}>{c}</OrgsProvider>);
  expect(seen.current).toEqual({ data: undefined, error: null, isLoading: true });
  act(() => fake.push("orgs:mine", [acme, beta]));
  expect(seen.current!.data).toEqual([acme, beta]);
  expect(seen.current!.isLoading).toBe(false);
});

test("active org: the stored one; when the membership goes, the first by name; none is null", () => {
  const fake = fakeOrgs({ "orgs:mine": [zeta, beta, acme] });
  const store = memoryStore();
  store.set("org_b");
  const seen = probe(useActiveOrganization, (c) => <OrgsProvider client={fake.transport} store={store}>{c}</OrgsProvider>);
  expect(seen.current!.org).toEqual(beta);
  // Removed from Beta: falls back to the first by name.
  act(() => fake.push("orgs:mine", [zeta, acme]));
  expect(seen.current!.org).toEqual(acme);
  act(() => seen.current!.setActive("org_z"));
  expect(seen.current!.org).toEqual(zeta);
  expect(store.get()).toBe("org_z");
  act(() => fake.push("orgs:mine", []));
  expect(seen.current!.org).toBeNull();
  // A choice made before `orgs:mine` knows the org (just created) is kept and wins when it arrives.
  act(() => seen.current!.setActive("org_new"));
  expect(seen.current!.org).toBeNull();
  expect(store.get()).toBe("org_new");
  const fresh = { orgId: "org_new", name: "New", slug: "new", role: "owner" };
  act(() => fake.push("orgs:mine", [acme, fresh]));
  expect(seen.current!.org).toEqual(fresh);
});

test("active org syncs across tabs through the store", () => {
  const fake = fakeOrgs({ "orgs:mine": [acme, beta] });
  const store = memoryStore();
  const seen = probe(useActiveOrganization, (c) => <OrgsProvider client={fake.transport} store={store}>{c}</OrgsProvider>);
  expect(seen.current!.org).toEqual(acme);
  act(() => store.set("org_b"));
  expect(seen.current!.org).toEqual(beta);
});

test("active org, controlled: by id or slug, no fallback, setActive only reports", () => {
  const fake = fakeOrgs({ "orgs:mine": [acme, beta] });
  const store = memoryStore();
  const changes: (string | null)[] = [];
  let active: string | null = "beta";
  const wrap = (c: ReactNode) => (
    <OrgsProvider client={fake.transport} store={store} activeOrgId={active} onActiveOrgChange={(id) => changes.push(id)}>
      {c}
    </OrgsProvider>
  );
  const seen = probe(useActiveOrganization, wrap);
  expect(seen.current!.org).toEqual(beta);
  act(() => seen.current!.setActive("org_a"));
  expect(changes).toEqual(["org_a"]);
  expect(store.get()).toBeNull();
  cleanup();
  active = "gone";
  const again = probe(useActiveOrganization, wrap);
  expect(again.current!.org).toBeNull();
  expect(store.get()).toBeNull();
});

test("useMembers: loadMore grows numItems on a new subscription and drops the old one", () => {
  const rows = (n: number) => Array.from({ length: n }, (_, i) => ({ userId: `iss|u${i}`, role: "member", email: null, name: null, createdAt: i }));
  const fake = fakeOrgs({
    "orgs:members": (args) => {
      const n = Number(args.numItems);
      return { members: rows(Math.min(n, 5)), isDone: n >= 5, continueCursor: "c" };
    },
  });
  const seen = probe(
    () => useMembers("org_a", { pageSize: 2 }),
    (c) => <OrgsProvider client={fake.transport} store={memoryStore()}>{c}</OrgsProvider>,
  );
  expect(seen.current!.data!.length).toBe(2);
  expect(seen.current!.isDone).toBe(false);
  expect(fake.live("orgs:members")).toEqual([{ tenantId: "org_a", numItems: 2 }]);
  act(() => seen.current!.loadMore());
  expect(fake.live("orgs:members")).toEqual([{ tenantId: "org_a", numItems: 4 }]);
  expect(seen.current!.data!.length).toBe(4);
  act(() => seen.current!.loadMore());
  expect(seen.current!.data!.length).toBe(5);
  expect(seen.current!.isDone).toBe(true);
});

test("a removed member's org read ends in forbidden on the same subscription", () => {
  const fake = fakeOrgs({ "orgs:get": { ...acme, createdAt: 1 } });
  const seen = probe(
    () => useOrganization("org_a"),
    (c) => <OrgsProvider client={fake.transport} store={memoryStore()}>{c}</OrgsProvider>,
  );
  expect(seen.current!.data!.name).toBe("Acme");
  act(() => fake.fail("orgs:get", "no access to this tenant"));
  expect(seen.current!.error).toEqual({ code: "forbidden", message: "no access to this tenant" });
  expect(fake.live("orgs:get").length).toBe(1);
});

test("null arguments do not subscribe", () => {
  const fake = fakeOrgs();
  const seen = probe(
    () => [useInvitationPreview(null), useOrganization(null)] as const,
    (c) => <OrgsProvider client={fake.transport} store={memoryStore()}>{c}</OrgsProvider>,
  );
  expect(seen.current![0]).toEqual({ data: undefined, error: null, isLoading: false });
  expect(fake.live("orgs:invitationPreview")).toEqual([]);
  expect(fake.live("orgs:get")).toEqual([]);
});

test("hooks outside the provider say so", () => {
  const errors: string[] = [];
  function Bad() {
    try {
      useOrganizations();
    } catch (e) {
      errors.push((e as Error).message);
    }
    return null;
  }
  render(<Bad />);
  expect(errors[0]).toContain("OrgsProvider");
});
