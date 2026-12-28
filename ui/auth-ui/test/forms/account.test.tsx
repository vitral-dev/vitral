// Profile, change password and sessions.
import { afterEach, expect, test } from "bun:test";
import type { AccountSession } from "../../src/core/account";
import { AccountProfile, AccountProvider, ChangePasswordForm, SessionsList } from "../../src/react";
import { cleanup, fireEvent, formOf, input, renderWith, screen, settle, spy, submit, type, until, within } from "../dom";
import { stubAccount } from "../stub-account";
import { stubClient } from "../stub-client";

afterEach(() => cleanup());

const mount = (ui: React.ReactElement, o: Parameters<typeof renderWith>[2] = {}) => renderWith(stubClient().client, ui, o);
const status = async (text: string) => until(() => screen.queryAllByRole("status").some((n) => n.textContent === text), text);

test("profile: id, email with its state, password and providers; no inputs", async () => {
  const s = stubAccount({ account: { providers: ["google", "github", "claude", "acme"] } });
  mount(<AccountProfile client={s.client} />);
  expect(screen.getByRole("status").textContent).toBe("Loading…");
  await screen.findByText("user-1");
  const region = screen.getByRole("region", { name: "Your account" });
  expect(region.getAttribute("data-vitral-auth-part")).toBe("account.section");
  expect(region.getAttribute("aria-busy")).toBe("false");
  const text = region.textContent!;
  expect(text).toContain("ana@example.test (verified)");
  expect(text).toContain("PasswordSet");
  expect(text).toContain("Google, GitHub, Claude, acme");
  expect(region.querySelectorAll("input, button")).toHaveLength(0);
});

test("profile: no email, no password, no providers; and an unverified email, in es", async () => {
  const none = stubAccount({ account: { email: null, emailVerified: false, hasPassword: false } });
  mount(<AccountProfile client={none.client} />);
  await screen.findByText("No verified email");
  expect(screen.getByText("Not set")).toBeTruthy();
  expect(screen.getByText("None")).toBeTruthy();
  cleanup();
  const es = stubAccount({ account: { emailVerified: false } });
  mount(<AccountProfile client={es.client} />, { locale: "es" });
  await screen.findByText("ana@example.test (sin verificar)");
});

test("profile: a failed load is an alert with a way to try again", async () => {
  const s = stubAccount();
  s.failNext("getAccount", "network");
  mount(<AccountProfile client={s.client} />);
  expect((await screen.findByRole("alert")).textContent).toContain("Could not reach the server");
  fireEvent.click(screen.getByRole("button", { name: "Try again" }));
  await screen.findByText("user-1");
  expect(screen.queryByRole("alert")).toBeNull();
});

test("a client that rejects is an unknown error, not a crash", async () => {
  const s = stubAccount({ impl: { getAccount: () => Promise.reject(new Error("boom")) } });
  mount(<AccountProfile client={s.client} />);
  expect((await screen.findByRole("alert")).textContent).toBe("Something went wrong. Try again.");
});

test("a screen without a client or a provider says what is missing", () => {
  const saved = console.error;
  console.error = () => undefined;
  try {
    expect(() => mount(<AccountProfile />)).toThrow("AccountProvider");
  } finally {
    console.error = saved;
  }
});

test("change password: sends both, says the other sessions ended, and empties the fields", async () => {
  const s = stubAccount();
  const changed = spy();
  mount(<ChangePasswordForm client={s.client} onChanged={changed} />);
  const form = formOf("change-password");
  expect(form.textContent).toContain("Your other sessions will be signed out.");
  expect(input("Current password").autocomplete).toBe("current-password");
  expect(input("New password").autocomplete).toBe("new-password");
  expect(input("Repeat the new password").autocomplete).toBe("new-password");
  type("Current password", "old-password-1");
  type("New password", "new-password-1");
  type("Repeat the new password", "new-password-1");
  s.hold();
  submit(form);
  submit(form);
  await until(() => form.getAttribute("aria-busy") === "true", "busy");
  s.release();
  await status("Your password was changed. Your other sessions were signed out.");
  expect(s.inputs("changePassword")).toEqual([{ currentPassword: "old-password-1", newPassword: "new-password-1" }]);
  expect(changed.calls).toHaveLength(1);
  for (const label of ["Current password", "New password", "Repeat the new password"]) expect(input(label).value).toBe("");
  // Never in the markup.
  expect(document.body.innerHTML).not.toContain("password-1");
});

test("change password: a wrong current password lands on that field", async () => {
  const s = stubAccount();
  s.failNext("changePassword", "invalid_password");
  const errors = spy<[{ code: string }]>();
  mount(<ChangePasswordForm client={s.client} onError={errors} />);
  type("Current password", "wrong-password");
  type("New password", "new-password-1");
  type("Repeat the new password", "new-password-1");
  submit(formOf("change-password"));
  const alert = await screen.findByRole("alert");
  expect(alert.textContent).toBe("That is not your current password.");
  const current = input("Current password");
  expect(current.getAttribute("aria-invalid")).toBe("true");
  expect(current.getAttribute("aria-describedby")).toContain(alert.id);
  expect(input("New password").getAttribute("aria-invalid")).not.toBe("true");
  expect(current.value).toBe("");
  expect(errors.calls.map(([e]) => e.code)).toEqual(["invalid_password"]);
});

test("change password: empty, short and mismatched passwords never leave the browser", async () => {
  const s = stubAccount();
  mount(<ChangePasswordForm client={s.client} />);
  const attempt = async (current: string, next: string, again: string, message: string, field: string) => {
    type("Current password", current);
    type("New password", next);
    type("Repeat the new password", again);
    submit(formOf("change-password"));
    await until(() => screen.queryByRole("alert")?.textContent === message, message);
    expect(input(field).getAttribute("aria-invalid")).toBe("true");
  };
  await attempt("", "new-password-1", "new-password-1", "That is not your current password.", "Current password");
  await attempt("old-password-1", "short", "short", "The password is too short.", "New password");
  await attempt("old-password-1", "new-password-1", "new-password-2", "The two passwords are not the same.", "Repeat the new password");
  expect(s.inputs("changePassword")).toEqual([]);
});

test("change password: without the confirm field, without a password, and with the method off", async () => {
  const s = stubAccount();
  mount(<ChangePasswordForm client={s.client} confirm={false} />);
  expect(screen.queryByLabelText("Repeat the new password")).toBeNull();
  type("Current password", "old-password-1");
  type("New password", "new-password-1");
  submit(formOf("change-password"));
  await until(() => s.inputs("changePassword").length === 1, "sent");
  cleanup();

  mount(<ChangePasswordForm client={stubAccount({ account: { hasPassword: false } }).client} />);
  await status("This account has no password. It signs in another way.");
  expect(document.querySelector("input")).toBeNull();
  cleanup();

  mount(<ChangePasswordForm client={stubAccount({ caps: { password: false } }).client} />);
  await settle();
  expect(document.querySelector("[data-vitral-auth-part]")).toBeNull();
});

const session = (id: string, o: Partial<AccountSession> = {}): AccountSession => ({
  id,
  device: "Chrome on macOS",
  createdAt: "2026-05-01T10:00:00.000Z",
  lastSeenAt: "2026-05-02T10:00:00.000Z",
  current: false,
  ...o,
});
const SESSIONS = [
  session("old", { device: null }),
  session("new", { device: "Safari on iOS", lastSeenAt: "2026-05-03T10:00:00.000Z" }),
  session("here", { current: true, lastSeenAt: "2026-05-01T12:00:00.000Z" }),
];

test("sessions: this one first, then the most recent, each with a button that names it", async () => {
  const s = stubAccount({ sessions: SESSIONS });
  mount(<SessionsList client={s.client} onSignedOut={() => undefined} />);
  const list = await screen.findByRole("list", { name: "Sessions and devices" });
  const rows = within(list).getAllByRole("listitem");
  expect(rows.map((r) => r.querySelector('[data-vitral-auth-part="sessions.term"]')!.textContent)).toEqual([
    "Chrome on macOS",
    "Safari on iOS",
    "Unknown device",
  ]);
  expect(rows[0].textContent).toContain("This device");
  expect(rows[1].textContent).not.toContain("This device");
  expect(rows[1].textContent).toMatch(/Last active: May \d+, 2026/);
  within(rows[0]).getByRole("button", { name: "Sign out this device (Chrome on macOS)" });
  within(rows[1]).getByRole("button", { name: /^Sign out Safari on iOS, last active May/ });
});

test("sessions: signing one out reloads the list, says so and keeps the focus in the screen", async () => {
  const s = stubAccount({ sessions: SESSIONS });
  const out = spy();
  mount(<SessionsList client={s.client} onSignedOut={out} />);
  fireEvent.click(await screen.findByRole("button", { name: /Sign out Safari on iOS/ }));
  await status("Safari on iOS was signed out.");
  await until(() => screen.getAllByRole("listitem").length === 2, "row gone");
  expect(s.inputs("revokeSession")).toEqual([{ id: "new" }]);
  expect(document.activeElement).toBe(screen.getByRole("heading", { name: "Sessions and devices" }));
  expect(out.calls).toHaveLength(0);
});

test("sessions: signing out this device calls back; the others go with one button", async () => {
  const s = stubAccount({ sessions: SESSIONS });
  const out = spy();
  mount(<SessionsList client={s.client} onSignedOut={out} />);
  fireEvent.click(await screen.findByRole("button", { name: "Sign out all other sessions" }));
  await status("Your other sessions were signed out.");
  await until(() => screen.getAllByRole("listitem").length === 1, "only this one");
  expect(screen.queryByRole("button", { name: "Sign out all other sessions" })).toBeNull();
  expect(out.calls).toHaveLength(0);
  fireEvent.click(screen.getByRole("button", { name: /Sign out this device/ }));
  await until(() => out.calls.length === 1, "signed out");
});

test("sessions: an error keeps the list; a load error can be tried again", async () => {
  const s = stubAccount({ sessions: SESSIONS });
  s.failNext("listSessions", "network");
  s.failNext("revokeSession", "rate_limited");
  mount(<SessionsList client={s.client} onSignedOut={() => undefined} />);
  fireEvent.click(await screen.findByRole("button", { name: "Try again" }));
  fireEvent.click(await screen.findByRole("button", { name: /Sign out Safari/ }));
  expect((await screen.findByRole("alert")).textContent).toContain("Too many attempts");
  expect(screen.getAllByRole("listitem")).toHaveLength(3);
});

test("one provider: one account read for all, and a change in one screen refreshes the others", async () => {
  const s = stubAccount({ sessions: SESSIONS });
  mount(
    <AccountProvider client={s.client}>
      <AccountProfile />
      <ChangePasswordForm />
      <SessionsList onSignedOut={() => undefined} />
    </AccountProvider>,
  );
  await screen.findByRole("list", { name: "Sessions and devices" });
  expect(s.inputs("getAccount")).toHaveLength(1);
  type("Current password", "old-password-1");
  type("New password", "new-password-1");
  type("Repeat the new password", "new-password-1");
  submit(formOf("change-password"));
  await until(() => s.inputs("listSessions").length === 2 && s.inputs("getAccount").length === 2, "read again");
});
