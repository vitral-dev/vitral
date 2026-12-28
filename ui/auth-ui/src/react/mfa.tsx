import { useState, type FormEvent } from "react";
import type { FactorMethod } from "../core/account";
import { TOTP_CODE_LENGTH } from "../core/capabilities";
import type { MfaChallenge } from "../core/client";
import { isDigits, readField, useFormKit, useHeadingFocus, type ActionKit, type BaseFormProps } from "./kit";
import { CodeField, SubmitButton, Title } from "./password";

export function factorFieldName(method: FactorMethod): "code" | "backupCode" {
  return method === "totp" ? "code" : "backupCode";
}

/** What was typed, or null when it cannot be a code of that method. */
export function readFactor(form: HTMLFormElement, method: FactorMethod): string | null {
  const code = readField(form, factorFieldName(method)).trim();
  return (method === "totp" ? isDigits(code, TOTP_CODE_LENGTH) : code !== "") ? code : null;
}

/** The input for an authenticator code or a backup code. */
export function FactorField(p: { kit: ActionKit; method: FactorMethod }) {
  const { Field, Input } = p.kit.ui.components;
  if (p.method === "totp") return <CodeField kit={p.kit} length={TOTP_CODE_LENGTH} />;
  return (
    <Field htmlFor={p.kit.inputId("backupCode")} label={p.kit.ui.t("fields.backupCode")} {...p.kit.part("field")}>
      <Input
        {...p.kit.input("backupCode", {
          type: "text",
          autoComplete: "one-time-code",
          inputMode: "text",
          autoCapitalize: "characters",
          required: true,
          spellCheck: false,
        })}
      />
    </Field>
  );
}

export interface TwoFactorFormProps extends BaseFormProps {
  challenge: MfaChallenge;
  onSignedIn: () => void;
  defaultMethod?: FactorMethod;
  focusHeading?: boolean;
}

/** Authenticator code or a backup code (per `challenge.methods`) → `verifyMfa`. */
export function TwoFactorForm(p: TwoFactorFormProps) {
  const [method, setMethod] = useState<FactorMethod>(() => {
    const methods = p.challenge.methods;
    if (p.defaultMethod && methods.includes(p.defaultMethod)) return p.defaultMethod;
    return methods.includes("totp") ? "totp" : "backup_code";
  });
  const kit = useFormKit("two-factor", p, { codeField: factorFieldName(method) });
  const title = useHeadingFocus(p.focusHeading);
  const { Form, Button } = kit.ui.components;
  const { t } = kit.ui;
  const other = method === "totp" ? "backup_code" : "totp";
  const canSwitch = p.challenge.methods.includes(other);

  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const form = event.currentTarget;
    const code = readFactor(form, method);
    if (code === null) return kit.reject("invalid_code", form);
    void kit.run(form, () => kit.client.verifyMfa({ challenge: p.challenge, method, code }), () => p.onSignedIn());
  };
  const toggle = () => {
    kit.clearError();
    setMethod(other);
  };

  return (
    <Form onSubmit={onSubmit} aria-busy={kit.pending} aria-labelledby={title.id} {...kit.part("form", p.className)}>
      <Title kit={kit} id={title.id}>
        {t("twoFactor.title")}
      </Title>
      <p {...kit.part("description")}>{method === "totp" ? t("twoFactor.body") : t("twoFactor.bodyBackup")}</p>
      {kit.alert}
      <FactorField kit={kit} method={method} />
      <SubmitButton kit={kit}>{t("twoFactor.submit")}</SubmitButton>
      {canSwitch ? (
        <Button type="button" variant="link" onClick={toggle} disabled={kit.pending} {...kit.part("button")}>
          {other === "backup_code" ? t("twoFactor.useBackup") : t("twoFactor.useTotp")}
        </Button>
      ) : null}
    </Form>
  );
}
