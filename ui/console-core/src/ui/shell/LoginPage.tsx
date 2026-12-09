import { useId, useState, type FormEvent } from "react";
import type { SessionClient } from "../../client/session";
import { format, rich, useConsoleMessages } from "../../i18n/context";
import { Logo } from "./Logo";
import { ThemeToggle } from "./ThemeToggle";

const MIN_TOKEN_LENGTH = 16;

export interface LoginPageProps {
  session: SessionClient;
  onSignedIn: () => void;
}

export function LoginPage({ session, onSignedIn }: LoginPageProps) {
  const t = useConsoleMessages().shell.login;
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
      setError(format(t.tooShort, { min: MIN_TOKEN_LENGTH }));
      return;
    }
    setPending(true);
    setError(null);
    const result = await session.signIn(value);
    // Drop the token from component state whatever the outcome.
    setToken("");
    setPending(false);
    if (result.ok) onSignedIn();
    else setError(t.errors[result.error] ?? t.errors.unknown);
  }

  return (
    <div className="vc-login">
      <div className="vc-login-theme">
        <ThemeToggle />
      </div>
      <main className="vc-login-card">
        <Logo className="vc-login-logo" />
        <h1 className="vc-login-title">{t.title}</h1>
        <form onSubmit={(event) => void submit(event)} noValidate>
          <label className="vc-label" htmlFor={inputId}>
            {t.tokenLabel}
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
            {rich(t.hint)}
          </p>
          {error !== null && (
            <p className="vc-error" role="alert">
              {error}
            </p>
          )}
          <button type="submit" className="vc-button vc-button-primary vc-login-submit" disabled={pending}>
            {pending ? t.submitting : t.submit}
          </button>
        </form>
      </main>
    </div>
  );
}
