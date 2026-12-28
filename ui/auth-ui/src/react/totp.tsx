// The authenticator app: turn it on (secret → code → backup codes), new backup codes, turn it off.
import { useState, type FormEvent, type ReactNode } from "react";
import type { FactorMethod, TotpSetup } from "../core/account";
import { LoadState, Section, useAccount, useScreenTitle, type AccountScreenProps } from "./account-state";
import { useActionKit } from "./kit";
import { FactorField, factorFieldName, readFactor } from "./mfa";
import { SubmitButton } from "./password";
import { useReauth } from "./step-up";

export interface TotpSettingsProps extends AccountScreenProps {
  /** Draws the QR code of the `otpauth://` URI. Without it the screen has the key and the URI as text. */
  renderQr?: (otpauthUri: string) => ReactNode;
}

// The secret and the backup codes live in this state only, and leave with the step.
type Step =
  | { name: "idle" }
  | { name: "enroll"; setup: TotpSetup }
  | { name: "codes"; codes: readonly string[] }
  | { name: "regenerate" }
  | { name: "remove" };

const IDLE: Step = { name: "idle" };

export function TotpSettings(p: TotpSettingsProps) {
  const { client, summary, changed } = useAccount(p.client);
  const [step, setStep] = useState<Step>(IDLE);
  const [method, setMethod] = useState<FactorMethod>("totp");
  const [notice, setNotice] = useState<string | null>(null);
  const kit = useActionKit("totp", p, { codeField: factorFieldName(step.name === "remove" ? method : "totp") });
  const title = useScreenTitle();
  const reauth = useReauth(kit, { client, onError: p.onError, focus: title.focus });
  const { Form, Button, Notice } = kit.ui.components;
  const { t } = kit.ui;
  if (!client.capabilities.totp) return null;

  const go = (next: Step, text: string | null = null) => {
    kit.clearError();
    setMethod("totp");
    setNotice(text);
    setStep(next);
    title.focus();
  };
  const start = () => {
    setNotice(null);
    reauth.run(null, () => client.startTotp(), (setup) => go({ name: "enroll", setup }), (error) => {
      // Turned on somewhere else: show it as it is now, along with the message.
      if (error.code === "factor_active") changed();
      return false;
    });
  };
  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const form = event.currentTarget;
    const used = step.name === "remove" ? method : "totp";
    const code = readFactor(form, used);
    if (code === null) return kit.reject("invalid_code", form);
    if (step.name === "enroll") {
      reauth.run(form, () => client.confirmTotp({ code }), (value) => {
        changed();
        go({ name: "codes", codes: value.backupCodes });
      });
    } else if (step.name === "regenerate") {
      reauth.run(form, () => client.regenerateBackupCodes({ code }), (value) => go({ name: "codes", codes: value.backupCodes }));
    } else if (step.name === "remove") {
      reauth.run(form, () => client.removeTotp({ method: used, code }), () => {
        changed();
        go(IDLE, t("totp.removed"));
      });
    }
  };

  let body: ReactNode;
  if (step.name === "codes") {
    body = (
      <>
        <Notice {...kit.part("notice")}>{t("totp.saveCodes")}</Notice>
        <ul aria-label={t("totp.codesLabel")} {...kit.part("list")}>
          {step.codes.map((code) => (
            <li key={code} {...kit.part("item")}>
              <code {...kit.part("code")}>{code}</code>
            </li>
          ))}
        </ul>
        <Button type="button" variant="primary" onClick={() => go(IDLE)} {...kit.part("button")}>
          {t("totp.codesSaved")}
        </Button>
      </>
    );
  } else if (step.name !== "idle") {
    const other = method === "totp" ? "backup_code" : "totp";
    body = (
      <Form onSubmit={onSubmit} aria-busy={kit.pending} aria-labelledby={title.id} {...kit.part("form")}>
        {step.name === "enroll" ? (
          <>
            <p {...kit.part("description")}>{t("totp.enrollBody")}</p>
            {p.renderQr?.(step.setup.otpauthUri)}
            <dl {...kit.part("list")}>
              <dt {...kit.part("term")}>{t("totp.secret")}</dt>
              <dd {...kit.part("detail")}>
                <code {...kit.part("code")}>{step.setup.secret}</code>
              </dd>
              <dt {...kit.part("term")}>{t("totp.uri")}</dt>
              <dd {...kit.part("detail")}>
                <code {...kit.part("code")}>{step.setup.otpauthUri}</code>
              </dd>
            </dl>
          </>
        ) : (
          <p {...kit.part("description")}>{t(step.name === "remove" ? "totp.removeBody" : "totp.regenerateBody")}</p>
        )}
        {kit.alert}
        <FactorField kit={kit} method={step.name === "remove" ? method : "totp"} />
        <SubmitButton kit={kit}>
          {t(step.name === "enroll" ? "totp.enrollSubmit" : step.name === "remove" ? "totp.remove" : "totp.regenerate")}
        </SubmitButton>
        {step.name === "remove" ? (
          <Button
            type="button"
            variant="link"
            disabled={kit.pending}
            onClick={() => {
              kit.clearError();
              setMethod(other);
            }}
            {...kit.part("button")}
          >
            {t(other === "backup_code" ? "twoFactor.useBackup" : "twoFactor.useTotp")}
          </Button>
        ) : null}
        <Button type="button" variant="link" disabled={kit.pending} onClick={() => go(IDLE)} {...kit.part("button")}>
          {t("common.cancel")}
        </Button>
      </Form>
    );
  } else {
    body = (
      <>
        <LoadState kit={kit} resource={summary} />
        {kit.alert}
        {notice ? <Notice {...kit.part("notice")}>{notice}</Notice> : null}
        {summary.data ? <p {...kit.part("description")}>{t(summary.data.totpEnabled ? "totp.on" : "totp.off")}</p> : null}
        {summary.data?.totpEnabled ? (
          <>
            <Button type="button" variant="secondary" disabled={kit.pending} onClick={() => go({ name: "regenerate" })} {...kit.part("button")}>
              {t("totp.regenerate")}
            </Button>
            <Button type="button" variant="secondary" disabled={kit.pending} onClick={() => go({ name: "remove" })} {...kit.part("button")}>
              {t("totp.remove")}
            </Button>
          </>
        ) : summary.data ? (
          <Button type="button" variant="primary" disabled={kit.pending} onClick={start} {...kit.part("button")}>
            {t("totp.enroll")}
          </Button>
        ) : null}
      </>
    );
  }
  return (
    <Section kit={kit} titleId={title.id} title={t("totp.title")} busy={summary.isLoading} className={p.className}>
      {reauth.prompt ?? body}
    </Section>
  );
}
