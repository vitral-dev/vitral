import { useState, type FormEvent } from "react";
import { TOTP_CODE_LENGTH } from "../core/capabilities";
import type { MfaChallenge } from "../core/client";
import { digitsPattern, isDigits, readField, useFormKit, useHeadingFocus, type BaseFormProps } from "./kit";
import { SubmitButton, Title } from "./password";

export interface TwoFactorFormProps extends BaseFormProps {
  challenge: MfaChallenge;
  onSignedIn: () => void;
  defaultMethod?: "totp" | "backup_code";
  focusHeading?: boolean;
}

/** Authenticator code or a backup code (per `challenge.methods`) → `verifyMfa`. */
export function TwoFactorForm(p: TwoFactorFormProps) {
  const [method, setMethod] = useState<"totp" | "backup_code">(() => {
    const methods = p.challenge.methods;
    if (p.defaultMethod && methods.includes(p.defaultMethod)) return p.defaultMethod;
    return methods.includes("totp") ? "totp" : "backup_code";
  });
  const field = method === "totp" ? "code" : "backupCode";
  const kit = useFormKit("two-factor", p, { codeField: field });
  const title = useHeadingFocus(p.focusHeading);
  const { Form, Field, Input, Button } = kit.ui.components;
  const { t } = kit.ui;
  const other = method === "totp" ? "backup_code" : "totp";
  const canSwitch = p.challenge.methods.includes(other);

  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const form = event.currentTarget;
    const code = readField(form, field).trim();
    if (method === "totp" ? !isDigits(code, TOTP_CODE_LENGTH) : code === "") return kit.reject("invalid_code", form);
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
      <Field key={method} htmlFor={kit.inputId(field)} label={t(method === "totp" ? "fields.code" : "fields.backupCode")} {...kit.part("field")}>
        {method === "totp" ? (
          <Input
            {...kit.input("code", {
              type: "text",
              autoComplete: "one-time-code",
              inputMode: "numeric",
              pattern: digitsPattern(TOTP_CODE_LENGTH),
              maxLength: TOTP_CODE_LENGTH,
              required: true,
              spellCheck: false,
            })}
          />
        ) : (
          <Input
            {...kit.input("backupCode", {
              type: "text",
              autoComplete: "one-time-code",
              inputMode: "text",
              autoCapitalize: "characters",
              required: true,
              spellCheck: false,
            })}
          />
        )}
      </Field>
      <SubmitButton kit={kit}>{t("twoFactor.submit")}</SubmitButton>
      {canSwitch ? (
        <Button type="button" variant="link" onClick={toggle} disabled={kit.pending} {...kit.part("button")}>
          {other === "backup_code" ? t("twoFactor.useBackup") : t("twoFactor.useTotp")}
        </Button>
      ) : null}
    </Form>
  );
}
