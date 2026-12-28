import type { Provider } from "../core/capabilities";
import { ok, type MfaChallenge } from "../core/client";
import { ClaudeButton } from "./claude-button";
import type { ClaudeButtonTheme } from "./context";
import { useSubmitOnce } from "./email";
import { useFormKit, type BaseFormProps } from "./kit";

export interface OAuthButtonsProps extends BaseFormProps {
  /** Limits the buttons further. Default: every provider in `capabilities.oauth`. */
  providers?: readonly Provider[];
  /** Default `window.location.assign(url)`. */
  onRedirect?: (url: string) => void;
  /** Default: `claudeButtonTheme` of `<AuthUIProvider>`. */
  claudeButtonTheme?: ClaudeButtonTheme;
}

function defaultRedirect(url: string): void {
  (globalThis as { location?: { assign(u: string): void } }).location?.assign(url);
}

/**
 * One button per provider the backend has. Nothing when there is none. Claude has its own button,
 * outside the `Button` slot and `classNames`, because its look is fixed by Anthropic.
 */
export function OAuthButtons(p: OAuthButtonsProps) {
  const kit = useFormKit("oauth", p);
  const { Button } = kit.ui.components;
  const offered = kit.client.capabilities.oauth.filter((provider) => !p.providers || p.providers.includes(provider));
  if (offered.length === 0) return null;
  const start = (provider: Provider) =>
    void kit.run(null, () => kit.client.startOAuth({ provider }), ({ redirectTo }) => (p.onRedirect ?? defaultRedirect)(redirectTo));
  return (
    <div aria-busy={kit.pending} {...kit.part("form", p.className)}>
      {kit.alert}
      {offered.map((provider) =>
        provider === "claude" ? (
          <ClaudeButton
            key={provider}
            theme={p.claudeButtonTheme ?? kit.ui.claudeButtonTheme}
            disabled={kit.pending}
            onClick={() => start(provider)}
          >
            {kit.ui.t("oauth.claude")}
          </ClaudeButton>
        ) : (
          <Button
            key={provider}
            type="button"
            variant="secondary"
            disabled={kit.pending}
            onClick={() => start(provider)}
            {...kit.part("button")}
          >
            {kit.ui.t(`oauth.${provider}`)}
          </Button>
        ),
      )}
    </div>
  );
}

export interface OAuthCallbackProps extends BaseFormProps {
  provider: Provider;
  /** The query of the redirect URI (`code`, `state`, or `error`), parsed by the app. */
  params: Readonly<Record<string, string>>;
  onSignedIn: () => void;
  onMfaRequired: (challenge: MfaChallenge) => void;
}

/** The redirect URI page (Vitral, `oauthCallback: "app"`). Submits once. */
export function OAuthCallback(p: OAuthCallbackProps) {
  const kit = useFormKit("oauth-callback", p);
  const { Notice } = kit.ui.components;
  useSubmitOnce(
    kit,
    () => kit.client.completeOAuth({ provider: p.provider, params: p.params }),
    (outcome) => {
      if (outcome.status === "mfaRequired") p.onMfaRequired(outcome.challenge);
      else p.onSignedIn();
    },
  );
  return (
    <div aria-busy={kit.pending} {...kit.part("form", p.className)}>
      {kit.error ? kit.alert : <Notice {...kit.part("notice")}>{kit.ui.t("oauth.completing")}</Notice>}
    </div>
  );
}

export interface SignOutButtonProps extends BaseFormProps {
  /** Always called: the local session is gone even when the server did not answer. */
  onSignedOut: () => void;
}

export function SignOutButton(p: SignOutButtonProps) {
  const kit = useFormKit("sign-out", p);
  const { Button } = kit.ui.components;
  const signOut = () =>
    void kit.run(
      null,
      async () => {
        try {
          const result = await kit.client.signOut();
          if (!result.ok) p.onError?.(result.error);
        } catch {
          // An app override that rejects still signs out here.
        }
        return ok(undefined);
      },
      () => p.onSignedOut(),
    );
  return (
    <Button type="button" variant="secondary" disabled={kit.pending} onClick={signOut} {...kit.part("submit", p.className)}>
      {kit.ui.t("signOut.submit")}
    </Button>
  );
}
