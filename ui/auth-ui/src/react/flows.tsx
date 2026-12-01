import { useState, type ReactNode } from "react";
import type { MfaChallenge, Pending } from "../core/client";
import { useAuthClient, useAuthUIContext } from "./context";
import { EmailSignInForm } from "./email";
import type { BaseFormProps } from "./kit";
import { OAuthButtons } from "./oauth";
import { SignInForm, SignUpForm, VerifyEmailForm } from "./password";
import { TwoFactorForm } from "./mfa";

export interface FlowShow {
  /** `true`: every email method the backend has. A list limits them. Default true. */
  emailSignIn?: boolean | readonly ("magic" | "otp")[];
  /** Default true. */
  oauth?: boolean;
}

export interface SignInFlowProps extends BaseFormProps {
  onSignedIn: () => void;
  show?: FlowShow;
  defaultEmail?: string;
  onRedirect?: (url: string) => void;
  /** Under the password form: links to sign-up or recovery. */
  footer?: ReactNode;
}

function Divider(p: { form: "sign-in" | "sign-up" }) {
  const ui = useAuthUIContext();
  const { Divider: Slot } = ui.components;
  return (
    <Slot data-vitral-auth-part={`${p.form}.divider`} className={ui.classNames.divider}>
      {ui.t("common.or")}
    </Slot>
  );
}

/**
 * Sign-in, then the second factor in place. The challenge stays in React
 * memory: Vitral's `mfaToken` never touches a URL or storage.
 */
export function SignInFlow(p: SignInFlowProps) {
  const client = useAuthClient(p.client);
  const [challenge, setChallenge] = useState<MfaChallenge | null>(null);
  const common = { client, onError: p.onError };
  if (challenge) {
    return <TwoFactorForm {...common} className={p.className} challenge={challenge} onSignedIn={p.onSignedIn} focusHeading />;
  }
  const caps = client.capabilities;
  const emailShow = p.show?.emailSignIn ?? true;
  const kinds = (["magic", "otp"] as const).filter((kind) => {
    if (emailShow === false) return false;
    if (Array.isArray(emailShow) && !emailShow.includes(kind)) return false;
    return kind === "magic" ? caps.magicLink !== false : caps.emailOtp;
  });
  const showOAuth = (p.show?.oauth ?? true) && caps.oauth.length > 0;
  const extra = kinds.length > 0 || showOAuth;
  return (
    <div className={p.className} data-vitral-auth-part="sign-in.flow">
      <SignInForm {...common} defaultEmail={p.defaultEmail} onSignedIn={p.onSignedIn} onMfaRequired={setChallenge} footer={p.footer} />
      {extra && caps.password ? <Divider form="sign-in" /> : null}
      {kinds.map((kind) => (
        <EmailSignInForm key={kind} {...common} kind={kind} defaultEmail={p.defaultEmail} onSignedIn={p.onSignedIn} onMfaRequired={setChallenge} />
      ))}
      {showOAuth ? <OAuthButtons {...common} onRedirect={p.onRedirect} /> : null}
    </div>
  );
}

export interface SignUpFlowProps extends BaseFormProps {
  onSignedIn: () => void;
  show?: Pick<FlowShow, "oauth">;
  onRedirect?: (url: string) => void;
  footer?: ReactNode;
}

type SignUpStep = { step: "form" } | { step: "verify"; pending: Pending; email: string } | { step: "mfa"; challenge: MfaChallenge };

/** Sign-up, then the email code (or the "open the link" notice), then a second factor if one is active. */
export function SignUpFlow(p: SignUpFlowProps) {
  const client = useAuthClient(p.client);
  const [state, setState] = useState<SignUpStep>({ step: "form" });
  const [restarted, setRestarted] = useState(false);
  const common = { client, onError: p.onError, className: p.className };
  const toMfa = (challenge: MfaChallenge) => setState({ step: "mfa", challenge });
  if (state.step === "mfa") return <TwoFactorForm {...common} challenge={state.challenge} onSignedIn={p.onSignedIn} focusHeading />;
  if (state.step === "verify") {
    return (
      <VerifyEmailForm
        {...common}
        pending={state.pending}
        email={state.email}
        onSignedIn={p.onSignedIn}
        onMfaRequired={toMfa}
        onRestart={() => {
          setRestarted(true);
          setState({ step: "form" });
        }}
        focusHeading
      />
    );
  }
  const showOAuth = (p.show?.oauth ?? true) && client.capabilities.oauth.length > 0;
  return (
    <div className={p.className} data-vitral-auth-part="sign-up.flow">
      <SignUpForm
        client={client}
        onError={p.onError}
        onVerificationRequired={({ pending, email }) => setState({ step: "verify", pending, email })}
        onSignedIn={p.onSignedIn}
        onMfaRequired={toMfa}
        focusHeading={restarted}
        footer={p.footer}
      />
      {showOAuth ? <Divider form="sign-up" /> : null}
      {showOAuth ? <OAuthButtons client={client} onError={p.onError} onRedirect={p.onRedirect} /> : null}
    </div>
  );
}
