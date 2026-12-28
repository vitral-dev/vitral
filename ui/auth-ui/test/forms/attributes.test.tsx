// Labels, autocomplete, inputMode, pattern and minLength of every form.
import { afterEach, describe, expect, test } from "bun:test";
import {
  EmailSignInForm,
  OAuthButtons,
  PasswordResetForm,
  PasswordResetRequestForm,
  SignInFlow,
  SignInForm,
  SignUpForm,
  TwoFactorForm,
  VerifyEmailForm,
} from "../../src/react";
import { cleanup, fireEvent, formOf, input, renderWith, screen, within } from "../dom";
import { challenge, opaqueHandle, pendingCode, pendingLink, stubClient } from "../stub-client";

afterEach(() => cleanup());

const noop = () => undefined;

function attrs(el: HTMLInputElement) {
  return {
    type: el.getAttribute("type"),
    autocomplete: el.getAttribute("autocomplete"),
    inputmode: el.getAttribute("inputmode"),
    pattern: el.getAttribute("pattern"),
    minlength: el.getAttribute("minlength"),
    required: el.hasAttribute("required"),
  };
}

test("sign-in: email and current-password", () => {
  const { client } = stubClient();
  renderWith(client, <SignInForm onSignedIn={noop} onMfaRequired={noop} defaultEmail="ana@x.test" />);
  const email = input("Email");
  expect(attrs(email)).toMatchObject({ type: "email", autocomplete: "email", required: true });
  expect(email.value).toBe("ana@x.test");
  expect(attrs(input("Password"))).toMatchObject({ type: "password", autocomplete: "current-password", minlength: null });
  expect(screen.getByRole("heading", { name: "Sign in" })).toBeTruthy();
  expect(formOf("sign-in").getAttribute("aria-labelledby")).toBe(screen.getByRole("heading").id);
});

test("sign-up: new-password with minLength and a hint; the name field follows capabilities", () => {
  for (const [mode, expected] of [
    ["required", true],
    ["optional", false],
  ] as const) {
    const { client } = stubClient({ caps: { signUp: { name: mode } } });
    renderWith(client, <SignUpForm onVerificationRequired={noop} onSignedIn={noop} onMfaRequired={noop} />);
    expect(attrs(input("Name"))).toMatchObject({ type: "text", autocomplete: "name", required: expected });
    const password = input("Password");
    expect(attrs(password)).toMatchObject({ type: "password", autocomplete: "new-password", minlength: "10" });
    const hint = screen.getByText("At least 10 characters.");
    expect(password.getAttribute("aria-describedby")).toBe(hint.id);
    cleanup();
  }
  const { client } = stubClient({ caps: { signUp: { name: "hidden" } } });
  renderWith(client, <SignUpForm onVerificationRequired={noop} onSignedIn={noop} onMfaRequired={noop} />);
  expect(screen.queryByLabelText("Name")).toBeNull();
});

test("verify email: an 8-digit one-time code; link mode has no input", () => {
  const { client } = stubClient();
  renderWith(client, <VerifyEmailForm pending={pendingCode(opaqueHandle())} email="ana@x.test" onSignedIn={noop} onMfaRequired={noop} />);
  expect(attrs(input("Code"))).toMatchObject({ type: "text", autocomplete: "one-time-code", inputmode: "numeric", pattern: "\\d{8}" });
  expect(screen.getByRole("status").textContent).toBe("If this address can sign up, we sent an 8-digit code to ana@x.test.");
  cleanup();
  renderWith(client, <VerifyEmailForm pending={pendingLink()} email="ana@x.test" onSignedIn={noop} onMfaRequired={noop} />);
  expect(screen.queryByLabelText("Code")).toBeNull();
  expect(screen.getByRole("button", { name: "Send the verification email again" })).toBeTruthy();
});

test("reset: code + new password, or token + new password", () => {
  const { client } = stubClient();
  renderWith(client, <PasswordResetForm pending={pendingCode(opaqueHandle())} onDone={noop} />);
  expect(attrs(input("Code"))).toMatchObject({ autocomplete: "one-time-code", pattern: "\\d{8}" });
  expect(attrs(input("New password"))).toMatchObject({ type: "password", autocomplete: "new-password", minlength: "10" });
  cleanup();
  renderWith(client, <PasswordResetForm token="t" onDone={noop} />);
  expect(screen.queryByLabelText("Code")).toBeNull();
  expect(attrs(input("New password"))).toMatchObject({ autocomplete: "new-password" });
});

test("two-factor: a 6-digit TOTP input, then a text backup-code input", () => {
  const { client } = stubClient();
  renderWith(client, <TwoFactorForm challenge={challenge()} onSignedIn={noop} />);
  expect(attrs(input("Code"))).toMatchObject({ type: "text", autocomplete: "one-time-code", inputmode: "numeric", pattern: "\\d{6}" });
  fireEvent.click(screen.getByRole("button", { name: "Use a backup code" }));
  expect(attrs(input("Backup code"))).toMatchObject({ type: "text", autocomplete: "one-time-code", inputmode: "text", pattern: null });
  fireEvent.click(screen.getByRole("button", { name: "Use the authenticator app" }));
  expect(screen.getByLabelText("Code")).toBeTruthy();
});

test("two-factor: one method only, no toggle; defaultMethod picks the backup code", () => {
  const { client } = stubClient();
  renderWith(client, <TwoFactorForm challenge={{ methods: ["totp"], handle: null }} onSignedIn={noop} />);
  expect(screen.queryByRole("button", { name: "Use a backup code" })).toBeNull();
  cleanup();
  renderWith(client, <TwoFactorForm challenge={challenge()} defaultMethod="backup_code" onSignedIn={noop} />);
  expect(screen.getByLabelText("Backup code")).toBeTruthy();
});

test("forms the backend cannot do render nothing", () => {
  const { client } = stubClient({ caps: { password: false, recovery: false, magicLink: false, emailOtp: false, oauth: [] } });
  const { container } = renderWith(
    client,
    <>
      <SignInForm onSignedIn={noop} onMfaRequired={noop} />
      <SignUpForm onVerificationRequired={noop} onSignedIn={noop} onMfaRequired={noop} />
      <PasswordResetRequestForm />
      <EmailSignInForm kind="magic" onSignedIn={noop} onMfaRequired={noop} />
      <EmailSignInForm kind="otp" onSignedIn={noop} onMfaRequired={noop} />
      <OAuthButtons />
    </>,
  );
  expect(container.innerHTML).toBe("");
});

test("OAuth buttons: providers prop narrows capabilities", () => {
  const { client } = stubClient({ caps: { oauth: ["github"] } });
  renderWith(client, <OAuthButtons providers={["google"]} />);
  expect(screen.queryAllByRole("button")).toEqual([]);
  cleanup();
  renderWith(client, <OAuthButtons />);
  expect(within(formOf("oauth")).getAllByRole("button").map((b) => b.textContent)).toEqual(["Continue with GitHub"]);
});

describe("the Claude button", () => {
  const { client } = stubClient({ caps: { oauth: ["google", "claude"] } });
  const claude = () => screen.getByRole("button", { name: "Continue with Claude" });

  test("is Anthropic's markup: the class, the hidden logo and an approved phrase, also in Spanish", () => {
    for (const locale of ["en", "es"]) {
      renderWith(client, <OAuthButtons />, { locale });
      const button = claude();
      expect(button.tagName).toBe("BUTTON");
      expect(button.getAttribute("type")).toBe("button");
      expect(button.className).toBe("claude-button");
      const logo = button.querySelector("svg")!;
      expect(logo.getAttribute("aria-hidden")).toBe("true");
      expect(logo.getAttribute("viewBox")).toBe("0 0 24 24");
      expect(logo.querySelector("path")!.getAttribute("fill")).toBe("#D97757");
      cleanup();
    }
  });

  test("is light unless the provider or the prop says dark", () => {
    renderWith(client, <OAuthButtons />, { claudeButtonTheme: "dark" });
    expect(claude().className).toBe("claude-button claude-button-dark");
    cleanup();
    renderWith(client, <OAuthButtons claudeButtonTheme="light" />, { claudeButtonTheme: "dark" });
    expect(claude().className).toBe("claude-button");
    cleanup();
    renderWith(client, <SignInFlow onSignedIn={noop} />, { claudeButtonTheme: "dark" });
    expect(claude().className).toBe("claude-button claude-button-dark");
  });

  test("the app's Button slot, classNames and part selectors do not reach it", () => {
    renderWith(client, <OAuthButtons />, {
      components: { Button: ({ variant: _variant, ...rest }) => <button data-app-button {...rest} /> },
      classNames: { button: "app", "oauth.button": "app-oauth" },
    });
    const google = screen.getByRole("button", { name: "Continue with Google" });
    expect(google.hasAttribute("data-app-button")).toBe(true);
    expect(google.className).toBe("app app-oauth");
    expect(claude().hasAttribute("data-app-button")).toBe(false);
    expect(claude().className).toBe("claude-button");
    expect(claude().getAttribute("data-vitral-auth-part")).toBe("oauth.claude");
  });
});
