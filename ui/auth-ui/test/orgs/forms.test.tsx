// The org forms: role options follow `assignable`, errors render from the catalog, local checks
// skip the request, and the invitation screen.
import { afterEach, expect, test } from "bun:test";
import type { ReactNode } from "react";
import { AuthUIProvider } from "../../src/react";
import { CreateOrganizationForm, InvitationAccept, InviteMemberForm, MemberRoleForm, OrgsProvider } from "../../src/orgs";
import { act, cleanup, fireEvent, formOf, render, screen, submit, type, until, within } from "../dom";
import { stubClient } from "../stub-client";
import { fakeOrgs, memoryStore } from "./fake-orgs";

afterEach(() => cleanup());

function mount(fake: ReturnType<typeof fakeOrgs>, ui: ReactNode, o: { locale?: string; store?: ReturnType<typeof memoryStore> } = {}) {
  const tree = (
    <OrgsProvider client={fake.transport} store={o.store ?? memoryStore()}>
      {ui}
    </OrgsProvider>
  );
  return render(o.locale ? <AuthUIProvider client={stubClient().client} locale={o.locale}>{tree}</AuthUIProvider> : tree);
}

function options(form: HTMLElement): string[] {
  return Array.from(form.querySelectorAll("option")).map((o) => o.getAttribute("value")!);
}

const perms = (role: string, assignable: string[]) => ({ role, permissions: [], assignable });

test("invite: the role options are what the caller may assign; a member sees no form", () => {
  const fake = fakeOrgs({ "orgs:myPermissions": perms("admin", ["admin", "member"]) });
  mount(fake, <InviteMemberForm orgId="org_a" />);
  const form = formOf("orgs-invite");
  expect(options(form)).toEqual(["admin", "member"]);
  expect((form.querySelector("select") as HTMLSelectElement).value).toBe("member");
  expect(fake.live("orgs:myPermissions")).toEqual([{ tenantId: "org_a" }]);
  cleanup();
  const owner = fakeOrgs({ "orgs:myPermissions": perms("owner", ["owner", "admin", "member"]) });
  mount(owner, <InviteMemberForm orgId="org_a" />);
  expect(options(formOf("orgs-invite"))).toEqual(["owner", "admin", "member"]);
  cleanup();
  const member = fakeOrgs({ "orgs:myPermissions": perms("member", []) });
  mount(member, <InviteMemberForm orgId="org_a" />);
  expect(document.querySelector('[data-vitral-auth-part="orgs-invite.form"]')).toBeNull();
});

test("invite: sends email and role, shows the notice; an error renders in the alert, also in es", async () => {
  const fake = fakeOrgs({ "orgs:myPermissions": perms("owner", ["owner", "admin", "member"]) });
  fake.reply("orgs:invite", () => ({ invitationId: "inv1", expiresAt: 9 }));
  const invited: unknown[] = [];
  mount(fake, <InviteMemberForm orgId="org_a" onInvited={(v) => invited.push(v)} />);
  const form = formOf("orgs-invite");
  type("Email", "beto@example.test", form);
  fireEvent.change(form.querySelector("select")!, { target: { value: "admin" } });
  submit(form);
  await until(() => invited.length === 1, "invited");
  expect(fake.mutations).toEqual([{ fn: "orgs:invite", args: { tenantId: "org_a", email: "beto@example.test", role: "admin" } }]);
  expect(within(form).getByRole("status").textContent).toBe("Invitation sent.");
  cleanup();

  const es = fakeOrgs({ "orgs:myPermissions": perms("admin", ["admin", "member"]) });
  es.reply("orgs:invite", () => {
    throw new Error("already a member");
  });
  mount(es, <InviteMemberForm orgId="org_a" />, { locale: "es" });
  const esForm = formOf("orgs-invite");
  type("Correo", "beto@example.test", esForm);
  submit(esForm);
  const alert = await screen.findByRole("alert");
  expect(alert.textContent).toBe("Esa persona ya es miembro.");
  expect(within(esForm).getByLabelText("Correo").getAttribute("aria-invalid")).toBe("true");
});

test("invite: a malformed email is a local check, no request", async () => {
  const fake = fakeOrgs({ "orgs:myPermissions": perms("admin", ["admin", "member"]) });
  mount(fake, <InviteMemberForm orgId="org_a" />);
  const form = formOf("orgs-invite");
  type("Email", "not-an-email", form);
  submit(form);
  expect((await screen.findByRole("alert")).textContent).toBe("Enter a valid email address.");
  expect(fake.mutations).toEqual([]);
});

test("member role: an admin facing an owner sees nothing; facing a member, admin and member", async () => {
  const fake = fakeOrgs({ "orgs:myPermissions": perms("admin", ["admin", "member"]) });
  mount(fake, <MemberRoleForm orgId="org_a" userId="iss|o" role="owner" />);
  expect(document.querySelector('[data-vitral-auth-part="orgs-role.form"]')).toBeNull();
  cleanup();
  fake.reply("orgs:setRole", (args) => ({ userId: args.userId as string, role: args.role as string, changed: true }));
  const saved: string[] = [];
  mount(fake, <MemberRoleForm orgId="org_a" userId="iss|m" role="member" onSaved={(r) => saved.push(r)} />);
  const form = formOf("orgs-role");
  expect(options(form)).toEqual(["admin", "member"]);
  fireEvent.change(form.querySelector("select")!, { target: { value: "admin" } });
  submit(form);
  await until(() => saved.length === 1, "saved");
  expect(saved).toEqual(["admin"]);
  expect(fake.mutations.at(-1)).toEqual({ fn: "orgs:setRole", args: { tenantId: "org_a", userId: "iss|m", role: "admin" } });
  // The last-owner refusal shows its message.
  fake.reply("orgs:setRole", () => {
    throw new Error("the organization needs at least one owner");
  });
  submit(form);
  expect((await screen.findByRole("alert")).textContent).toBe("An organization needs at least one owner.");
});

test("create: a blank slug comes from the name, the new org becomes active; a bad slug never leaves", async () => {
  const fake = fakeOrgs({ "orgs:mine": [] });
  fake.reply("orgs:create", (args) => ({ orgId: "org_n", slug: args.slug as string }));
  const store = memoryStore();
  const created: unknown[] = [];
  mount(fake, <CreateOrganizationForm onCreated={(v) => created.push(v)} />, { store });
  const form = formOf("orgs-create");
  type("URL name", "Mal Slug", form);
  type("Name", "My Team", form);
  submit(form);
  expect((await screen.findByRole("alert")).textContent).toContain("lowercase letters");
  expect(fake.mutations).toEqual([]);
  type("URL name", "", form);
  submit(form);
  await until(() => created.length === 1, "created");
  expect(fake.mutations).toEqual([{ fn: "orgs:create", args: { name: "My Team", slug: "my-team" } }]);
  expect(store.get()).toBe("org_n");
  expect(within(form).getByRole("status").textContent).toBe("Organization created.");
});

const ref = { orgId: "org_a", invitationId: "inv1", token: "0123456789ABCDEFGHJKMNPQRSTVWXYZ" };
const preview = (o: Record<string, unknown> = {}) => ({
  orgName: "Acme",
  role: "admin",
  inviterName: "Ana",
  expiresAt: 2_000,
  status: "pending",
  emailMatches: true,
  ...o,
});

test("invitation: preview, accept, and the accepted notice", async () => {
  const fake = fakeOrgs({ "orgs:invitationPreview": preview() });
  fake.reply("orgs:acceptInvitation", () => ({ orgId: "org_a", role: "admin" }));
  const accepted: unknown[] = [];
  mount(fake, <InvitationAccept invitation={ref} now={() => 1_000} onAccepted={(v) => accepted.push(v)} />);
  const form = formOf("orgs-invitation");
  expect(form.textContent).toContain("Accept this invitation to join Acme.");
  expect(form.textContent).toContain("Role: Admin");
  expect(form.textContent).toContain("Invited by Ana.");
  expect(fake.live("orgs:invitationPreview")).toEqual([{ tenantId: "org_a", invitationId: "inv1", token: ref.token }]);
  fireEvent.click(within(form).getByRole("button", { name: "Accept invitation" }));
  await until(() => accepted.length === 1, "accepted");
  expect(fake.mutations).toEqual([{ fn: "orgs:acceptInvitation", args: { tenantId: "org_a", invitationId: "inv1", token: ref.token } }]);
  // The preview now says accepted: the screen keeps the success, not "already used".
  act(() => fake.push("orgs:invitationPreview", preview({ status: "accepted" })));
  expect(within(form).getByRole("status").textContent).toBe("You joined Acme.");
  expect(within(form).queryByRole("alert")).toBeNull();
});

test("invitation: other account, expired, invalid link, closed; decline", async () => {
  const other = fakeOrgs({ "orgs:invitationPreview": preview({ emailMatches: false }) });
  mount(other, <InvitationAccept invitation={ref} now={() => 1_000} />);
  expect(formOf("orgs-invitation").textContent).toContain("sent to another email address");
  expect(screen.queryByRole("button")).toBeNull();
  cleanup();

  mount(fakeOrgs({ "orgs:invitationPreview": preview() }), <InvitationAccept invitation={ref} now={() => 2_000} />);
  expect(screen.getByRole("alert").textContent).toBe("This invitation has expired. Ask for a new one.");
  cleanup();

  const bad = fakeOrgs();
  bad.fail("orgs:invitationPreview", "invalid invitation");
  mount(bad, <InvitationAccept invitation={ref} />, { locale: "es" });
  expect(screen.getByRole("alert").textContent).toBe("Este enlace de invitación no es válido.");
  cleanup();

  mount(fakeOrgs(), <InvitationAccept invitation={null} />);
  expect(screen.getByRole("alert").textContent).toBe("This invitation link is not valid.");
  cleanup();

  mount(fakeOrgs({ "orgs:invitationPreview": preview({ status: "accepted" }) }), <InvitationAccept invitation={ref} now={() => 1} />);
  expect(screen.getByRole("alert").textContent).toBe("This invitation was already used.");
  cleanup();

  const fake = fakeOrgs({ "orgs:invitationPreview": preview() });
  fake.reply("orgs:declineInvitation", () => ({ declined: true }));
  let declined = 0;
  mount(fake, <InvitationAccept invitation={ref} now={() => 1} onDeclined={() => declined++} />);
  fireEvent.click(screen.getByRole("button", { name: "Decline" }));
  await until(() => declined === 1, "declined");
  expect(fake.mutations).toEqual([{ fn: "orgs:declineInvitation", args: { tenantId: "org_a", invitationId: "inv1" } }]);
  expect(screen.getByRole("status").textContent).toBe("Invitation declined.");
});
