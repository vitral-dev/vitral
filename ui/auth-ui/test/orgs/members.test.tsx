// Members, pending invitations and leaving: what each role sees, the questions before a destructive
// action, and the answers of the server.
import { afterEach, expect, test } from "bun:test";
import type { ReactNode } from "react";
import es from "../../messages/es.json";
import type { Json } from "../../../../client/vitral";
import { InvitationsList, LeaveOrganization, MembersList, OrganizationMembers, OrgsProvider } from "../../src/orgs";
import { AuthUIProvider } from "../../src/react";
import { act, cleanup, fireEvent, formOf, render, screen, spy, submit, until, within } from "../dom";
import { stubClient } from "../stub-client";
import { fakeOrgs, memoryStore } from "./fake-orgs";

afterEach(() => cleanup());

// The table of `scenes/orgs/orgs.ts`: a plain member has none.
const MANAGE = ["organization:update", "member:create", "member:update", "member:delete", "invitation:create", "invitation:cancel", "audit:read"];
const PERMISSIONS: Record<string, string[]> = { member: [], admin: MANAGE, owner: [...MANAGE, "organization:delete"] };
const ASSIGNABLE: Record<string, string[]> = { member: [], admin: ["admin", "member"], owner: ["owner", "admin", "member"] };
const perms = (role: string) => ({ role, permissions: PERMISSIONS[role], assignable: ASSIGNABLE[role] });

const member = (id: string, role: string | null, o: Record<string, Json> = {}): Json => ({
  userId: `iss|${id}`,
  role,
  email: `${id}@x.test`,
  name: id[0].toUpperCase() + id.slice(1),
  createdAt: 1,
  ...o,
});
const PEOPLE = [member("olga", "owner"), member("adan", "admin"), member("mia", "member", { name: null })];
const page = (members: Json[], isDone = true): Json => ({ members, isDone, continueCursor: "" });

const invitation = (id: string, role: string, expiresAt: number): Json => ({
  invitationId: id,
  email: `${id}@x.test`,
  role,
  inviterName: "Olga",
  createdAt: 1,
  expiresAt,
  sends: 1,
});

function org(role: string, o: { members?: Json; invitations?: Json } = {}) {
  return fakeOrgs({
    "orgs:myPermissions": perms(role),
    "orgs:members": o.members ?? page(PEOPLE),
    "orgs:invitations": o.invitations ?? [],
  });
}

function mount(fake: ReturnType<typeof fakeOrgs>, ui: ReactNode, locale?: string) {
  const tree = (
    <OrgsProvider client={fake.transport} store={memoryStore()}>
      {ui}
    </OrgsProvider>
  );
  return render(locale ? <AuthUIProvider client={stubClient().client} locale={locale}>{tree}</AuthUIProvider> : tree);
}

const rows = () => screen.getAllByRole("listitem");
const names = (scope: HTMLElement) => within(scope).queryAllByRole("button").map((b) => b.getAttribute("aria-label") ?? b.textContent);
const click = (name: string, scope: HTMLElement = document.body) => fireEvent.click(within(scope).getByRole("button", { name }));
const status = async (text: string) => until(() => screen.queryAllByRole("status").some((n) => n.textContent === text), text);

test("members: name, email and role; a member can only read", () => {
  mount(org("member"), <MembersList orgId="org_a" currentUserId="iss|mia" />);
  const list = screen.getByRole("list", { name: "Members" });
  expect(within(list).getAllByRole("listitem").map((r) => r.textContent)).toEqual([
    "Olgaolga@x.testOwner",
    "Adanadan@x.testAdmin",
    "mia@x.testYouMember",
  ]);
  expect(screen.queryAllByRole("button")).toEqual([]);
  expect(document.querySelector("select")).toBeNull();
});

test("members: an admin acts on everyone but the owner and, to remove, themselves", () => {
  mount(org("admin"), <MembersList orgId="org_a" currentUserId="iss|adan" />);
  const [olga, adan, mia] = rows();
  expect(names(olga)).toEqual([]);
  expect(names(adan)).toEqual(["Change role"]);
  expect(names(mia)).toEqual(["Change role", "Remove mia@x.test"]);
  const role = within(mia).getByLabelText("Role of mia@x.test") as HTMLSelectElement;
  expect(Array.from(role.options).map((o) => o.value)).toEqual(["admin", "member"]);
  expect(role.value).toBe("member");
});

test("members: the only owner cannot be changed or removed; with two, they can", () => {
  const fake = org("owner");
  mount(fake, <MembersList orgId="org_a" />);
  expect(names(rows()[0])).toEqual([]);
  act(() => fake.push("orgs:members", page([...PEOPLE, member("omar", "owner")])));
  expect(names(rows()[0])).toEqual(["Change role", "Remove Olga"]);
  // Part of the list only: nobody can tell, so the server decides.
  act(() => fake.push("orgs:members", page(PEOPLE, false)));
  expect(names(rows()[0])).toEqual(["Change role", "Remove Olga"]);
});

test("members: remove asks in place, and does it only after a yes", async () => {
  const fake = org("admin");
  fake.reply("orgs:removeMember", () => ({ removed: true }));
  mount(fake, <MembersList orgId="org_a" currentUserId="iss|adan" />);
  click("Remove mia@x.test");
  const group = screen.getByRole("group", { name: "Remove mia@x.test from the organization?" });
  expect(document.activeElement!.textContent).toBe("Remove mia@x.test from the organization?");
  click("Cancel", group);
  expect(fake.mutations).toEqual([]);
  expect(document.activeElement).toBe(screen.getByRole("button", { name: "Remove mia@x.test" }));
  click("Remove mia@x.test");
  click("Remove", screen.getByRole("group"));
  await status("mia@x.test was removed.");
  expect(fake.mutations).toEqual([{ fn: "orgs:removeMember", args: { tenantId: "org_a", userId: "iss|mia" } }]);
  expect(document.activeElement).toBe(screen.getByRole("heading", { name: "Members" }));
});

test("members: a refusal is an alert, in es too", async () => {
  const fake = org("admin");
  fake.reply("orgs:removeMember", () => {
    throw new Error("not a member of this organization");
  });
  mount(fake, <MembersList orgId="org_a" />, "es");
  click("Quitar a mia@x.test");
  click("Quitar", screen.getByRole("group"));
  expect((await screen.findByRole("alert")).textContent).toBe(es.orgs.errors.not_member);
});

test("members: a role change from the row, and one made elsewhere shows in the select", async () => {
  const fake = org("owner");
  fake.reply("orgs:setRole", (args) => ({ userId: args.userId as string, role: args.role as string, changed: true }));
  mount(fake, <MembersList orgId="org_a" />);
  const select = () => within(rows()[2]).getByLabelText("Role of mia@x.test") as HTMLSelectElement;
  fireEvent.change(select(), { target: { value: "admin" } });
  submit(select());
  await until(() => fake.mutations.length === 1, "saved");
  expect(fake.mutations[0]).toEqual({ fn: "orgs:setRole", args: { tenantId: "org_a", userId: "iss|mia", role: "admin" } });
  await within(rows()[2]).findByText("Role updated.");
  act(() => fake.push("orgs:members", page([PEOPLE[0], PEOPLE[1], member("mia", "owner", { name: null })])));
  expect(select().value).toBe("owner");
});

test("members: show more keeps the rows while the longer page loads", () => {
  const fake = org("admin");
  fake.push("orgs:members", (args) => {
    const n = args.numItems as number;
    return page(PEOPLE.slice(0, n), n >= PEOPLE.length);
  });
  mount(fake, <MembersList orgId="org_a" pageSize={2} />);
  expect(rows()).toHaveLength(2);
  click("Show more");
  expect(rows()).toHaveLength(3);
  expect(screen.queryByRole("button", { name: "Show more" })).toBeNull();
  expect(fake.live("orgs:members")).toHaveLength(1);
});

test("members: loading, and an org the caller is not in", () => {
  mount(fakeOrgs(), <MembersList orgId="org_a" />);
  expect(screen.getByRole("status").textContent).toBe("Loading…");
  cleanup();
  const fake = org("admin");
  mount(fake, <MembersList orgId="org_a" />);
  act(() => fake.fail("orgs:members", "no access to this tenant"));
  expect(screen.getByRole("alert").textContent).toBe("You don't have access to this organization.");
  // What was there before losing access is not shown any more.
  expect(screen.queryAllByRole("listitem")).toEqual([]);
});

const PENDING = [invitation("ines", "member", 2_000), invitation("oto", "owner", 9_000)];

test("invitations: a member neither sees nor reads them", () => {
  const fake = org("member", { invitations: PENDING });
  mount(fake, <InvitationsList orgId="org_a" />);
  expect(document.querySelector("[data-vitral-auth-part]")).toBeNull();
  expect(fake.live("orgs:invitations")).toEqual([]);
});

test("invitations: an admin can cancel any and send again only what they could invite", async () => {
  const fake = org("admin", { invitations: PENDING });
  fake.reply("orgs:resendInvitation", () => ({ invitationId: "ines", expiresAt: 9 }));
  fake.reply("orgs:revokeInvitation", () => ({ revoked: true }));
  mount(fake, <InvitationsList orgId="org_a" now={() => 5_000} />);
  const [ines, oto] = rows();
  expect(ines.textContent).toContain("Expired:");
  expect(oto.textContent).toContain("Expires:");
  expect(names(ines)).toEqual(["Send the invitation to ines@x.test again", "Cancel the invitation to ines@x.test"]);
  expect(names(oto)).toEqual(["Cancel the invitation to oto@x.test"]);
  click("Send the invitation to ines@x.test again");
  await status("The invitation to ines@x.test was sent again.");
  click("Cancel the invitation to ines@x.test");
  const group = screen.getByRole("group");
  // "Cancel" would mean two things here.
  expect(names(group)).toEqual(["Cancel invitation", "Keep it"]);
  click("Cancel invitation", group);
  await status("The invitation to ines@x.test was cancelled.");
  expect(fake.mutations).toEqual([
    { fn: "orgs:resendInvitation", args: { tenantId: "org_a", invitationId: "ines" } },
    { fn: "orgs:revokeInvitation", args: { tenantId: "org_a", invitationId: "ines" } },
  ]);
  act(() => fake.push("orgs:invitations", []));
  expect(screen.getByText("There are no pending invitations.")).toBeTruthy();
});

test("invitations: sent too many times", async () => {
  const fake = org("owner", { invitations: PENDING });
  fake.reply("orgs:resendInvitation", () => {
    throw new Error("too many resends");
  });
  mount(fake, <InvitationsList orgId="org_a" />);
  click("Send the invitation to oto@x.test again");
  expect((await screen.findByRole("alert")).textContent).toBe("This invitation was sent too many times.");
});

test("leave: asks, leaves, and keeps the goodbye once the org is closed to them", async () => {
  const fake = org("member");
  fake.reply("orgs:leave", () => ({ left: true }));
  const left = spy();
  mount(fake, <LeaveOrganization orgId="org_a" onLeft={left} />);
  // The owners are only counted for an owner.
  expect(fake.live("orgs:members")).toEqual([]);
  click("Leave");
  expect(fake.mutations).toEqual([]);
  click("Leave", screen.getByRole("group", { name: /Someone will have to invite you again/ }));
  await until(() => left.calls.length === 1, "left");
  expect(fake.mutations).toEqual([{ fn: "orgs:leave", args: { tenantId: "org_a" } }]);
  act(() => fake.fail("orgs:myPermissions", "no access to this tenant"));
  expect(screen.getByRole("status").textContent).toBe("You left the organization.");
  expect(screen.queryByRole("button")).toBeNull();
});

test("leave: the only owner reads why not; one of two may, and a race is an error", async () => {
  const fake = org("owner");
  mount(fake, <LeaveOrganization orgId="org_a" />);
  expect(screen.getByRole("status").textContent).toBe("You are its only owner. Make someone else an owner first.");
  expect(screen.queryByRole("button")).toBeNull();
  act(() => fake.push("orgs:members", page([...PEOPLE, member("omar", "owner")])));
  fake.reply("orgs:leave", () => {
    throw new Error("the organization needs at least one owner");
  });
  click("Leave");
  click("Leave", screen.getByRole("group"));
  expect((await screen.findByRole("alert")).textContent).toBe("An organization needs at least one owner.");
});

test("all together: an admin gets every section, a member the list and leave; no duplicate ids", () => {
  const parts = () => Array.from(document.querySelectorAll("section, form")).map((n) => n.getAttribute("data-vitral-auth-part"));
  mount(org("admin", { invitations: PENDING }), <OrganizationMembers orgId="org_a" currentUserId="iss|adan" />, "es");
  expect(parts()).toEqual([
    "orgs-members.section",
    "orgs-role.form",
    "orgs-role.form",
    "orgs-invite.form",
    "orgs-invitations.section",
    "orgs-leave.section",
  ]);
  expect(document.body.textContent).not.toMatch(/\b(orgs|common)\.[a-zA-Z]+/);
  const ids = Array.from(document.querySelectorAll("[id]")).map((n) => n.id);
  expect(new Set(ids).size).toBe(ids.length);
  expect(formOf("orgs-invite")).toBeTruthy();
  cleanup();
  mount(org("member"), <OrganizationMembers orgId="org_a" />);
  expect(parts()).toEqual(["orgs-members.section", "orgs-leave.section"]);
});
