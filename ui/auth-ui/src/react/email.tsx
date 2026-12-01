import { useEffect, useRef, useState, type FormEvent } from "react";
import type { CompleteEmailSignInInput, MfaChallenge, Pending, PendingCode, SignInOutcome } from "../core/client";
import { EMAIL_SHAPE, isDigits, readField, useFormKit, useHeadingFocus, type BaseFormProps, type FormKit } from "./kit";
import { CodeField, EmailField, SubmitButton, Title } from "./password";

export interface EmailSignInFormProps extends BaseFormProps {
  kind: "magic" | "otp";
  onSignedIn: () => void;
  onMfaRequired: (challenge: MfaChallenge) => void;
  defaultEmail?: string;
  focusHeading?: boolean;
}

function settle(p: { onSignedIn: () => void; onMfaRequired: (c: MfaChallenge) => void }) {
  return (outcome: SignInOutcome) => {
    if (outcome.status === "mfaRequired") p.onMfaRequired(outcome.challenge);
    else p.onSignedIn();
  };
}

/** Magic link (a neutral notice) or email OTP (a code step in place). Hidden when the backend has neither. */
export function EmailSignInForm(p: EmailSignInFormProps) {
  const kit = useFormKit("email-sign-in", p);
  const [sent, setSent] = useState<{ pending: Pending; email: string } | null>(null);
  const caps = kit.client.capabilities;
  const enabled = p.kind === "magic" ? caps.magicLink !== false : caps.emailOtp;
  if (!enabled) return null;
  if (sent && sent.pending.kind === "code") {
    return <OtpStep {...p} kit={kit} pending={sent.pending} restart={() => setSent(null)} />;
  }
  return <EmailStep {...p} kit={kit} sent={sent !== null} onSent={setSent} />;
}

function EmailStep(p: EmailSignInFormProps & { kit: FormKit; sent: boolean; onSent: (s: { pending: Pending; email: string }) => void }) {
  const { kit } = p;
  const title = useHeadingFocus(p.focusHeading);
  const { Form, Notice } = kit.ui.components;
  const { t } = kit.ui;
  const label = p.kind === "magic" ? t("emailSignIn.magic") : t("emailSignIn.otp");
  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const form = event.currentTarget;
    const email = readField(form, "email").trim();
    if (!EMAIL_SHAPE.test(email)) return kit.reject("invalid_email", form);
    void kit.run(form, () => kit.client.sendEmailSignIn({ email, kind: p.kind }), (pending) => p.onSent({ pending, email }));
  };
  return (
    <Form onSubmit={onSubmit} aria-busy={kit.pending} aria-labelledby={title.id} {...kit.part("form", p.className)}>
      <Title kit={kit} id={title.id}>
        {label}
      </Title>
      {p.sent ? <Notice {...kit.part("notice")}>{t("emailSignIn.magicSent")}</Notice> : null}
      {kit.alert}
      <EmailField kit={kit} defaultValue={p.defaultEmail} />
      <SubmitButton kit={kit}>{label}</SubmitButton>
    </Form>
  );
}

function OtpStep(p: EmailSignInFormProps & { kit: FormKit; pending: PendingCode; restart: () => void }) {
  const { kit } = p;
  const title = useHeadingFocus(true);
  const { Form, Notice, Button } = kit.ui.components;
  const { t } = kit.ui;
  const length = kit.client.capabilities.emailCodeLength;
  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const form = event.currentTarget;
    const code = readField(form, "code").trim();
    if (!isDigits(code, length)) return kit.reject("invalid_code", form);
    void kit.run(form, () => kit.client.completeEmailSignIn({ pending: p.pending, code }), settle(p));
  };
  return (
    <Form onSubmit={onSubmit} aria-busy={kit.pending} aria-labelledby={title.id} {...kit.part("form", p.className)}>
      <Title kit={kit} id={title.id}>
        {t("emailSignIn.otp")}
      </Title>
      <Notice {...kit.part("notice")}>{t("emailSignIn.otpSent", { length })}</Notice>
      {kit.alert}
      <CodeField kit={kit} length={length} />
      <SubmitButton kit={kit}>{t("emailSignIn.otpSubmit")}</SubmitButton>
      <Button type="button" variant="link" onClick={p.restart} {...kit.part("button")}>
        {t("emailSignIn.restart")}
      </Button>
    </Form>
  );
}

/**
 * Submits once on mount (a ref keeps StrictMode's double effect to one call)
 * and reports the outcome. Shared by the magic-link and OAuth callbacks.
 */
export function useSubmitOnce(kit: FormKit, call: () => ReturnType<FormKit["client"]["completeEmailSignIn"]>, onOutcome: (o: SignInOutcome) => void) {
  const started = useRef(false);
  const latest = useRef({ call, onOutcome });
  latest.current = { call, onOutcome };
  useEffect(() => {
    if (started.current) return;
    started.current = true;
    void kit.run(null, () => latest.current.call(), (o) => latest.current.onOutcome(o));
  }, []);
}

export interface MagicLinkCallbackProps extends BaseFormProps {
  /** The app parses `?id=…&code=…` from the link and passes them here. */
  params: Readonly<Record<string, string>>;
  onSignedIn: () => void;
  onMfaRequired: (challenge: MfaChallenge) => void;
}

/** The page the magic link opens (Vitral, `magicLink: "app"`). */
export function MagicLinkCallback(p: MagicLinkCallbackProps) {
  const kit = useFormKit("magic-link", p);
  const { Notice } = kit.ui.components;
  const input: CompleteEmailSignInInput = { link: p.params };
  useSubmitOnce(kit, () => kit.client.completeEmailSignIn(input), settle(p));
  return (
    <div aria-busy={kit.pending} {...kit.part("form", p.className)}>
      {kit.error ? kit.alert : <Notice {...kit.part("notice")}>{kit.ui.t("emailSignIn.completing")}</Notice>}
    </div>
  );
}
