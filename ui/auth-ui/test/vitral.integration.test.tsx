// Against the real engine: sign-up + email code with the forms, TOTP turned on with its screen,
// sign-out, password sign-in → backup code, email OTP → backup code, then the account screens. Starts the server like
// The auth client (`client/auth/test/server.ts`). The 2FA logins use backup codes so nothing depends on
// the TOTP time window.
import { afterAll, beforeAll, expect, test } from "bun:test";
import { psql, startServer, type TestServer } from "../../../client/auth/test/server";
import { createVitralAccountAdapter, createVitralAdapter } from "../src/adapters/vitral";
import type { AccountClient } from "../src/core/account";
import type { AuthClient } from "../src/core/client";
import { AccountProfile, ChangePasswordForm, SessionsList, SignInFlow, SignOutButton, SignUpFlow, TotpSettings } from "../src/react";
import { createVitralAuth, type VitralAuthClient } from "../src/vitral/auth-client";
import { nativeFetch } from "./happy-dom";
import { cleanup, fireEvent, formOf, renderWith, screen, spy, submit, type, until, within } from "./dom";
import { totpNow } from "../../../client/auth/test/totp";

const PASSWORD = "test-secure-password-c3";

let server: TestServer | null = null;
let auth: VitralAuthClient | null = null;
let client: AuthClient | null = null;
let account: AccountClient | null = null;
const email = `c3-${crypto.randomUUID()}@x.test`;
let backupCodes: string[] = [];

beforeAll(async () => {
  server = await startServer({ dbPrefix: "vitral_c3_", env: { SCENES_DIR: "ui/auth-ui/test/scenes" } });
  auth = createVitralAuth({ url: server.httpUrl, fetch: nativeFetch, storage: "memory", locks: null, sync: false, autoRefresh: false });
  client = createVitralAdapter({ auth, methods: ["password", "otp", "totp"] });
  account = createVitralAccountAdapter({ auth, methods: ["password", "otp", "totp"] });
}, 150_000);

afterAll(async () => {
  cleanup();
  auth?.dispose();
  await server?.stop();
}, 30_000);

async function emailCode(template: "otp"): Promise<string> {
  const sql =
    "SELECT args->>'code' FROM jobs WHERE name = 'email:sendAuthEmail' AND args->>'template' = '" +
    template +
    `' AND args->>'email' = '${email.replaceAll("'", "''")}' ORDER BY run_at DESC LIMIT 1`;
  const out = (await psql(server!.dbUrl, ["-tAc", sql])).trim();
  if (!/^\d{8}$/.test(out)) throw new Error("no code in jobs");
  return out;
}

test("1. sign-up with the forms, the 8-digit code from jobs, signed in", async () => {
  const signedIn = spy();
  renderWith(client!, <SignUpFlow onSignedIn={signedIn} />);
  const form = formOf("sign-up");
  expect(within(form).queryByLabelText("Name")).toBeNull();
  type("Email", email, form);
  type("Password", PASSWORD, form);
  submit(form);
  await screen.findByRole("heading", { name: "Check your email" }, { timeout: 10_000 });
  const verify = formOf("verify-email");
  type("Code", await server!.verificationCode(email), verify);
  submit(verify);
  await until(() => signedIn.calls.length === 1, "signedIn after verify");
  expect(auth!.getState().status).toBe("signedIn");
  cleanup();
}, 30_000);

test("2. the profile, then TOTP turned on with its screen; ten backup codes", async () => {
  renderWith(client!, <AccountProfile client={account!} />);
  await screen.findByText(`${email} (verified)`, undefined, { timeout: 10_000 });
  expect(screen.getByRole("region", { name: "Your account" }).textContent).toContain("PasswordSet");
  cleanup();

  let uri = "";
  const renderQr = (value: string) => {
    uri = value;
    return null;
  };
  renderWith(client!, <TotpSettings client={account!} renderQr={renderQr} />);
  fireEvent.click(await screen.findByRole("button", { name: "Set up" }, { timeout: 10_000 }));
  const code = await screen.findByLabelText("Code", undefined, { timeout: 10_000 });
  const secret = new URL(uri).searchParams.get("secret")!;
  expect(screen.getByText(secret)).toBeTruthy();
  type("Code", await totpNow(secret));
  submit(code);
  const list = await screen.findByRole("list", { name: "Backup codes" }, { timeout: 10_000 });
  backupCodes = within(list).getAllByRole("listitem").map((li) => li.textContent!);
  expect(backupCodes.length).toBe(10);
  fireEvent.click(screen.getByRole("button", { name: "I saved them" }));
  await screen.findByText(/^On\./, undefined, { timeout: 10_000 });
  cleanup();
}, 30_000);

test("3. SignOutButton signs out", async () => {
  const out = spy();
  renderWith(client!, <SignOutButton onSignedOut={out} />);
  fireEvent.click(screen.getByRole("button", { name: "Sign out" }));
  await until(() => out.calls.length === 1, "signed out");
  expect(auth!.getState()).toEqual({ status: "signedOut" });
  cleanup();
}, 30_000);

test("4. SignInFlow: password, a wrong TOTP, then backup code #1; amr has totp", async () => {
  const signedIn = spy();
  renderWith(client!, <SignInFlow onSignedIn={signedIn} />);
  const form = formOf("sign-in");
  type("Email", email, form);
  type("Password", PASSWORD, form);
  submit(form);
  await screen.findByRole("heading", { name: "Authenticator code" }, { timeout: 10_000 });
  const mfa = formOf("two-factor");
  type("Code", "000000", mfa);
  submit(mfa);
  // A real TOTP of 000000 within ±1 step is possible but negligible; the engine says `invalid code`.
  expect((await within(mfa).findByRole("alert", undefined, { timeout: 10_000 })).textContent).toBe("That code is not valid.");
  fireEvent.click(within(mfa).getByRole("button", { name: "Use a backup code" }));
  type("Backup code", backupCodes[0], mfa);
  submit(mfa);
  await until(() => signedIn.calls.length === 1, "signedIn after backup code");
  const state = auth!.getState();
  if (state.status !== "signedIn") throw new Error("not signed in");
  expect(state.amr).toContain("totp");
  cleanup();
  await client!.signOut();
}, 30_000);

test("5. SignInFlow email OTP: the code from jobs, then backup code #2", async () => {
  expect(auth!.getState()).toEqual({ status: "signedOut" });
  const signedIn = spy();
  renderWith(client!, <SignInFlow onSignedIn={signedIn} />);
  let otp = formOf("email-sign-in");
  type("Email", email, otp);
  submit(otp);
  await screen.findByLabelText("Code", undefined, { timeout: 10_000 });
  otp = formOf("email-sign-in");
  type("Code", await emailCode("otp"), otp);
  submit(otp);
  await screen.findByRole("heading", { name: "Authenticator code" }, { timeout: 10_000 });
  const mfa = formOf("two-factor");
  fireEvent.click(within(mfa).getByRole("button", { name: "Use a backup code" }));
  type("Backup code", backupCodes[1], mfa);
  submit(mfa);
  await until(() => signedIn.calls.length === 1, "signedIn after OTP + backup code");
  const state = auth!.getState();
  if (state.status !== "signedIn") throw new Error("not signed in");
  expect(state.amr).toEqual(expect.arrayContaining(["otp", "totp"]));
  cleanup();
}, 30_000);

test("6. SessionsList: another session appears, and one button closes it", async () => {
  const other = createVitralAuth({ url: server!.httpUrl, fetch: nativeFetch, storage: "memory", locks: null, sync: false, autoRefresh: false });
  try {
    const second = createVitralAdapter({ auth: other, methods: ["password", "totp"] });
    const first = await second.signInWithPassword({ email, password: PASSWORD });
    if (!first.ok || first.value.status !== "mfaRequired") throw new Error("expected a second factor");
    const done = await second.verifyMfa({ challenge: first.value.challenge, method: "backup_code", code: backupCodes[2] });
    expect(done.ok).toBe(true);

    renderWith(client!, <SessionsList client={account!} onSignedOut={() => undefined} />);
    await until(() => screen.queryAllByRole("listitem").length === 2, "two sessions");
    expect(screen.getAllByRole("listitem")[0].textContent).toContain("This device");
    fireEvent.click(screen.getByRole("button", { name: "Sign out all other sessions" }));
    await until(() => screen.queryAllByRole("listitem").length === 1, "one session");
    expect((await createVitralAccountAdapter({ auth: other }).getAccount()).ok).toBe(false);
    cleanup();
  } finally {
    other.dispose();
  }
}, 30_000);

test("7. ChangePasswordForm: a wrong current password, then the change", async () => {
  renderWith(client!, <ChangePasswordForm client={account!} />);
  const fill = (current: string) => {
    type("Current password", current);
    type("New password", `${PASSWORD}-2`);
    type("Repeat the new password", `${PASSWORD}-2`);
    submit(formOf("change-password"));
  };
  fill("not-the-password-1");
  expect((await screen.findByRole("alert", undefined, { timeout: 10_000 })).textContent).toBe("That is not your current password.");
  fill(PASSWORD);
  await screen.findByText(/^Your password was changed\./, undefined, { timeout: 10_000 });
  expect(auth!.getState().status).toBe("signedIn");
  cleanup();
}, 30_000);

test("8. TotpSettings: off with a backup code; signing out this session calls back", async () => {
  renderWith(client!, <TotpSettings client={account!} />);
  fireEvent.click(await screen.findByRole("button", { name: "Turn off" }, { timeout: 10_000 }));
  fireEvent.click(screen.getByRole("button", { name: "Use a backup code" }));
  type("Backup code", backupCodes[3]);
  submit(formOf("totp"));
  await screen.findByText(/^Off\./, undefined, { timeout: 10_000 });
  cleanup();

  const out = spy();
  renderWith(client!, <SessionsList client={account!} onSignedOut={out} />);
  fireEvent.click(await screen.findByRole("button", { name: /^Sign out this device/ }, { timeout: 10_000 }));
  await until(() => out.calls.length === 1, "signed out");
  expect(auth!.getState()).toEqual({ status: "signedOut" });
  cleanup();
}, 30_000);
