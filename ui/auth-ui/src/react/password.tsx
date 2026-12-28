import { useState, type FormEvent, type ReactNode } from "react";
import type { MfaChallenge, Pending, PendingCode } from "../core/client";
import {
  EMAIL_SHAPE,
  digitsPattern,
  isDigits,
  readField,
  useFormKit,
  useHeadingFocus,
  type ActionKit,
  type BaseFormProps,
  type FormKit,
} from "./kit";

function Title(p: { kit: ActionKit; id: string; children: ReactNode }) {
  return (
    <h2 id={p.id} tabIndex={-1} {...p.kit.part("title")}>
      {p.children}
    </h2>
  );
}

function SubmitButton(p: { kit: ActionKit; children: ReactNode }) {
  const { Button } = p.kit.ui.components;
  return (
    <Button type="submit" variant="primary" disabled={p.kit.pending} {...p.kit.part("submit")}>
      {p.children}
    </Button>
  );
}

function EmailField(p: { kit: FormKit; defaultValue?: string }) {
  const { Field, Input } = p.kit.ui.components;
  return (
    <Field htmlFor={p.kit.inputId("email")} label={p.kit.ui.t("fields.email")} {...p.kit.part("field")}>
      <Input
        {...p.kit.input("email", {
          type: "email",
          autoComplete: "email",
          inputMode: "email",
          required: true,
          defaultValue: p.defaultValue,
          autoCapitalize: "none",
          spellCheck: false,
        })}
      />
    </Field>
  );
}

export function NewPasswordField(p: { kit: ActionKit; name: "password" | "newPassword"; min: number }) {
  const { Field, Input } = p.kit.ui.components;
  const min = p.min;
  const hintId = `${p.kit.inputId(p.name)}-hint`;
  return (
    <Field
      htmlFor={p.kit.inputId(p.name)}
      label={p.kit.ui.t(p.name === "password" ? "fields.password" : "fields.newPassword")}
      description={p.kit.ui.t("password.hint", { min })}
      descriptionId={hintId}
      {...p.kit.part("field")}
    >
      <Input {...p.kit.input(p.name, { type: "password", autoComplete: "new-password", required: true, minLength: min, hintId })} />
    </Field>
  );
}

export function CodeField(p: { kit: ActionKit; length: number; name?: "code" }) {
  const { Field, Input } = p.kit.ui.components;
  return (
    <Field htmlFor={p.kit.inputId("code")} label={p.kit.ui.t("fields.code")} {...p.kit.part("field")}>
      <Input
        {...p.kit.input("code", {
          type: "text",
          autoComplete: "one-time-code",
          inputMode: "numeric",
          pattern: digitsPattern(p.length),
          maxLength: p.length,
          required: true,
          spellCheck: false,
        })}
      />
    </Field>
  );
}

export { EmailField, SubmitButton, Title };

// ── sign-in ─────────────────────────────────────────────────────────────────

export interface SignInFormProps extends BaseFormProps {
  onSignedIn: () => void;
  onMfaRequired: (challenge: MfaChallenge) => void;
  defaultEmail?: string;
  /** Move focus to the heading on mount (when this form replaced another step). */
  focusHeading?: boolean;
  /** Under the submit button: links to sign-up or recovery. */
  footer?: ReactNode;
}

export function SignInForm(p: SignInFormProps) {
  const kit = useFormKit("sign-in", p);
  const title = useHeadingFocus(p.focusHeading);
  const { Form, Field, Input } = kit.ui.components;
  const { t } = kit.ui;
  if (!kit.client.capabilities.password) return null;
  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const form = event.currentTarget;
    const email = readField(form, "email").trim();
    const password = readField(form, "password");
    if (!EMAIL_SHAPE.test(email)) return kit.reject("invalid_email", form);
    if (password === "") return kit.reject("invalid_credentials", form);
    void kit.run(form, () => kit.client.signInWithPassword({ email, password }), (outcome) => {
      if (outcome.status === "mfaRequired") p.onMfaRequired(outcome.challenge);
      else p.onSignedIn();
    });
  };
  return (
    <Form onSubmit={onSubmit} aria-busy={kit.pending} aria-labelledby={title.id} {...kit.part("form", p.className)}>
      <Title kit={kit} id={title.id}>
        {t("signIn.title")}
      </Title>
      {kit.alert}
      <EmailField kit={kit} defaultValue={p.defaultEmail} />
      <Field htmlFor={kit.inputId("password")} label={t("fields.password")} {...kit.part("field")}>
        <Input {...kit.input("password", { type: "password", autoComplete: "current-password", required: true })} />
      </Field>
      <SubmitButton kit={kit}>{t("signIn.submit")}</SubmitButton>
      {p.footer}
    </Form>
  );
}

// ── sign-up ─────────────────────────────────────────────────────────────────

export interface SignUpFormProps extends BaseFormProps {
  onVerificationRequired: (i: { pending: Pending; email: string }) => void;
  onSignedIn: () => void;
  onMfaRequired: (challenge: MfaChallenge) => void;
  defaultEmail?: string;
  focusHeading?: boolean;
  footer?: ReactNode;
}

export function SignUpForm(p: SignUpFormProps) {
  const kit = useFormKit("sign-up", p);
  const title = useHeadingFocus(p.focusHeading);
  const { Form, Field, Input } = kit.ui.components;
  const { t } = kit.ui;
  const caps = kit.client.capabilities;
  if (!caps.password) return null;
  const nameMode = caps.signUp.name;
  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const form = event.currentTarget;
    const email = readField(form, "email").trim();
    const password = readField(form, "password");
    const name = nameMode === "hidden" ? undefined : readField(form, "name").trim();
    if (!EMAIL_SHAPE.test(email)) return kit.reject("invalid_email", form);
    if (password.length < caps.passwordPolicy.minLength) return kit.reject("password_too_short", form);
    const input = name === undefined || name === "" ? { email, password } : { email, password, name };
    void kit.run(form, () => kit.client.signUpWithPassword(input), (outcome) => {
      if (outcome.status === "verificationRequired") p.onVerificationRequired({ pending: outcome.pending, email });
      else if (outcome.status === "mfaRequired") p.onMfaRequired(outcome.challenge);
      else p.onSignedIn();
    });
  };
  return (
    <Form onSubmit={onSubmit} aria-busy={kit.pending} aria-labelledby={title.id} {...kit.part("form", p.className)}>
      <Title kit={kit} id={title.id}>
        {t("signUp.title")}
      </Title>
      {kit.alert}
      {nameMode !== "hidden" ? (
        <Field htmlFor={kit.inputId("name")} label={t("fields.name")} {...kit.part("field")}>
          <Input {...kit.input("name", { type: "text", autoComplete: "name", required: nameMode === "required" })} />
        </Field>
      ) : null}
      <EmailField kit={kit} defaultValue={p.defaultEmail} />
      <NewPasswordField kit={kit} name="password" min={caps.passwordPolicy.minLength} />
      <SubmitButton kit={kit}>{t("signUp.submit")}</SubmitButton>
      {p.footer}
    </Form>
  );
}

// ── verify email ────────────────────────────────────────────────────────────

export interface VerifyEmailFormProps extends BaseFormProps {
  pending: Pending;
  email: string;
  onSignedIn: () => void;
  onMfaRequired: (challenge: MfaChallenge) => void;
  onRestart?: () => void;
  focusHeading?: boolean;
}

export function VerifyEmailForm(p: VerifyEmailFormProps) {
  const kit = useFormKit("verify-email", p);
  const title = useHeadingFocus(p.focusHeading);
  const [resent, setResent] = useState(false);
  const { Form, Button, Notice } = kit.ui.components;
  const { t } = kit.ui;
  const caps = kit.client.capabilities;
  const restart = p.onRestart ? (
    <Button type="button" variant="link" onClick={p.onRestart} {...kit.part("button")}>
      {t("verify.restart")}
    </Button>
  ) : null;

  if (p.pending.kind === "link") {
    const resend = () =>
      void kit.run(null, () => kit.client.resendVerification({ email: p.email }), () => setResent(true));
    return (
      <div aria-busy={kit.pending} aria-labelledby={title.id} {...kit.part("form", p.className)}>
        <Title kit={kit} id={title.id}>
          {t("verify.title")}
        </Title>
        <Notice {...kit.part("notice")}>{t("verify.bodyLink")}</Notice>
        {kit.alert}
        {resent ? <Notice {...kit.part("notice")}>{t("verify.resent")}</Notice> : null}
        {caps.resendVerification ? (
          <Button type="button" variant="secondary" disabled={kit.pending} onClick={resend} {...kit.part("button")}>
            {t("verify.resend")}
          </Button>
        ) : null}
        {restart}
      </div>
    );
  }

  const pending = p.pending as PendingCode;
  const length = caps.emailCodeLength;
  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const form = event.currentTarget;
    const code = readField(form, "code").trim();
    if (!isDigits(code, length)) return kit.reject("invalid_code", form);
    void kit.run(form, () => kit.client.verifyEmail({ pending, code }), (outcome) => {
      if (outcome.status === "mfaRequired") p.onMfaRequired(outcome.challenge);
      else p.onSignedIn();
    });
  };
  return (
    <Form onSubmit={onSubmit} aria-busy={kit.pending} aria-labelledby={title.id} {...kit.part("form", p.className)}>
      <Title kit={kit} id={title.id}>
        {t("verify.title")}
      </Title>
      <Notice {...kit.part("notice")}>{t("verify.bodyCode", { length, email: p.email })}</Notice>
      {kit.alert}
      <CodeField kit={kit} length={length} />
      <SubmitButton kit={kit}>{t("verify.submit")}</SubmitButton>
      {restart}
    </Form>
  );
}

// ── recovery ────────────────────────────────────────────────────────────────

export interface PasswordResetRequestFormProps extends BaseFormProps {
  /** Called after the request, known address or not. */
  onSent?: (i: { pending: Pending; email: string }) => void;
  /** In `code` mode the form moves in place to the reset step; this is called when it is done. */
  onDone?: () => void;
  defaultEmail?: string;
  focusHeading?: boolean;
}

export function PasswordResetRequestForm(p: PasswordResetRequestFormProps) {
  const kit = useFormKit("reset-request", p);
  const title = useHeadingFocus(p.focusHeading);
  const [sent, setSent] = useState<Pending | null>(null);
  const [done, setDone] = useState(false);
  const { Form, Notice } = kit.ui.components;
  const { t } = kit.ui;
  if (kit.client.capabilities.recovery === false) return null;
  if (done) {
    return (
      <div {...kit.part("form", p.className)}>
        <Notice {...kit.part("notice")}>{t("recovery.done")}</Notice>
      </div>
    );
  }
  if (sent && sent.kind === "code") {
    return (
      <PasswordResetForm
        client={kit.client}
        className={p.className}
        onError={p.onError}
        pending={sent}
        onDone={() => {
          setDone(true);
          p.onDone?.();
        }}
        focusHeading
        notice={t("recovery.sent")}
      />
    );
  }
  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const form = event.currentTarget;
    const email = readField(form, "email").trim();
    if (!EMAIL_SHAPE.test(email)) return kit.reject("invalid_email", form);
    void kit.run(form, () => kit.client.requestPasswordReset({ email }), (pending) => {
      setSent(pending);
      p.onSent?.({ pending, email });
    });
  };
  return (
    <Form onSubmit={onSubmit} aria-busy={kit.pending} aria-labelledby={title.id} {...kit.part("form", p.className)}>
      <Title kit={kit} id={title.id}>
        {t("recovery.title")}
      </Title>
      {sent ? <Notice {...kit.part("notice")}>{t("recovery.sent")}</Notice> : <p {...kit.part("description")}>{t("recovery.body")}</p>}
      {kit.alert}
      <EmailField kit={kit} defaultValue={p.defaultEmail} />
      <SubmitButton kit={kit}>{t("recovery.submit")}</SubmitButton>
    </Form>
  );
}

export type PasswordResetFormProps = BaseFormProps & {
  onDone: () => void;
  focusHeading?: boolean;
  /** Shown above the fields (the neutral "if an account exists…" notice). */
  notice?: ReactNode;
} & ({ pending: PendingCode; token?: undefined } | { token: string; pending?: undefined });

export function PasswordResetForm(p: PasswordResetFormProps) {
  const kit = useFormKit("reset", p, { passwordField: "newPassword" });
  const title = useHeadingFocus(p.focusHeading);
  const { Form, Notice } = kit.ui.components;
  const { t } = kit.ui;
  const caps = kit.client.capabilities;
  const length = caps.emailCodeLength;
  const byCode = p.pending !== undefined;
  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const form = event.currentTarget;
    const newPassword = readField(form, "newPassword");
    const code = byCode ? readField(form, "code").trim() : "";
    if (byCode && !isDigits(code, length)) return kit.reject("invalid_code", form);
    if (newPassword.length < caps.passwordPolicy.minLength) return kit.reject("password_too_short", form);
    const input = p.pending !== undefined ? { pending: p.pending, code, newPassword } : { token: p.token, newPassword };
    void kit.run(form, () => kit.client.resetPassword(input), () => p.onDone());
  };
  return (
    <Form onSubmit={onSubmit} aria-busy={kit.pending} aria-labelledby={title.id} {...kit.part("form", p.className)}>
      <Title kit={kit} id={title.id}>
        {t("recovery.completeTitle")}
      </Title>
      {p.notice !== undefined ? <Notice {...kit.part("notice")}>{p.notice}</Notice> : null}
      {byCode ? <p {...kit.part("description")}>{t("recovery.completeBody", { length })}</p> : null}
      {kit.alert}
      {byCode ? <CodeField kit={kit} length={length} /> : null}
      <NewPasswordField kit={kit} name="newPassword" min={caps.passwordPolicy.minLength} />
      <SubmitButton kit={kit}>{t("recovery.completeSubmit")}</SubmitButton>
    </Form>
  );
}
