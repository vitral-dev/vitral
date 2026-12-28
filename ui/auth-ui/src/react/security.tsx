import type { AccountClient } from "../core/account";
import { AccountProvider } from "./account-state";
import { ChangePasswordForm, SessionsList, type SessionsListProps } from "./account";
import { PasskeySettings } from "./passkeys";
import { TotpSettings, type TotpSettingsProps } from "./totp";

export interface SecuritySettingsProps extends Pick<SessionsListProps, "onSignedOut" | "onError">, Pick<TotpSettingsProps, "renderQr"> {
  /** Without it, the screens use the `AccountProvider` around them. */
  client?: AccountClient;
}

/** Password, authenticator app, passkeys and sessions, one under the other. What the client cannot do is left out. */
export function SecuritySettings(p: SecuritySettingsProps) {
  const screens = (
    <>
      <ChangePasswordForm onError={p.onError} />
      <TotpSettings onError={p.onError} renderQr={p.renderQr} />
      <PasskeySettings onError={p.onError} />
      <SessionsList onError={p.onError} onSignedOut={p.onSignedOut} />
    </>
  );
  return p.client ? <AccountProvider client={p.client}>{screens}</AccountProvider> : screens;
}
