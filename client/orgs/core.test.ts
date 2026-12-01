import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import type { Args, Json } from "../vitral";
import {
  ORGS_FUNCTIONS,
  ORGS_PERMISSIONS,
  ORGS_SEND_INVITATION,
  assignableRoles,
  can,
  createOrgsClient,
  invitationRefFromUrl,
  isValidSlug,
  suggestSlug,
  type OrgsTransport,
} from "./core";

const scene = readFileSync(join(resolve(import.meta.dir, "../.."), "scenes/orgs/orgs.ts"), "utf8");

test("the function names are exactly the scene's public registrations", () => {
  const registered = new Set(
    [...scene.matchAll(/^(?:query|mutation)\("(orgs:[A-Za-z]+)"/gm)].map((m) => m[1]),
  );
  expect(new Set(Object.values(ORGS_FUNCTIONS))).toEqual(registered);
  expect(scene).toContain(`const ORGS_SEND_INVITATION = "${ORGS_SEND_INVITATION}";`);
});

test("the permission table matches the scene's", () => {
  const block = scene.slice(scene.indexOf("const ORGS_PERMISSIONS = {"), scene.indexOf("};", scene.indexOf("const ORGS_PERMISSIONS = {")));
  for (const role of ["owner", "admin"] as const) {
    const part = block.slice(block.indexOf(`${role}: [`), block.indexOf("]", block.indexOf(`${role}: [`)));
    const listed = [...part.matchAll(/"([a-z]+:[a-z]+)"/g)].map((m) => m[1]);
    expect(listed).toEqual([...ORGS_PERMISSIONS[role]]);
  }
  expect(block).toContain("member: [],");
  expect(ORGS_PERMISSIONS.member).toEqual([]);
});

test("assignable roles and can() follow the matrix", () => {
  expect(assignableRoles("owner")).toEqual(["owner", "admin", "member"]);
  expect(assignableRoles("owner", "owner")).toEqual(["owner", "admin", "member"]);
  expect(assignableRoles("admin")).toEqual(["admin", "member"]);
  expect(assignableRoles("admin", "owner")).toEqual([]);
  expect(assignableRoles("member")).toEqual([]);
  expect(assignableRoles(null)).toEqual([]);
  expect(can("owner", "organization:delete")).toBe(true);
  expect(can("admin", "organization:delete")).toBe(false);
  expect(can("admin", "audit:read")).toBe(true);
  expect(can("member", "audit:read")).toBe(false);
  expect(can(null, "audit:read")).toBe(false);
});

test("slugs", () => {
  expect(suggestSlug("  My Team 2!! ")).toBe("my-team-2");
  expect(suggestSlug("---")).toBe("");
  expect(isValidSlug("my-team-2")).toBe(true);
  expect(isValidSlug("My")).toBe(false);
  expect(isValidSlug("a--b")).toBe(false);
  expect(isValidSlug("a".repeat(61))).toBe(false);
  expect(isValidSlug(suggestSlug("x".repeat(80)))).toBe(true);
});

test("invitation links: the token comes from the fragment", () => {
  const token = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
  expect(invitationRefFromUrl(`https://app.test/es/invitation/org_01abc/01INV#${token}`)).toEqual({
    orgId: "org_01abc",
    invitationId: "01INV",
    token,
  });
  expect(invitationRefFromUrl(`/invitation/org_1/inv#${token}`)).toEqual({ orgId: "org_1", invitationId: "inv", token });
  expect(invitationRefFromUrl(`https://app.test/invitation/org_1/inv?token=${token}`)).toBeNull();
  expect(invitationRefFromUrl(`https://app.test/invitation/org_1#${token}`)).toBeNull();
  expect(invitationRefFromUrl(`https://app.test/invitation/org_1/inv#short`)).toBeNull();
});

interface Call {
  kind: "subscribe" | "mutation";
  fn: string;
  args: Args;
}

/** Fake transport: answers immediately, with no network. */
function fakeTransport(o: { results?: Record<string, Json>; errors?: Record<string, unknown> } = {}) {
  const calls: Call[] = [];
  const live = new Map<string, { onResult: (r: Json, c: number) => void; onError?: (m: string) => void }>();
  const transport: OrgsTransport = {
    subscribe(fn, args, onResult, onError) {
      calls.push({ kind: "subscribe", fn, args });
      const key = `${fn}:${JSON.stringify(args)}`;
      live.set(key, { onResult, onError });
      if (o.errors?.[fn] !== undefined) onError?.(String(o.errors[fn]));
      else if (o.results?.[fn] !== undefined) onResult(o.results[fn], 1);
      return () => {
        live.delete(key);
      };
    },
    async mutation(fn, args) {
      calls.push({ kind: "mutation", fn, args });
      if (o.errors?.[fn] !== undefined) throw o.errors[fn];
      return o.results?.[fn] ?? null;
    },
  };
  return { transport, calls, live };
}

test("watchers pass orgId as tenantId and map pages; errors arrive as codes", () => {
  const fake = fakeTransport({
    results: {
      "orgs:members": { members: [{ userId: "u", role: "member", email: null, name: null, createdAt: 1 }], isDone: true, continueCursor: "c" },
      "orgs:audit": { entries: [], isDone: true, continueCursor: "" },
    },
    errors: { "orgs:get": "no access to this tenant" },
  });
  const orgs = createOrgsClient(fake.transport);
  const pages: unknown[] = [];
  const stop = orgs.watchMembers("org_1", { numItems: 50 }, (page) => pages.push(page));
  expect(fake.calls[0]).toEqual({ kind: "subscribe", fn: "orgs:members", args: { tenantId: "org_1", numItems: 50 } });
  expect(pages).toEqual([{ items: [{ userId: "u", role: "member", email: null, name: null, createdAt: 1 }], isDone: true, continueCursor: "c" }]);
  stop();
  expect(fake.live.size).toBe(0);

  const errors: unknown[] = [];
  orgs.watchOrg("org_1", () => undefined, (e) => errors.push(e));
  expect(errors).toEqual([{ code: "forbidden", message: "no access to this tenant" }]);
  orgs.watchAudit("org_1", {}, (p) => expect(p.items).toEqual([]));
  expect(fake.calls.at(-1)!.args).toEqual({ tenantId: "org_1" });
  orgs.watchPreview({ orgId: "org_1", invitationId: "i", token: "t" }, () => undefined);
  expect(fake.calls.at(-1)).toEqual({ kind: "subscribe", fn: "orgs:invitationPreview", args: { tenantId: "org_1", invitationId: "i", token: "t" } });
});

test("mutations return ok/value or a coded error; args carry tenantId", async () => {
  const fake = fakeTransport({
    results: { "orgs:create": { orgId: "org_1", slug: "acme" } },
    errors: { "orgs:setRole": new Error("the organization needs at least one owner") },
  });
  const orgs = createOrgsClient(fake.transport);
  expect(await orgs.create({ name: "Acme", slug: "acme" })).toEqual({ ok: true, value: { orgId: "org_1", slug: "acme" } });
  expect(await orgs.setRole("org_1", "iss|u", "member")).toEqual({
    ok: false,
    error: { code: "last_owner", message: "the organization needs at least one owner" },
  });
  await orgs.update("org_1", { name: "B" });
  expect(fake.calls.at(-1)).toEqual({ kind: "mutation", fn: "orgs:update", args: { tenantId: "org_1", name: "B" } });
  await orgs.acceptInvitation({ orgId: "org_1", invitationId: "i", token: "t" });
  expect(fake.calls.at(-1)).toEqual({ kind: "mutation", fn: "orgs:acceptInvitation", args: { tenantId: "org_1", invitationId: "i", token: "t" } });
  await orgs.invite("org_1", "a@b.test", "admin");
  expect(fake.calls.at(-1)!.args).toEqual({ tenantId: "org_1", email: "a@b.test", role: "admin" });
  for (const [call, fn] of [
    [() => orgs.deleteOrg("o"), "orgs:delete"],
    [() => orgs.removeMember("o", "u"), "orgs:removeMember"],
    [() => orgs.leave("o"), "orgs:leave"],
    [() => orgs.transferOwnership("o", "u"), "orgs:transferOwnership"],
    [() => orgs.resendInvitation("o", "i"), "orgs:resendInvitation"],
    [() => orgs.revokeInvitation("o", "i"), "orgs:revokeInvitation"],
    [() => orgs.declineInvitation("o", "i"), "orgs:declineInvitation"],
  ] as const) {
    await call();
    expect(fake.calls.at(-1)!.fn).toBe(fn);
    expect(fake.calls.at(-1)!.args.tenantId).toBe("o");
  }
});
