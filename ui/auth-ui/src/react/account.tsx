// The account screens that need no extra proof: the profile, the password and the open sessions.
import { useState, type FormEvent, type ReactNode } from "react";
import type { AccountClient, AccountSession } from "../core/account";
import { LoadState, Section, formatDate, useAccount, useResource, useScreenTitle, type AccountScreenProps } from "./account-state";
import { readField, useActionKit, type ActionKit, type FieldName } from "./kit";
import { NewPasswordField, SubmitButton, Title } from "./password";

const PROVIDER_NAMES: Readonly<Record<string, string>> = Object.freeze({ google: "Google", github: "GitHub", claude: "Claude" });

function Row(p: { kit: ActionKit; term: string; children: ReactNode }) {
  return (
    <div {...p.kit.part("item")}>
      <dt {...p.kit.part("term")}>{p.term}</dt>
      <dd {...p.kit.part("detail")}>{p.children}</dd>
    </div>
  );
}

/** The user id, the email and how this account can sign in. Read-only: there is no route that edits them. */
export function AccountProfile(p: AccountScreenProps) {
  const { client, summary } = useAccount(p.client);
  const kit = useActionKit("account", p);
  const title = useScreenTitle();
  const { t } = kit.ui;
  const account = summary.data;
  return (
    <Section kit={kit} titleId={title.id} title={t("account.title")} busy={summary.isLoading} className={p.className}>
      <LoadState kit={kit} resource={summary} />
      {account ? (
        <dl {...kit.part("list")}>
          <Row kit={kit} term={t("account.userId")}>
            {account.userId}
          </Row>
          <Row kit={kit} term={t("fields.email")}>
            {account.email === null
              ? t("account.noEmail")
              : t(account.emailVerified ? "account.emailVerified" : "account.emailUnverified", { email: account.email })}
          </Row>
          {client.capabilities.password ? (
            <Row kit={kit} term={t("fields.password")}>
              {t(account.hasPassword ? "account.passwordSet" : "account.passwordNotSet")}
            </Row>
          ) : null}
          <Row kit={kit} term={t("account.providers")}>
            {account.providers.length === 0 ? t("account.noProviders") : account.providers.map((name) => PROVIDER_NAMES[name] ?? name).join(", ")}
          </Row>
        </dl>
      ) : null}
    </Section>
  );
}

// ── password ────────────────────────────────────────────────────────────────

export interface ChangePasswordFormProps extends AccountScreenProps {
  onChanged?: () => void;
  /** Ask for the new password twice. Default true. */
  confirm?: boolean;
}

function PasswordField(p: { kit: ActionKit; name: Extract<FieldName, "currentPassword" | "confirmPassword"> }) {
  const { Field, Input } = p.kit.ui.components;
  const autoComplete = p.name === "currentPassword" ? "current-password" : "new-password";
  return (
    <Field htmlFor={p.kit.inputId(p.name)} label={p.kit.ui.t(`fields.${p.name}`)} {...p.kit.part("field")}>
      <Input {...p.kit.input(p.name, { type: "password", autoComplete, required: true })} />
    </Field>
  );
}

/** Current and new password. The backend signs out the user's other sessions, and the notice says so. */
export function ChangePasswordForm(p: ChangePasswordFormProps) {
  const { client, summary, changed } = useAccount(p.client);
  const kit = useActionKit("change-password", p, { passwordField: "newPassword" });
  const title = useScreenTitle();
  const [done, setDone] = useState(false);
  const { Form, Notice } = kit.ui.components;
  const { t } = kit.ui;
  const caps = client.capabilities;
  const confirm = p.confirm !== false;
  if (!caps.password) return null;
  // Until the summary arrives the form is there: almost every account has a password.
  if (summary.data?.hasPassword === false) {
    return (
      <Section kit={kit} titleId={title.id} title={t("changePassword.title")} className={p.className}>
        <Notice {...kit.part("notice")}>{t("changePassword.noPassword")}</Notice>
      </Section>
    );
  }
  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const form = event.currentTarget;
    const currentPassword = readField(form, "currentPassword");
    const newPassword = readField(form, "newPassword");
    setDone(false);
    if (currentPassword === "") return kit.reject("invalid_password", form);
    if (newPassword.length < caps.passwordPolicy.minLength) return kit.reject("password_too_short", form);
    if (confirm && readField(form, "confirmPassword") !== newPassword) return kit.reject("password_mismatch", form);
    void kit.run(form, () => client.changePassword({ currentPassword, newPassword }), () => {
      setDone(true);
      changed();
      p.onChanged?.();
    });
  };
  return (
    <Form onSubmit={onSubmit} aria-busy={kit.pending} aria-labelledby={title.id} {...kit.part("form", p.className)}>
      <Title kit={kit} id={title.id}>
        {t("changePassword.title")}
      </Title>
      <p {...kit.part("description")}>{t("changePassword.body")}</p>
      {kit.alert}
      {done ? <Notice {...kit.part("notice")}>{t("changePassword.done")}</Notice> : null}
      <PasswordField kit={kit} name="currentPassword" />
      <NewPasswordField kit={kit} name="newPassword" min={caps.passwordPolicy.minLength} />
      {confirm ? <PasswordField kit={kit} name="confirmPassword" /> : null}
      <SubmitButton kit={kit}>{t("changePassword.submit")}</SubmitButton>
    </Form>
  );
}

// ── sessions ────────────────────────────────────────────────────────────────

export interface SessionsListProps extends AccountScreenProps {
  /** The user signed out this session from the list: leave the signed-in pages. */
  onSignedOut: () => void;
}

const loadSessions = (client: AccountClient) => client.listSessions();

/** This session first, then the last one used. */
function bySession(a: AccountSession, b: AccountSession): number {
  if (a.current !== b.current) return a.current ? -1 : 1;
  return Date.parse(b.lastSeenAt) - Date.parse(a.lastSeenAt) || 0;
}

export function SessionsList(p: SessionsListProps) {
  const { client, revision } = useAccount(p.client);
  const sessions = useResource(client, loadSessions, revision);
  const kit = useActionKit("sessions", p);
  const title = useScreenTitle();
  const [notice, setNotice] = useState<string | null>(null);
  const { Button, Notice } = kit.ui.components;
  const { t, locale } = kit.ui;
  const rows = sessions.data ? [...sessions.data].sort(bySession) : [];

  /** The row is gone after the reload, with the button that had the focus. */
  const finish = (text: string) => {
    setNotice(text);
    sessions.reload();
    title.focus();
  };
  const revoke = (session: AccountSession, device: string) => {
    setNotice(null);
    void kit.run(null, () => client.revokeSession({ id: session.id }), (result) => {
      if (result.signedOut) p.onSignedOut();
      else finish(t("sessions.revoked", { device }));
    });
  };
  const revokeOthers = () => {
    setNotice(null);
    void kit.run(null, () => client.revokeOtherSessions(), (result) =>
      finish(result.revoked === 0 ? t("sessions.noOthers") : t("sessions.othersRevoked")),
    );
  };

  return (
    <Section kit={kit} titleId={title.id} title={t("sessions.title")} busy={sessions.isLoading} className={p.className}>
      <LoadState kit={kit} resource={sessions} />
      {kit.alert}
      {notice ? <Notice {...kit.part("notice")}>{notice}</Notice> : null}
      {sessions.data ? (
        <ul aria-labelledby={title.id} {...kit.part("list")}>
          {rows.map((session) => {
            const device = session.device ?? t("sessions.unknownDevice");
            const lastSeen = formatDate(session.lastSeenAt, locale);
            return (
              <li key={session.id} {...kit.part("item")}>
                <span {...kit.part("term")}>{device}</span>
                {session.current ? <strong {...kit.part("detail")}>{t("sessions.current")}</strong> : null}
                <span {...kit.part("detail")}>{t("sessions.lastSeen", { date: lastSeen })}</span>
                <span {...kit.part("detail")}>{t("sessions.since", { date: formatDate(session.createdAt, locale) })}</span>
                <Button
                  type="button"
                  variant="secondary"
                  disabled={kit.pending}
                  onClick={() => revoke(session, device)}
                  aria-label={
                    session.current ? t("sessions.revokeCurrentLabel", { device }) : t("sessions.revokeLabel", { device, date: lastSeen })
                  }
                  {...kit.part("button")}
                >
                  {t("sessions.revoke")}
                </Button>
              </li>
            );
          })}
        </ul>
      ) : null}
      {rows.some((session) => !session.current) ? (
        <Button type="button" variant="secondary" disabled={kit.pending} onClick={revokeOthers} {...kit.part("button")}>
          {t("sessions.revokeOthers")}
        </Button>
      ) : null}
    </Section>
  );
}
