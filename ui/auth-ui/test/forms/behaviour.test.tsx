// aria-busy, aria-invalid, aria-describedby, slots, classNames, parts, renderError, the
// submit-once guard of the callbacks, and local checks that skip the request.
import { afterEach, expect, test } from "bun:test";
import { StrictMode } from "react";
import type { AuthError } from "../../src/core/errors";
import {
  AuthUIProvider,
  MagicLinkCallback,
  OAuthButtons,
  OAuthCallback,
  PasswordResetRequestForm,
  SignInForm,
  SignOutButton,
  SignUpFlow,
  TwoFactorForm,
  type ButtonSlotProps,
  type InputSlotProps,
} from "../../src/react";
import { act, cleanup, fireEvent, formOf, input, render, renderWith, screen, spy, submit, type, until, within } from "../dom";
import { challenge, fail, ok, opaqueHandle, pendingCode, stubClient } from "../stub-client";

afterEach(() => cleanup());

const noop = () => undefined;

test("pending: aria-busy and a disabled submit while the call is in flight", async () => {
  const stub = stubClient();
  stub.hold();
  renderWith(stub.client, <SignInForm onSignedIn={noop} onMfaRequired={noop} />);
  const form = formOf("sign-in");
  type("Email", "ana@x.test", form);
  type("Password", "secreto-largo-1", form);
  submit(form);
  expect(form.getAttribute("aria-busy")).toBe("true");
  const button = within(form).getByRole("button", { name: "Sign in" }) as HTMLButtonElement;
  expect(button.disabled).toBe(true);
  submit(form);
  await act(async () => stub.release());
  await until(() => form.getAttribute("aria-busy") === "false", "settled");
  expect(button.disabled).toBe(false);
  expect(stub.calls.filter((c) => c.method === "signInWithPassword").length).toBe(1);
  // The password is cleared after success too.
  expect(input("Password", form).value).toBe("");
});

test("field errors: aria-invalid and aria-describedby point at the alert; a general error marks no field", async () => {
  const stub = stubClient({ impl: { signInWithPassword: async () => fail("invalid_email") } });
  renderWith(stub.client, <SignInForm onSignedIn={noop} onMfaRequired={noop} />);
  const form = formOf("sign-in");
  type("Email", "ana@x.test", form);
  type("Password", "secreto-largo-1", form);
  submit(form);
  const alert = await within(form).findByRole("alert");
  expect(alert.getAttribute("aria-live")).toBe("assertive");
  expect(input("Email", form).getAttribute("aria-invalid")).toBe("true");
  expect(input("Email", form).getAttribute("aria-describedby")).toBe(alert.id);
  expect(input("Password", form).hasAttribute("aria-invalid")).toBe(false);
  cleanup();

  const generic = stubClient({ impl: { signInWithPassword: async () => fail("invalid_credentials") } });
  renderWith(generic.client, <SignInForm onSignedIn={noop} onMfaRequired={noop} />);
  const f2 = formOf("sign-in");
  type("Email", "ana@x.test", f2);
  type("Password", "secreto-largo-1", f2);
  submit(f2);
  await within(f2).findByRole("alert");
  expect(input("Email", f2).hasAttribute("aria-invalid")).toBe(false);
  expect(input("Password", f2).hasAttribute("aria-invalid")).toBe(false);
});

test("local checks: a bad email, a short code or a short new password fail without a request", async () => {
  const stub = stubClient();
  renderWith(stub.client, <SignInForm onSignedIn={noop} onMfaRequired={noop} />);
  const form = formOf("sign-in");
  type("Email", "not-an-email", form);
  type("Password", "x", form);
  submit(form);
  expect((await within(form).findByRole("alert")).textContent).toBe("Enter a valid email address.");
  cleanup();
  renderWith(stub.client, <TwoFactorForm challenge={challenge()} onSignedIn={noop} />);
  const mfa = formOf("two-factor");
  type("Code", "12", mfa);
  submit(mfa);
  expect((await within(mfa).findByRole("alert")).textContent).toBe("That code is not valid.");
  expect(stub.calls).toEqual([]);
});

test("slots: a custom Button gets type=submit and disabled; a custom Input gets the ARIA", async () => {
  const seenButtons: ButtonSlotProps[] = [];
  const seenInputs: InputSlotProps[] = [];
  const Button = (p: ButtonSlotProps) => {
    seenButtons.push(p);
    const { variant, ...rest } = p;
    return <button data-variant={variant} data-custom="yes" {...rest} />;
  };
  const Input = (p: InputSlotProps) => {
    seenInputs.push(p);
    return <input data-custom="yes" {...p} />;
  };
  const stub = stubClient({ impl: { signInWithPassword: async () => fail("invalid_email") } });
  stub.hold();
  renderWith(stub.client, <SignInForm onSignedIn={noop} onMfaRequired={noop} />, { components: { Button, Input } });
  const form = formOf("sign-in");
  const button = within(form).getByRole("button", { name: "Sign in" });
  expect(button.getAttribute("data-custom")).toBe("yes");
  expect(button.getAttribute("type")).toBe("submit");
  expect(button.getAttribute("data-variant")).toBe("primary");
  type("Email", "ana@x.test", form);
  type("Password", "secreto-largo-1", form);
  submit(form);
  expect((within(form).getByRole("button", { name: "Sign in" }) as HTMLButtonElement).disabled).toBe(true);
  expect(seenButtons.some((b) => b.type === "submit" && b.disabled === true)).toBe(true);
  await act(async () => stub.release());
  await within(form).findByRole("alert");
  expect(seenInputs.at(-2)?.["aria-invalid"]).toBe(true);
  expect(input("Email", form).getAttribute("data-custom")).toBe("yes");
});

test("classNames: a bare element applies everywhere, a full part to one form; every element has its part", () => {
  const stub = stubClient();
  renderWith(
    stub.client,
    <>
      <SignInForm onSignedIn={noop} onMfaRequired={noop} className="mine" />
      <PasswordResetRequestForm />
    </>,
    { classNames: { input: "input-all", "sign-in.input": "input-sign-in", "sign-in.submit": "btn", form: "card" } },
  );
  const signIn = formOf("sign-in");
  expect(signIn.className).toBe("card mine");
  expect(input("Password", signIn).className).toBe("input-all input-sign-in");
  expect(input("Password", signIn).getAttribute("data-vitral-auth-part")).toBe("sign-in.input");
  expect(within(signIn).getByRole("button").className).toBe("btn");
  expect(within(signIn).getByRole("button").getAttribute("data-vitral-auth-part")).toBe("sign-in.submit");
  expect(within(signIn).getByRole("heading").getAttribute("data-vitral-auth-part")).toBe("sign-in.title");
  const reset = formOf("reset-request");
  expect(input("Email", reset).className).toBe("input-all");
  for (const el of Array.from(document.querySelectorAll("input,button,form,h2"))) {
    expect(el.getAttribute("data-vitral-auth-part")).toMatch(/^[a-z-]+\.[a-z]+$/);
  }
});

test("renderError replaces the default text; detail only reaches onError", async () => {
  const errors = spy<[AuthError]>();
  const stub = stubClient({ impl: { signInWithPassword: async () => fail("unknown", { detail: "createUser threw: quota" }) } });
  renderWith(stub.client, <SignInForm onSignedIn={noop} onMfaRequired={noop} onError={errors} />);
  const form = formOf("sign-in");
  type("Email", "ana@x.test", form);
  type("Password", "secreto-largo-1", form);
  submit(form);
  const alert = await within(form).findByRole("alert");
  expect(alert.textContent).toBe("Something went wrong. Try again.");
  expect(errors.calls[0][0]).toEqual({ code: "unknown", detail: "createUser threw: quota" });
  cleanup();
  renderWith(stub.client, <SignInForm onSignedIn={noop} onMfaRequired={noop} />, {
    renderError: (err, t) => `${t(`errors.${err.code}`)} (${err.detail})`,
  });
  const f2 = formOf("sign-in");
  type("Email", "ana@x.test", f2);
  type("Password", "secreto-largo-1", f2);
  submit(f2);
  expect((await within(f2).findByRole("alert")).textContent).toBe("Something went wrong. Try again. (createUser threw: quota)");
});

test("a form's own client prop wins over the provider; a form without either throws", () => {
  const a = stubClient();
  const b = stubClient({ caps: { oauth: ["google"] } });
  render(
    <AuthUIProvider client={a.client}>
      <OAuthButtons client={b.client} />
    </AuthUIProvider>,
  );
  expect(screen.getAllByRole("button").map((x) => x.textContent)).toEqual(["Continue with Google"]);
  cleanup();
  const original = console.error;
  console.error = () => undefined;
  try {
    expect(() => render(<OAuthButtons />)).toThrow(/AuthUIProvider/);
  } finally {
    console.error = original;
  }
});

test("magic-link and OAuth callbacks submit once under StrictMode", async () => {
  const stub = stubClient();
  const signedIn = spy();
  render(
    <StrictMode>
      <AuthUIProvider client={stub.client}>
        <MagicLinkCallback params={{ id: "i", code: "12345678" }} onSignedIn={signedIn} onMfaRequired={noop} />
        <OAuthCallback provider="github" params={{ code: "c", state: "s" }} onSignedIn={signedIn} onMfaRequired={noop} />
      </AuthUIProvider>
    </StrictMode>,
  );
  await until(() => signedIn.calls.length === 2, "both signed in");
  expect(stub.calls.map((c) => c.method).sort()).toEqual(["completeEmailSignIn", "completeOAuth"]);
  expect(stub.calls.find((c) => c.method === "completeEmailSignIn")!.input).toEqual({ link: { id: "i", code: "12345678" } });
});

test("a callback that needs a second factor hands the challenge over", async () => {
  const c = challenge();
  const stub = stubClient({ impl: { completeOAuth: async () => ok({ status: "mfaRequired" as const, challenge: c }) } });
  const mfa = spy<[unknown]>();
  renderWith(stub.client, <OAuthCallback provider="google" params={{ code: "c", state: "s" }} onSignedIn={noop} onMfaRequired={mfa} />);
  await until(() => mfa.calls.length === 1, "mfa");
  expect(mfa.calls[0][0]).toBe(c);
});

test("the Claude button starts its provider once and is disabled meanwhile, like the others", async () => {
  const stub = stubClient();
  const redirect = spy<[string]>();
  renderWith(stub.client, <OAuthButtons onRedirect={redirect} />);
  const buttons = () => screen.getAllByRole("button") as HTMLButtonElement[];
  const claude = screen.getByRole("button", { name: "Continue with Claude" });
  stub.hold();
  fireEvent.click(claude);
  fireEvent.click(claude);
  await until(() => buttons().every((b) => b.disabled), "disabled");
  stub.release();
  await until(() => redirect.calls.length === 1, "redirect");
  expect(stub.calls).toEqual([{ method: "startOAuth", input: { provider: "claude" } }]);
});

test("OAuth button: the default redirect is location.assign", async () => {
  const stub = stubClient();
  const assigned: string[] = [];
  const original = window.location.assign;
  Object.defineProperty(window.location, "assign", { configurable: true, value: (u: string) => assigned.push(u) });
  try {
    renderWith(stub.client, <OAuthButtons providers={["google"]} />);
    fireEvent.click(screen.getByRole("button", { name: "Continue with Google" }));
    await until(() => assigned.length === 1, "assign");
    expect(assigned).toEqual(["https://provider.example/auth"]);
  } finally {
    Object.defineProperty(window.location, "assign", { configurable: true, value: original });
  }
});

test("sign-out: onSignedOut runs even when the adapter fails, and onError gets the error", async () => {
  const stub = stubClient({ impl: { signOut: async () => fail("network") } });
  const out = spy();
  const errors = spy<[AuthError]>();
  renderWith(stub.client, <SignOutButton onSignedOut={out} onError={errors} />);
  fireEvent.click(screen.getByRole("button", { name: "Sign out" }));
  await until(() => out.calls.length === 1, "signed out");
  expect(errors.calls.map((c) => c[0].code)).toEqual(["network"]);
});

test("sign-up flow: restart from the verify step goes back to the form with focus on its heading", async () => {
  const stub = stubClient();
  renderWith(stub.client, <SignUpFlow onSignedIn={noop} />);
  const form = formOf("sign-up");
  type("Email", "ana@x.test", form);
  type("Password", "secreto-largo-1", form);
  submit(form);
  await screen.findByRole("heading", { name: "Check your email" });
  fireEvent.click(screen.getByRole("button", { name: "Use another email" }));
  const heading = await screen.findByRole("heading", { name: "Create an account" });
  await until(() => document.activeElement === heading, "heading focus");
  // The pending value passed to verify is the adapter's, untouched.
  expect(stub.calls[0]).toEqual({ method: "signUpWithPassword", input: { email: "ana@x.test", password: "secreto-largo-1" } });
});

test("reset request in code mode moves in place to the reset step with the neutral notice", async () => {
  const pending = pendingCode(opaqueHandle());
  const stub = stubClient({ impl: { requestPasswordReset: async () => ok(pending) } });
  const sent = spy<[unknown]>();
  renderWith(stub.client, <PasswordResetRequestForm onSent={sent} />);
  const form = formOf("reset-request");
  type("Email", "ana@x.test", form);
  submit(form);
  const heading = await screen.findByRole("heading", { name: "Choose a new password" });
  await until(() => document.activeElement === heading, "heading focus");
  expect(screen.getByRole("status").textContent).toBe("If an account exists for that email, we sent the next step.");
  expect(sent.calls[0][0]).toEqual({ pending, email: "ana@x.test" });
  const reset = formOf("reset");
  type("Code", "12345678", reset);
  type("New password", "short", reset);
  submit(reset);
  const alert = await within(reset).findByRole("alert");
  expect(alert.textContent).toBe("The password is too short.");
  expect(input("New password", reset).getAttribute("aria-invalid")).toBe("true");
  type("New password", "long-enough-pw-1", reset);
  submit(reset);
  await screen.findByText("Your password was changed. Sign in with the new one.");
  expect(stub.calls.at(-1)).toEqual({ method: "resetPassword", input: { pending, code: "12345678", newPassword: "long-enough-pw-1" } });
});

test("an adapter that rejects (an app override) shows unknown and re-enables the form", async () => {
  const stub = stubClient({
    impl: {
      signInWithPassword: async () => {
        throw new Error("override blew up");
      },
    },
  });
  renderWith(stub.client, <SignInForm onSignedIn={noop} onMfaRequired={noop} />);
  const form = formOf("sign-in");
  type("Email", "ana@x.test", form);
  type("Password", "secreto-largo-1", form);
  submit(form);
  expect((await within(form).findByRole("alert")).textContent).toBe("Something went wrong. Try again.");
  expect(form.getAttribute("aria-busy")).toBe("false");
});
