// Passkeys: the list, add (with the browser's prompt), rename and remove.
import { useState, type FormEvent } from "react";
import { PASSKEY_NAME_MAX, type AccountClient, type AccountPasskey } from "../core/account";
import type { AuthError } from "../core/errors";
import { LoadState, Section, formatDate, useAccount, useResource, useScreenTitle, type AccountScreenProps } from "./account-state";
import { InlineConfirm } from "./confirm";
import { readField, useActionKit, type ActionKit } from "./kit";
import { usePasskeySupport } from "./passkey-support";
import { SubmitButton } from "./password";
import { useReauth } from "./step-up";

export type PasskeySettingsProps = AccountScreenProps;

const loadPasskeys = (client: AccountClient) => client.listPasskeys();

function tooLong(name: string): boolean {
  return [...name].length > PASSKEY_NAME_MAX;
}

function NameField(p: { kit: ActionKit; label: string; defaultValue?: string; required?: boolean }) {
  const { Field, Input } = p.kit.ui.components;
  return (
    <Field htmlFor={p.kit.inputId("name")} label={p.label} {...p.kit.part("field")}>
      <Input
        {...p.kit.input("name", {
          type: "text",
          autoComplete: "off",
          maxLength: PASSKEY_NAME_MAX,
          defaultValue: p.defaultValue,
          required: p.required,
        })}
      />
    </Field>
  );
}

interface PartProps {
  client: AccountClient;
  onError?: (error: AuthError) => void;
}

function AddPasskey(p: PartProps & { onAdded: (name: string) => void; onStart: () => void; focus: () => void }) {
  const kit = useActionKit("passkeys", p);
  const reauth = useReauth(kit, { client: p.client, onError: p.onError, focus: p.focus });
  const [cancelled, setCancelled] = useState(false);
  const { Form, Notice } = kit.ui.components;
  const { t } = kit.ui;
  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const form = event.currentTarget;
    const name = readField(form, "name").trim();
    setCancelled(false);
    p.onStart();
    if (tooLong(name)) return kit.reject("invalid_name", form);
    reauth.run(form, () => p.client.addPasskey(name === "" ? {} : { name }), (added) => {
      form.reset();
      p.onAdded(added.name);
    }, (error) => {
      // Closing the browser's prompt is a choice, not a failure.
      if (error.code !== "passkey_cancelled") return false;
      setCancelled(true);
      return true;
    });
  };
  if (reauth.prompt) return reauth.prompt;
  return (
    <Form onSubmit={onSubmit} aria-busy={kit.pending} {...kit.part("form")}>
      {kit.alert}
      {cancelled ? <Notice {...kit.part("notice")}>{t("passkeys.cancelled")}</Notice> : null}
      <NameField kit={kit} label={t("passkeys.name")} />
      <SubmitButton kit={kit}>{kit.pending ? t("passkeys.waiting") : t("passkeys.add")}</SubmitButton>
    </Form>
  );
}

function RenamePasskey(p: PartProps & { passkey: AccountPasskey; onRenamed: (name: string) => void; onCancel: () => void }) {
  const kit = useActionKit("passkeys", p);
  const { Form, Button } = kit.ui.components;
  const { t } = kit.ui;
  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const form = event.currentTarget;
    const name = readField(form, "name").trim();
    if (name === "" || tooLong(name)) return kit.reject("invalid_name", form);
    void kit.run(form, () => p.client.renamePasskey({ id: p.passkey.id, name }), () => p.onRenamed(name));
  };
  return (
    <Form onSubmit={onSubmit} aria-busy={kit.pending} {...kit.part("form")}>
      {kit.alert}
      <NameField kit={kit} label={t("passkeys.newName", { name: p.passkey.name })} defaultValue={p.passkey.name} required />
      <SubmitButton kit={kit}>{t("passkeys.save")}</SubmitButton>
      <Button type="button" variant="link" disabled={kit.pending} onClick={p.onCancel} {...kit.part("button")}>
        {t("common.cancel")}
      </Button>
    </Form>
  );
}

export function PasskeySettings(p: PasskeySettingsProps) {
  const { client, revision, changed } = useAccount(p.client);
  const enabled = client.capabilities.passkeys;
  const supported = usePasskeySupport(client);
  const passkeys = useResource(enabled ? client : null, loadPasskeys, revision);
  const kit = useActionKit("passkeys", p);
  const title = useScreenTitle();
  const reauth = useReauth(kit, { client, onError: p.onError, focus: title.focus });
  const [renaming, setRenaming] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const { Button, Notice } = kit.ui.components;
  const { t, locale } = kit.ui;
  if (!enabled) return null;

  const finish = (text: string) => {
    setRenaming(null);
    setNotice(text);
    changed();
    title.focus();
  };
  const remove = (passkey: AccountPasskey) => {
    setNotice(null);
    reauth.run(null, () => client.removePasskey({ id: passkey.id }), () => finish(t("passkeys.removed", { name: passkey.name })));
  };

  const list = (
    <>
      <LoadState kit={kit} resource={passkeys} />
      {kit.alert}
      {notice ? <Notice {...kit.part("notice")}>{notice}</Notice> : null}
      {passkeys.data?.length === 0 ? <p {...kit.part("description")}>{t("passkeys.empty")}</p> : null}
      {passkeys.data && passkeys.data.length > 0 ? (
        <ul aria-labelledby={title.id} {...kit.part("list")}>
          {passkeys.data.map((passkey) => (
            <li key={passkey.id} {...kit.part("item")}>
              {renaming === passkey.id ? (
                <RenamePasskey
                  client={client}
                  onError={p.onError}
                  passkey={passkey}
                  onRenamed={(name) => finish(t("passkeys.renamed", { name }))}
                  onCancel={() => {
                    setRenaming(null);
                    title.focus();
                  }}
                />
              ) : (
                <>
                  <span {...kit.part("term")}>{passkey.name}</span>
                  <span {...kit.part("detail")}>{t("passkeys.created", { date: formatDate(passkey.createdAt, locale) })}</span>
                  <Button
                    type="button"
                    variant="secondary"
                    disabled={kit.pending}
                    onClick={() => {
                      kit.clearError();
                      setNotice(null);
                      setRenaming(passkey.id);
                    }}
                    aria-label={t("passkeys.renameLabel", { name: passkey.name })}
                    {...kit.part("button")}
                  >
                    {t("passkeys.rename")}
                  </Button>
                  <InlineConfirm
                    kit={kit}
                    label={t("passkeys.remove")}
                    ariaLabel={t("passkeys.removeLabel", { name: passkey.name })}
                    question={t("passkeys.removeQuestion", { name: passkey.name })}
                    onConfirm={() => remove(passkey)}
                  />
                </>
              )}
            </li>
          ))}
        </ul>
      ) : null}
    </>
  );
  return (
    <Section kit={kit} titleId={title.id} title={t("passkeys.title")} busy={passkeys.isLoading} className={p.className}>
      <p {...kit.part("description")}>{t("passkeys.body")}</p>
      {reauth.prompt ?? (
        <>
          {list}
          {supported ? (
            <AddPasskey
              client={client}
              onError={p.onError}
              onStart={() => setNotice(null)}
              onAdded={(name) => finish(t("passkeys.added", { name }))}
              focus={title.focus}
            />
          ) : (
            <Notice {...kit.part("notice")}>{t("passkeys.unsupported")}</Notice>
          )}
        </>
      )}
    </Section>
  );
}
