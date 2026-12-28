// TOTP, passkeys and the step-up they may ask for.
import { afterEach, expect, test } from "bun:test";
import type { AccountPasskey } from "../../src/core/account";
import { AccountProvider, PasskeySettings, SecuritySettings, StepUpForm, TotpSettings } from "../../src/react";
import { captureConsole, cleanup, fireEvent, formOf, input, renderWith, screen, settle, spy, submit, type, until, within } from "../dom";
import { CODES, SETUP, stubAccount } from "../stub-account";
import { stubClient } from "../stub-client";

afterEach(() => cleanup());

const mount = (ui: React.ReactElement, o: Parameters<typeof renderWith>[2] = {}) => renderWith(stubClient().client, ui, o);
const click = (name: string | RegExp) => fireEvent.click(screen.getByRole("button", { name }));
const clickSoon = async (name: string | RegExp) => {
  fireEvent.click(await screen.findByRole("button", { name }));
  await settle();
};
const status = async (text: string) => until(() => screen.queryAllByRole("status").some((n) => n.textContent === text), text);
const stepUp = () => screen.findByRole("heading", { name: "Confirm it is you" });

const KEYS: AccountPasskey[] = [
  { id: "pk-a", name: "Laptop", createdAt: "2026-05-01T10:00:00.000Z" },
  { id: "pk-b", name: "Phone", createdAt: "2026-05-02T10:00:00.000Z" },
];

// ── TOTP ────────────────────────────────────────────────────────────────────

test("totp: set up → key, link and QR → code → backup codes once → on", async () => {
  const s = stubAccount();
  const text = await captureConsole(async () => {
    mount(<TotpSettings client={s.client} renderQr={(uri) => <img alt="QR code" data-uri={uri} />} />);
    await screen.findByText(/^Off\./);
    click("Set up");
    await screen.findByText(SETUP.secret);
    expect(screen.getByText(SETUP.otpauthUri)).toBeTruthy();
    expect(screen.getByAltText("QR code").getAttribute("data-uri")).toBe(SETUP.otpauthUri);
    const code = input("Code");
    expect(code.autocomplete).toBe("one-time-code");
    type("Code", "123456");
    submit(code);
    const list = await screen.findByRole("list", { name: "Backup codes" });
    expect(within(list).getAllByRole("listitem").map((li) => li.textContent)).toEqual(CODES);
    expect(screen.getByRole("status").textContent).toContain("Save these backup codes now. They are not shown again.");
    expect(document.body.innerHTML).not.toContain(SETUP.secret);
    click("I saved them");
    await screen.findByText(/^On\./);
    expect(document.body.innerHTML).not.toContain(CODES[0]);
  });
  expect(s.inputs("confirmTotp")).toEqual([{ code: "123456" }]);
  expect(text).not.toContain(SETUP.secret);
  expect(text).not.toContain(CODES[0]);
});

test("totp: a wrong code keeps the key on screen; a malformed one never leaves; cancel drops the key", async () => {
  const s = stubAccount();
  s.failNext("confirmTotp", "invalid_code");
  mount(<TotpSettings client={s.client} />);
  await clickSoon("Set up");
  await screen.findByText(SETUP.secret);
  type("Code", "12");
  submit(formOf("totp"));
  expect((await screen.findByRole("alert")).textContent).toBe("That code is not valid.");
  expect(s.inputs("confirmTotp")).toEqual([]);
  type("Code", "000000");
  submit(formOf("totp"));
  await until(() => s.inputs("confirmTotp").length === 1 && screen.queryByRole("alert") !== null, "refused");
  expect(input("Code").getAttribute("aria-invalid")).toBe("true");
  expect(screen.getByText(SETUP.secret)).toBeTruthy();
  click("Cancel");
  await screen.findByText(/^Off\./);
  expect(document.body.innerHTML).not.toContain(SETUP.secret);
  expect(screen.queryByRole("alert")).toBeNull();
});

test("totp: new backup codes with a code; turn off with a backup code", async () => {
  const s = stubAccount({ account: { totpEnabled: true } });
  mount(<TotpSettings client={s.client} />);
  await clickSoon("Get new backup codes");
  type("Code", "123456");
  submit(formOf("totp"));
  await screen.findByRole("list", { name: "Backup codes" });
  expect(s.inputs("regenerateBackupCodes")).toEqual([{ code: "123456" }]);
  click("I saved them");
  await clickSoon("Turn off");
  click("Use a backup code");
  type("Backup code", CODES[0]);
  submit(formOf("totp"));
  await status("The authenticator app is off.");
  await screen.findByText(/^Off\./);
  expect(s.inputs("removeTotp")).toEqual([{ method: "backup_code", code: CODES[0] }]);
});

test("totp: turned on in another tab, the screen says so and catches up; off when the method is off", async () => {
  const s = stubAccount();
  mount(<TotpSettings client={s.client} />);
  await screen.findByText(/^Off\./);
  s.account.totpEnabled = true;
  s.failNext("startTotp", "factor_active");
  click("Set up");
  expect((await screen.findByRole("alert")).textContent).toBe("The authenticator app is already on.");
  await screen.findByText(/^On\./);
  cleanup();
  mount(<TotpSettings client={stubAccount({ caps: { totp: false } }).client} />);
  await settle();
  expect(document.querySelector("[data-vitral-auth-part]")).toBeNull();
});

// ── step-up ─────────────────────────────────────────────────────────────────

test("reauth: with a passkey, prove it once and the same call runs again once", async () => {
  const s = stubAccount({ account: { passkeyCount: 1 } });
  s.failNext("startTotp", "reauth_required");
  const errors = spy<[{ code: string }]>();
  mount(<TotpSettings client={s.client} onError={errors} />);
  await clickSoon("Set up");
  const heading = await stepUp();
  await until(() => document.activeElement === heading, "focus on the prompt");
  await clickSoon("Use a passkey");
  await screen.findByText(SETUP.secret);
  expect(s.inputs("startTotp")).toHaveLength(2);
  expect(s.inputs("stepUpWithPasskey")).toHaveLength(1);
  expect(screen.queryByRole("heading", { name: "Confirm it is you" })).toBeNull();
  // Asked for, not failed.
  expect(errors.calls).toEqual([]);
});

test("reauth: if the repeated call still wants it, it is an error and there is no second prompt", async () => {
  const s = stubAccount({ account: { passkeyCount: 1 } });
  s.failNext("startTotp", "reauth_required", "reauth_required");
  mount(<TotpSettings client={s.client} />);
  await clickSoon("Set up");
  await clickSoon("Use a passkey");
  expect((await screen.findByRole("alert")).textContent).toContain("Sign out, sign in again");
  expect(screen.queryByRole("heading", { name: "Confirm it is you" })).toBeNull();
  expect(s.inputs("startTotp")).toHaveLength(2);
});

test("reauth: with neither factor, it says to sign in again and offers nothing else", async () => {
  const s = stubAccount();
  s.failNext("startTotp", "reauth_required");
  mount(<TotpSettings client={s.client} />);
  await clickSoon("Set up");
  await status("This change needs a recent sign-in. Sign out, sign in again and repeat it within 10 minutes.");
  expect(screen.getAllByRole("button").map((b) => b.textContent)).toEqual(["Cancel"]);
  click("Cancel");
  await screen.findByRole("button", { name: "Set up" });
  expect(s.inputs("startTotp")).toHaveLength(1);
});

test("reauth: a passkey this browser cannot use does not count", async () => {
  const s = stubAccount({ account: { passkeyCount: 1 }, webauthn: false });
  mount(<StepUpForm client={s.client} onDone={() => undefined} />);
  await status("This change needs a recent sign-in. Sign out, sign in again and repeat it within 10 minutes.");
});

test("step-up: a code, a backup code, a wrong one and a closed passkey prompt", async () => {
  const s = stubAccount({ account: { totpEnabled: true, passkeyCount: 1 } });
  s.failNext("stepUpWithCode", "invalid_code");
  s.failNext("stepUpWithPasskey", "passkey_cancelled");
  const done = spy();
  const errors = spy<[{ code: string }]>();
  mount(<StepUpForm client={s.client} onDone={done} onError={errors} />);
  await screen.findByLabelText("Code");
  click("Use a passkey");
  await status("The passkey was not used. Try again or use another way.");
  expect(screen.queryByRole("alert")).toBeNull();
  type("Code", "123456");
  submit(formOf("step-up"));
  expect((await screen.findByRole("alert")).textContent).toBe("That code is not valid.");
  expect(done.calls).toHaveLength(0);
  click("Use a backup code");
  type("Backup code", CODES[1]);
  submit(formOf("step-up"));
  await until(() => done.calls.length === 1, "done");
  expect(s.inputs("stepUpWithCode")).toEqual([
    { method: "totp", code: "123456" },
    { method: "backup_code", code: CODES[1] },
  ]);
  expect(errors.calls.map(([e]) => e.code)).toEqual(["invalid_code"]);
});

// ── passkeys ────────────────────────────────────────────────────────────────

test("passkeys: add with a name and without one", async () => {
  const s = stubAccount();
  mount(<PasskeySettings client={s.client} />);
  await screen.findByText("You have no passkeys.");
  type("Name (optional)", "  Laptop ");
  submit(formOf("passkeys"));
  await status("The passkey “Laptop” was added.");
  await screen.findByRole("button", { name: "Remove Laptop" });
  expect(input("Name (optional)").value).toBe("");
  submit(formOf("passkeys"));
  await until(() => s.inputs("addPasskey").length === 2, "second");
  expect(s.inputs("addPasskey")).toEqual([{ name: "Laptop" }, {}]);
});

test("passkeys: closing the browser's prompt is a notice, not an error", async () => {
  const s = stubAccount();
  s.failNext("addPasskey", "passkey_cancelled");
  const errors = spy();
  mount(<PasskeySettings client={s.client} onError={errors} />);
  await screen.findByText("You have no passkeys.");
  submit(formOf("passkeys"));
  await status("No passkey was added.");
  expect(screen.queryByRole("alert")).toBeNull();
  expect(errors.calls).toEqual([]);
});

test("passkeys: a refused one is an error; a name that is too long never leaves", async () => {
  const s = stubAccount();
  s.failNext("addPasskey", "too_many_passkeys");
  mount(<PasskeySettings client={s.client} />);
  await screen.findByText("You have no passkeys.");
  type("Name (optional)", "x".repeat(65));
  submit(formOf("passkeys"));
  expect((await screen.findByRole("alert")).textContent).toBe("Enter a name of up to 64 characters.");
  expect(s.inputs("addPasskey")).toEqual([]);
  type("Name (optional)", "Laptop");
  submit(formOf("passkeys"));
  await until(() => screen.queryByRole("alert")?.textContent === "You have too many passkeys. Remove one first.", "refused");
});

test("passkeys: rename in place", async () => {
  const s = stubAccount({ passkeys: KEYS });
  mount(<PasskeySettings client={s.client} />);
  await clickSoon("Rename Laptop");
  const field = input("New name for Laptop");
  expect(field.value).toBe("Laptop");
  type("New name for Laptop", " ");
  submit(field);
  expect((await screen.findByRole("alert")).textContent).toBe("Enter a name of up to 64 characters.");
  type("New name for Laptop", "Work laptop");
  submit(field);
  await status("The passkey is now called “Work laptop”.");
  await screen.findByRole("button", { name: "Rename Work laptop" });
  expect(s.inputs("renamePasskey")).toEqual([{ id: "pk-a", name: "Work laptop" }]);
});

test("passkeys: remove asks in place, then steps up with a code and repeats it", async () => {
  const s = stubAccount({ passkeys: KEYS, account: { totpEnabled: true } });
  s.failNext("removePasskey", "reauth_required");
  mount(<PasskeySettings client={s.client} />);
  await clickSoon("Remove Phone");
  const group = screen.getByRole("group", { name: "Remove Phone? You will not be able to use it here again." });
  await until(() => document.activeElement?.textContent?.startsWith("Remove Phone?") === true, "focus on the question");
  fireEvent.click(within(group).getByRole("button", { name: "Cancel" }));
  expect(s.inputs("removePasskey")).toEqual([]);
  await until(() => document.activeElement === screen.getByRole("button", { name: "Remove Phone" }), "focus back");
  click("Remove Phone");
  fireEvent.click(within(screen.getByRole("group")).getByRole("button", { name: "Remove" }));
  await stepUp();
  type("Code", "123456", await screen.findByLabelText("Code").then((el) => el.closest("form")!));
  submit(formOf("step-up"));
  await status("The passkey “Phone” was removed.");
  await until(() => screen.queryByRole("button", { name: "Remove Phone" }) === null, "row gone");
  expect(s.inputs("removePasskey")).toEqual([{ id: "pk-b" }, { id: "pk-b" }]);
});

test("passkeys: without WebAuthn there is no form but the list still works; nothing with the method off", async () => {
  const s = stubAccount({ passkeys: KEYS, webauthn: false });
  mount(<PasskeySettings client={s.client} />);
  await screen.findByRole("button", { name: "Remove Laptop" });
  await status("This browser does not support passkeys, so you cannot add one here.");
  expect(screen.queryByRole("button", { name: "Add a passkey" })).toBeNull();
  cleanup();
  const off = stubAccount({ caps: { passkeys: false } });
  mount(<PasskeySettings client={off.client} />);
  await settle();
  expect(document.querySelector("[data-vitral-auth-part]")).toBeNull();
  expect(off.calls.map((c) => c.method)).not.toContain("listPasskeys");
});

// ── all of it ───────────────────────────────────────────────────────────────

test("security settings: every screen under one client, in StrictMode, in es, with no missing text", async () => {
  const s = stubAccount({
    passkeys: KEYS,
    sessions: [{ id: "here", device: null, createdAt: "2026-05-01T10:00:00.000Z", lastSeenAt: "2026-05-01T10:00:00.000Z", current: true }],
  });
  mount(<SecuritySettings client={s.client} onSignedOut={() => undefined} />, { strict: true, locale: "es" });
  await until(() => document.querySelectorAll("li").length === 3, "loaded");
  const parts = Array.from(document.querySelectorAll("[data-vitral-auth-part]")).map((n) => n.getAttribute("data-vitral-auth-part"));
  for (const part of ["change-password.form", "totp.section", "passkeys.section", "sessions.section"]) expect(parts).toContain(part);
  // A key without a text would show as the key.
  expect(document.body.textContent).not.toMatch(/\b(totp|passkeys|sessions|changePassword|common|fields|errors)\.[a-zA-Z]+/);
  const ids = Array.from(document.querySelectorAll("[id]")).map((n) => n.id);
  expect(new Set(ids).size).toBe(ids.length);
});

test("security settings: takes the provider's client", async () => {
  const s = stubAccount();
  mount(
    <AccountProvider client={s.client}>
      <SecuritySettings onSignedOut={() => undefined} />
    </AccountProvider>,
  );
  await screen.findByText(/^Off\./);
  expect(s.inputs("getAccount")).toHaveLength(1);
});
