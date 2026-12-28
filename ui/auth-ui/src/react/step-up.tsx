// Asking a signed-in user to prove it is them, when the backend wants a recent sign-in.
import { useRef, useState, type FormEvent, type ReactNode } from "react";
import type { AccountClient, FactorMethod } from "../core/account";
import type { AuthResult } from "../core/client";
import type { AuthError } from "../core/errors";
import { LoadState, useAccount, useResource, type AccountScreenProps } from "./account-state";
import { useActionKit, useHeadingFocus, type ActionKit } from "./kit";
import { FactorField, factorFieldName, readFactor } from "./mfa";
import { SubmitButton, Title } from "./password";
import { usePasskeySupport } from "./passkey-support";

export interface StepUpFormProps extends AccountScreenProps {
  /** The proof was accepted: repeat what asked for it. */
  onDone: () => void;
  onCancel?: () => void;
  focusHeading?: boolean;
}

const loadFactors = (client: AccountClient) => client.getAccount();

/**
 * An authenticator or backup code when TOTP is on, a passkey when there is one. With neither, only a new
 * sign-in counts, and the form says so.
 */
export function StepUpForm(p: StepUpFormProps) {
  const { client } = useAccount(p.client);
  // Read now, not from the shared summary: another tab may have turned a factor on or off.
  const factors = useResource(client, loadFactors);
  const passkeysHere = usePasskeySupport(client);
  const [method, setMethod] = useState<FactorMethod>("totp");
  const [cancelled, setCancelled] = useState(false);
  const kit = useActionKit("step-up", p, { codeField: factorFieldName(method) });
  const title = useHeadingFocus(p.focusHeading);
  const { Form, Button, Notice } = kit.ui.components;
  const { t } = kit.ui;
  const byCode = factors.data?.totpEnabled === true;
  const byPasskey = (factors.data?.passkeyCount ?? 0) > 0 && client.capabilities.passkeys && passkeysHere;

  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!byCode) return;
    const form = event.currentTarget;
    setCancelled(false);
    const code = readFactor(form, method);
    if (code === null) return kit.reject("invalid_code", form);
    void kit.run(form, () => client.stepUpWithCode({ method, code }), () => p.onDone());
  };
  const withPasskey = () => {
    setCancelled(false);
    void kit.run(null, () => client.stepUpWithPasskey(), () => p.onDone(), {
      intercept: (error) => {
        if (error.code !== "passkey_cancelled") return false;
        setCancelled(true);
        return true;
      },
    });
  };
  const other = method === "totp" ? "backup_code" : "totp";

  let body: ReactNode = <LoadState kit={kit} resource={factors} />;
  if (factors.data && !byCode && !byPasskey) body = <Notice {...kit.part("notice")}>{t("stepUp.signInAgain")}</Notice>;
  else if (factors.data) {
    body = (
      <>
        <p {...kit.part("description")}>{t("stepUp.body")}</p>
        {kit.alert}
        {cancelled ? <Notice {...kit.part("notice")}>{t("stepUp.cancelled")}</Notice> : null}
        {byCode ? (
          <>
            <FactorField kit={kit} method={method} />
            <SubmitButton kit={kit}>{t("stepUp.submit")}</SubmitButton>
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
          </>
        ) : null}
        {byPasskey ? (
          <Button type="button" variant={byCode ? "secondary" : "primary"} disabled={kit.pending} onClick={withPasskey} {...kit.part("button")}>
            {t("stepUp.passkey")}
          </Button>
        ) : null}
      </>
    );
  }
  return (
    <Form onSubmit={onSubmit} aria-busy={kit.pending || factors.isLoading} aria-labelledby={title.id} {...kit.part("form", p.className)}>
      <Title kit={kit} id={title.id}>
        {t("stepUp.title")}
      </Title>
      {body}
      {p.onCancel ? (
        <Button type="button" variant="link" disabled={kit.pending} onClick={p.onCancel} {...kit.part("button")}>
          {t("common.cancel")}
        </Button>
      ) : null}
    </Form>
  );
}

export interface Reauth {
  /**
   * `kit.run`, for a call that may answer `reauth_required`. The first time, `prompt` asks for a step-up
   * and then the same call runs once more. If that one also answers `reauth_required`, it is shown as an
   * error: there is no second prompt, so it cannot loop.
   */
  run<T>(form: HTMLFormElement | null, call: () => Promise<AuthResult<T>>, onOk: (value: T) => void, intercept?: (error: AuthError) => boolean): void;
  /** The step-up form while it is needed. Render it instead of the rest: it is a form of its own. */
  prompt: ReactNode;
}

/** `focus` is where the focus goes when the step-up form leaves. */
export function useReauth(kit: ActionKit, o: { client: AccountClient; onError?: (error: AuthError) => void; focus: () => void }): Reauth {
  const [open, setOpen] = useState(false);
  const retry = useRef<(() => void) | null>(null);
  const close = () => {
    setOpen(false);
    o.focus();
    const repeat = retry.current;
    retry.current = null;
    return repeat;
  };
  return {
    run: (form, call, onOk, intercept) => {
      void kit.run(form, call, onOk, {
        intercept: (error) => {
          if (error.code !== "reauth_required") return intercept?.(error) ?? false;
          retry.current = () => void kit.run(null, call, onOk, { intercept });
          setOpen(true);
          return true;
        },
      });
    },
    prompt: open ? (
      <StepUpForm client={o.client} onError={o.onError} focusHeading onDone={() => close()?.()} onCancel={() => void close()} />
    ) : null,
  };
}
