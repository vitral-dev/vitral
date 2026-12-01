import { useId, useState, type FormEvent } from "react";
import type { SessionClient, SignInError } from "../../client/session";
import { Logo } from "./Logo";
import { ThemeToggle } from "./ThemeToggle";

const MIN_TOKEN_LENGTH = 16;

const ERROR_TEXT: Record<SignInError, string> = {
  invalid_token: "The engine did not accept this admin token.",
  wrong_credential: "That looks like an API key or a data-browser key. Paste VITRAL_ADMIN_TOKEN instead.",
  admin_disabled: "The engine has no admin token configured. Set VITRAL_ADMIN_TOKEN on the engine and restart it.",
  engine_unreachable: "The console cannot reach the engine. Check VITRAL_URL on the console server.",
  engine_error: "The engine returned an unexpected response. Check the engine logs.",
  rate_limited: "Too many failed attempts. Wait a few minutes and try again.",
  network: "The console server did not respond. Check your connection.",
  unknown: "Sign-in failed. Try again.",
};

export interface LoginPageProps {
  session: SessionClient;
  onSignedIn: () => void;
}

export function LoginPage({ session, onSignedIn }: LoginPageProps) {
  const inputId = useId();
  const hintId = useId();
  const [token, setToken] = useState("");
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (pending) return;
    const value = token.trim();
    if (value.length < MIN_TOKEN_LENGTH) {
      setError(`The admin token is at least ${MIN_TOKEN_LENGTH} characters.`);
      return;
    }
    setPending(true);
    setError(null);
    const result = await session.signIn(value);
    // Drop the token from component state whatever the outcome.
    setToken("");
    setPending(false);
    if (result.ok) onSignedIn();
    else setError(ERROR_TEXT[result.error]);
  }

  return (
    <div className="vc-login">
      <div className="vc-login-theme">
        <ThemeToggle />
      </div>
      <main className="vc-login-card">
        <Logo className="vc-login-logo" />
        <h1 className="vc-login-title">Sign in to the console</h1>
        <form onSubmit={(event) => void submit(event)} noValidate>
          <label className="vc-label" htmlFor={inputId}>
            Admin token
          </label>
          <input
            id={inputId}
            className="vc-input"
            type="password"
            name="vitral-admin-token"
            autoComplete="off"
            autoCapitalize="off"
            spellCheck={false}
            aria-describedby={hintId}
            aria-invalid={error !== null}
            value={token}
            onChange={(event) => setToken(event.target.value)}
            disabled={pending}
            autoFocus
          />
          <p id={hintId} className="vc-hint">
            The engine&apos;s <code>VITRAL_ADMIN_TOKEN</code>. It is checked and kept by the console server; this
            browser only gets an HttpOnly session cookie.
          </p>
          {error !== null && (
            <p className="vc-error" role="alert">
              {error}
            </p>
          )}
          <button type="submit" className="vc-button vc-button-primary vc-login-submit" disabled={pending}>
            {pending ? "Signing in…" : "Sign in"}
          </button>
        </form>
      </main>
    </div>
  );
}
