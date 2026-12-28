// The same forms over Better Auth (structural fake), Vitral direct and Vitral proxy.
// Scenarios branch on `client.capabilities`, never on the harness name.
import { afterEach, describe, expect, test } from "bun:test";
import {
  EmailSignInForm,
  MagicLinkCallback,
  OAuthButtons,
  OAuthCallback,
  PasswordResetForm,
  PasswordResetRequestForm,
  SignInFlow,
  SignInForm,
  SignOutButton,
  SignUpFlow,
} from "../src/react";
import { captureConsole, cleanup, fireEvent, formOf, input, renderWith, screen, spy, submit, type, until, within } from "./dom";
import { HARNESSES, type Harness } from "./harness";

let harness: Harness | null = null;
afterEach(() => {
  cleanup();
  harness?.dispose();
  harness = null;
});

function make(h: (typeof HARNESSES)[number]): Harness {
  harness = h.make();
  return harness;
}

async function signInWithPassword(h: Harness, email: string, password: string, flow = true) {
  const signedIn = spy();
  renderWith(h.client, flow ? <SignInFlow onSignedIn={signedIn} /> : <SignInForm onSignedIn={signedIn} onMfaRequired={() => undefined} />);
  const form = formOf("sign-in");
  type("Email", email, form);
  type("Password", password, form);
  submit(form);
  return { signedIn, form };
}

for (const h of HARNESSES) {
  describe(`forms contract: ${h.name}`, () => {
    test("sign-in OK", async () => {
      const x = make(h);
      x.seedUser({ email: "ana@x.test", password: x.password });
      const { signedIn } = await signInWithPassword(x, "ana@x.test", x.password);
      await until(() => signedIn.calls.length === 1, "signedIn");
    });

    test("wrong password: localised alert with focus, password cleared, button enabled again", async () => {
      const x = make(h);
      x.seedUser({ email: "ana@x.test", password: x.password });
      const { form, signedIn } = await signInWithPassword(x, "ana@x.test", "not-the-password-1");
      const alert = await within(form).findByRole("alert");
      expect(alert.textContent).toBe("That email or password is not valid.");
      expect(document.activeElement).toBe(alert);
      expect(input("Password", form).value).toBe("");
      expect(input("Email", form).value).toBe("ana@x.test");
      expect((within(form).getByRole("button", { name: "Sign in" }) as HTMLButtonElement).disabled).toBe(false);
      expect(form.getAttribute("aria-busy")).toBe("false");
      expect(signedIn.calls.length).toBe(0);
    });

    test("MFA: wrong code, then a backup code, signs in (SignInFlow)", async () => {
      const x = make(h);
      x.seedUser({ email: "mfa@x.test", password: x.password, mfa: true });
      const { signedIn } = await signInWithPassword(x, "mfa@x.test", x.password);
      const heading = await screen.findByRole("heading", { name: "Authenticator code" });
      await until(() => document.activeElement === heading, "heading focus");
      const form = formOf("two-factor");
      type("Code", "000000", form);
      submit(form);
      const alert = await within(form).findByRole("alert");
      expect(alert.textContent).toBe("That code is not valid.");
      expect(input("Code", form).getAttribute("aria-invalid")).toBe("true");
      expect(input("Code", form).getAttribute("aria-describedby")).toContain(alert.id);
      fireEvent.click(within(form).getByRole("button", { name: "Use a backup code" }));
      expect(within(form).queryByRole("alert")).toBeNull();
      type("Backup code", x.backupCodes[0], form);
      submit(form);
      await until(() => signedIn.calls.length === 1, "signedIn after backup code");
    });

    test("MFA with the authenticator code", async () => {
      const x = make(h);
      x.seedUser({ email: "mfa@x.test", password: x.password, mfa: true });
      const { signedIn } = await signInWithPassword(x, "mfa@x.test", x.password);
      await screen.findByRole("heading", { name: "Authenticator code" });
      const form = formOf("two-factor");
      type("Code", x.totp, form);
      submit(form);
      await until(() => signedIn.calls.length === 1, "signedIn after totp");
    });

    test("429 shows the seconds", async () => {
      const x = make(h);
      x.injectRateLimit(42);
      const { form } = await signInWithPassword(x, "ana@x.test", x.password);
      expect((await within(form).findByRole("alert")).textContent).toBe("Too many attempts. Try again in 42 seconds.");
    });

    test("sign-up → verify (code or link) → signed in or neutral notice", async () => {
      const x = make(h);
      const caps = x.client.capabilities;
      const signedIn = spy();
      renderWith(x.client, <SignUpFlow onSignedIn={signedIn} />);
      const form = formOf("sign-up");
      if (caps.signUp.name === "hidden") expect(within(form).queryByLabelText("Name")).toBeNull();
      else type("Name", "Ana", form);
      expect(within(form).getByText(`At least ${caps.passwordPolicy.minLength} characters.`)).toBeTruthy();
      type("Email", "new@x.test", form);
      type("Password", x.password, form);
      submit(form);
      const heading = await screen.findByRole("heading", { name: "Check your email" });
      await until(() => document.activeElement === heading, "verify heading focus");
      const verify = formOf("verify-email");
      if (caps.emailVerification === "code") {
        expect(within(verify).getByRole("status").textContent).toContain("If this address can sign up");
        const mail = x.lastEmail("new@x.test", "verify");
        if (!mail || !("code" in mail)) throw new Error("no code");
        type("Code", mail.code, verify);
        submit(verify);
        await until(() => signedIn.calls.length === 1, "signedIn after verify");
      } else {
        expect(within(verify).getByText("Open the verification link to finish creating the account.")).toBeTruthy();
        expect(within(verify).queryByLabelText("Code")).toBeNull();
        if (caps.resendVerification) {
          fireEvent.click(within(verify).getByRole("button", { name: "Send the verification email again" }));
          await within(verify).findByText("Verification email sent.");
        }
        expect(x.lastEmail("new@x.test", "verify")).not.toBeNull();
        expect(signedIn.calls.length).toBe(0);
        const after = await x.client.signInWithPassword({ email: "new@x.test", password: x.password });
        expect(after).toEqual({ ok: true, value: { status: "signedIn" } });
      }
    });

    test("sign-up: a short password is a field error before any request", async () => {
      const x = make(h);
      renderWith(x.client, <SignUpFlow onSignedIn={() => undefined} />);
      const form = formOf("sign-up");
      if (x.client.capabilities.signUp.name !== "hidden") type("Name", "Ana", form);
      type("Email", "new@x.test", form);
      type("Password", "short", form);
      submit(form);
      const alert = await within(form).findByRole("alert");
      expect(alert.textContent).toBe("The password is too short.");
      const password = input("Password", form);
      expect(password.getAttribute("aria-invalid")).toBe("true");
      expect(password.getAttribute("aria-describedby")?.split(" ")).toContain(alert.id);
      expect(password.value).toBe("");
    });

    test("recovery: the same notice for a known and an unknown email, then the new password works", async () => {
      const x = make(h);
      const caps = x.client.capabilities;
      if (caps.recovery === false) return;
      x.seedUser({ email: "ana@x.test", password: x.password });
      const notices: string[] = [];
      for (const email of ["nobody@x.test", "ana@x.test"]) {
        cleanup();
        renderWith(x.client, <PasswordResetRequestForm />);
        const form = formOf("reset-request");
        type("Email", email, form);
        submit(form);
        notices.push((await screen.findByRole("status")).textContent ?? "");
      }
      expect(notices[0]).toBe(notices[1]);
      expect(notices[0]).toBe("If an account exists for that email, we sent the next step.");
      const mail = x.lastEmail("ana@x.test", "recovery");
      if (!mail) throw new Error("no recovery email");
      const newPassword = `${x.password}-new`;
      if (caps.recovery === "code") {
        if (!("code" in mail)) throw new Error("expected a code");
        const reset = formOf("reset");
        type("Code", mail.code, reset);
        type("New password", newPassword, reset);
        submit(reset);
        await screen.findByText("Your password was changed. Sign in with the new one.");
      } else {
        if (!("link" in mail)) throw new Error("expected a link");
        cleanup();
        const done = spy();
        renderWith(x.client, <PasswordResetForm token={mail.link.token} onDone={done} />);
        const reset = formOf("reset");
        expect(within(reset).queryByLabelText("Code")).toBeNull();
        type("New password", newPassword, reset);
        submit(reset);
        await until(() => done.calls.length === 1, "reset done");
      }
      expect((await x.client.signInWithPassword({ email: "ana@x.test", password: newPassword })).ok).toBe(true);
    });

    test("magic link: neutral notice for known and unknown; the app callback signs in", async () => {
      const x = make(h);
      const caps = x.client.capabilities;
      if (caps.magicLink === false) return;
      x.seedUser({ email: "ana@x.test", password: x.password });
      const notices: string[] = [];
      for (const email of ["nobody@x.test", "ana@x.test"]) {
        cleanup();
        renderWith(x.client, <EmailSignInForm kind="magic" onSignedIn={() => undefined} onMfaRequired={() => undefined} />);
        const form = formOf("email-sign-in");
        type("Email", email, form);
        submit(form);
        notices.push((await within(form).findByRole("status")).textContent ?? "");
      }
      expect(notices).toEqual([
        "If an account exists for that email, a sign-in link is on its way.",
        "If an account exists for that email, a sign-in link is on its way.",
      ]);
      if (caps.magicLink !== "app") return;
      const mail = x.lastEmail("ana@x.test", "magic");
      if (!mail || !("link" in mail)) throw new Error("no link");
      cleanup();
      const signedIn = spy();
      renderWith(x.client, <MagicLinkCallback params={mail.link} onSignedIn={signedIn} onMfaRequired={() => undefined} />, { strict: true });
      await until(() => signedIn.calls.length === 1, "magic signedIn");
    });

    test("email OTP: code step in place, then signed in", async () => {
      const x = make(h);
      const caps = x.client.capabilities;
      if (!caps.emailOtp) return;
      x.seedUser({ email: "ana@x.test", password: x.password });
      const signedIn = spy();
      renderWith(x.client, <EmailSignInForm kind="otp" onSignedIn={signedIn} onMfaRequired={() => undefined} />);
      let form = formOf("email-sign-in");
      type("Email", "ana@x.test", form);
      submit(form);
      const code = (await screen.findByLabelText("Code")) as HTMLInputElement;
      expect(code.getAttribute("autocomplete")).toBe("one-time-code");
      expect(code.getAttribute("inputmode")).toBe("numeric");
      expect(code.getAttribute("pattern")).toBe(`\\d{${caps.emailCodeLength}}`);
      form = formOf("email-sign-in");
      expect(within(form).getByRole("status").textContent).toContain(`${caps.emailCodeLength}`);
      const mail = x.lastEmail("ana@x.test", "otp");
      if (!mail || !("code" in mail)) throw new Error("no otp");
      type("Code", mail.code, form);
      submit(form);
      await until(() => signedIn.calls.length === 1, "otp signedIn");
    });

    test("OAuth: buttons follow capabilities, onRedirect gets the URL; the app callback runs once", async () => {
      const x = make(h);
      const caps = x.client.capabilities;
      const redirect = spy<[string]>();
      renderWith(x.client, <OAuthButtons onRedirect={redirect} />);
      const names = caps.oauth.map((p) => ({ google: "Continue with Google", github: "Continue with GitHub", claude: "Continue with Claude" })[p]);
      expect(screen.queryAllByRole("button").map((b) => b.textContent)).toEqual(names);
      cleanup();
      renderWith(x.client, <OAuthButtons providers={["github"]} onRedirect={redirect} />);
      if (!caps.oauth.includes("github")) {
        expect(screen.queryAllByRole("button")).toEqual([]);
        return;
      }
      fireEvent.click(screen.getByRole("button", { name: "Continue with GitHub" }));
      await until(() => redirect.calls.length === 1, "redirect");
      const url = new URL(redirect.calls[0][0]);
      expect(url.protocol).toBe("https:");
      if (caps.oauthCallback !== "app") return;

      cleanup();
      const signedIn = spy();
      const state = url.searchParams.get("state") ?? "";
      renderWith(
        x.client,
        <OAuthCallback provider="github" params={{ code: "octo", state }} onSignedIn={signedIn} onMfaRequired={() => undefined} />,
        { strict: true },
      );
      await until(() => signedIn.calls.length === 1, "oauth signedIn");
      expect(x.oauthCallbackCalls()).toBe(1);

      cleanup();
      renderWith(x.client, <OAuthCallback provider="github" params={{ code: "octo", state }} onSignedIn={signedIn} onMfaRequired={() => undefined} />);
      expect((await screen.findByRole("alert")).textContent).toBe("Sign-in with the provider did not finish. Try again.");
      expect(x.oauthCallbackCalls()).toBe(1);
    });

    test("sign-out always calls back", async () => {
      const x = make(h);
      x.seedUser({ email: "ana@x.test", password: x.password });
      expect((await x.client.signInWithPassword({ email: "ana@x.test", password: x.password })).ok).toBe(true);
      const out = spy();
      renderWith(x.client, <SignOutButton onSignedOut={out} />);
      fireEvent.click(screen.getByRole("button", { name: "Sign out" }));
      await until(() => out.calls.length === 1, "signed out");
      x.injectNetwork();
      cleanup();
      const out2 = spy();
      const errors = spy();
      renderWith(x.client, <SignOutButton onSignedOut={out2} onError={errors} />);
      fireEvent.click(screen.getByRole("button", { name: "Sign out" }));
      await until(() => out2.calls.length === 1, "signed out after a failure");
    });

    test("a double submit sends one request", async () => {
      const x = make(h);
      x.seedUser({ email: "ana@x.test", password: x.password });
      const signedIn = spy();
      renderWith(x.client, <SignInForm onSignedIn={signedIn} onMfaRequired={() => undefined} />);
      const form = formOf("sign-in");
      type("Email", "ana@x.test", form);
      type("Password", x.password, form);
      submit(form);
      submit(form);
      expect(form.getAttribute("aria-busy")).toBe("true");
      expect((within(form).getByRole("button", { name: "Sign in" }) as HTMLButtonElement).disabled).toBe(true);
      await until(() => signedIn.calls.length === 1, "signedIn");
      expect(x.signInCalls()).toBe(1);
    });

    test("es-MX renders Spanish, errors included", async () => {
      const x = make(h);
      const signedIn = spy();
      renderWith(x.client, <SignInFlow onSignedIn={signedIn} />, { locale: "es-MX" });
      expect(screen.getByRole("heading", { name: "Iniciar sesión" })).toBeTruthy();
      const form = formOf("sign-in");
      type("Correo", "ana@x.test", form);
      type("Contraseña", "otra-cosa-123", form);
      submit(form);
      expect((await within(form).findByRole("alert")).textContent).toBe("Ese correo o esa contraseña no es válido.");
    });

    test("console never sees a secret", async () => {
      const x = make(h);
      x.seedUser({ email: "mfa@x.test", password: x.password, mfa: true });
      const text = await captureConsole(async () => {
        const { signedIn } = await signInWithPassword(x, "mfa@x.test", x.password);
        await screen.findByRole("heading", { name: "Authenticator code" });
        const form = formOf("two-factor");
        type("Code", "999999", form);
        submit(form);
        await within(form).findByRole("alert");
        fireEvent.click(within(form).getByRole("button", { name: "Use a backup code" }));
        type("Backup code", x.backupCodes[1], form);
        submit(form);
        await until(() => signedIn.calls.length === 1, "signedIn");
      });
      for (const secret of [x.password, x.backupCodes[1], "999999", "mfa_tok", "bs_"]) expect(text).not.toContain(secret);
    });
  });
}
