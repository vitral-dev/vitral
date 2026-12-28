// Against the real engine: sign-up + email code with the forms, TOTP enrolled by a helper,
// sign-out, password sign-in → backup code, email OTP → backup code. Starts the server like
// The auth client (`client/auth/test/server.ts`). The 2FA logins use backup codes so nothing depends on
// the TOTP time window.
import { afterAll, beforeAll, expect, test } from "bun:test";
import { psql, startServer, type TestServer } from "../../../client/auth/test/server";
import { createVitralAdapter } from "../src/adapters/vitral";
import type { AuthClient } from "../src/core/client";
import { SignInFlow, SignOutButton, SignUpFlow } from "../src/react";
import { createVitralAuth, type VitralAuthClient } from "../src/vitral/auth-client";
import { nativeFetch } from "./happy-dom";
import { cleanup, fireEvent, formOf, renderWith, screen, spy, submit, type, until, within } from "./dom";
import { totpNow } from "../../../client/auth/test/totp";

const PASSWORD = "test-secure-password-c3";

let server: TestServer | null = null;
let auth: VitralAuthClient | null = null;
let client: AuthClient | null = null;
const email = `c3-${crypto.randomUUID()}@x.test`;
let backupCodes: string[] = [];

beforeAll(async () => {
  server = await startServer({ dbPrefix: "vitral_c3_", env: { SCENES_DIR: "ui/auth-ui/test/scenes" } });
  auth = createVitralAuth({ url: server.httpUrl, fetch: nativeFetch, storage: "memory", locks: null, sync: false, autoRefresh: false });
  client = createVitralAdapter({ auth, methods: ["password", "otp", "totp"] });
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

test("2. TOTP enrolled through the auth-client request seam; backup codes come back", async () => {
  const enroll = await auth!.request<{ secret: string; otpauthUri: string }>("POST", "/auth/totp/enroll", {}, { bearer: true });
  expect(enroll.otpauthUri.startsWith("otpauth://totp/")).toBe(true);
  const done = await auth!.request<{ backupCodes: string[] }>(
    "POST",
    "/auth/totp/enroll/complete",
    { code: await totpNow(enroll.secret) },
    { bearer: true },
  );
  backupCodes = done.backupCodes;
  expect(backupCodes.length).toBe(10);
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
